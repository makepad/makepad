#!/usr/bin/env bash
# Proves a MakepadOS kernel ELF holds no SIMD or x87 instruction.
#
#   check_no_simd.sh <kernel.elf>
#
# The kernel is built without SSE: no Rust code and no interrupt handler may touch the
# floating-point or vector registers, because their contents belong to the interrupted thread
# and are saved only at a context switch, and around a call into the resident JIT image from
# an interrupt or fault. The one exception is that save itself: FXSAVE, FXRSTOR, XSAVE, XSAVEOPT
# and XRSTOR, in `switch_context`, `fpu_save` and `fpu_restore` and nowhere else. XGETBV and
# XSETBV touch no such register and may be anywhere.
#
# Disassembles with objdump (GNU or LLVM; OBJDUMP names another) and fails on any x87, MMX,
# SSE or AVX instruction or register outside that exception, and when the expected
# save and restore are not found at all.
set -euo pipefail
ELF="${1:?usage: check_no_simd.sh <kernel.elf>}"
OBJDUMP="${OBJDUMP:-objdump}"
command -v "$OBJDUMP" >/dev/null || { echo "ERROR: $OBJDUMP not found" >&2; exit 2; }
test -f "$ELF" || { echo "ERROR: $ELF not found" >&2; exit 2; }

"$OBJDUMP" -d --no-show-raw-insn "$ELF" | awk '
  /^[0-9a-f]+ <.*>:$/ { fn = $2; next }
  /^ *[0-9a-f]+:/ {
    line = $0
    sub(/^ *[0-9a-f]+:[ \t]*/, "", line)
    n = split(line, part, /[ \t]+/)
    m = part[1]
    # An instruction prefix printed as a word of its own: the mnemonic follows it.
    if (n > 1 && m ~ /^(lock|rep|repz|repnz|repe|repne|data16|data32|addr32|notrack|bnd|cs|ds|es|fs|gs|ss|rex.*)$/) m = part[2]
    total++
    if (m ~ /^x[gs]etbv$/) next
    if (m ~ /^(fxsave|fxrstor|xsave|xsaveopt|xrstor)(64)?$/) {
      if (fn ~ /switch_context|fpu_save|fpu_restore/) { saves++; next }
      print "FORBIDDEN (state save outside the context switch) in " fn " " line; bad++; next
    }
    vmx = (m ~ /^(verr|verw|vmcall|vmlaunch|vmresume|vmxoff|vmxon|vmreadq?|vmwriteq?|vmptrld|vmptrst|vmclear|vmfunc|vmrun|vmload|vmsave|vmmcall|invept|invvpid)$/)
    if (m ~ /^f/ || m ~ /^(emms|ldmxcsr|stmxcsr|xsave|xrstor|xgetbv|xsetbv)/ || (m ~ /^v/ && !vmx) ||
        line ~ /%[xyz]mm[0-9]/ || line ~ /%mm[0-7]/ || line ~ /%st/ || line ~ /%k[0-7]/ ||
        line ~ /[^a-z0-9_%][xyz]mm[0-9]/ || line ~ /[^a-z0-9_%]mm[0-7]([^0-9a-z_]|$)/ || line ~ /[^a-z0-9_]st\(/) {
      print "FORBIDDEN in " fn " " line; bad++
    }
  }
  END {
    printf "check_no_simd: %d instructions, %d SIMD/x87, %d state saves and loads in the context switch\n", total, bad, saves
    if (total == 0) { print "ERROR: nothing was disassembled" > "/dev/stderr"; exit 2 }
    if (bad != 0) exit 1
    if (saves < 2) { print "ERROR: the context switch does not save and restore the FPU state" > "/dev/stderr"; exit 1 }
  }'
