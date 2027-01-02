#!/usr/bin/env bash
# Checks a running MakepadOS board against the V2 scoreboard. Reads only: it never flashes,
# reboots, writes to or logs in to the board.
#
#   v2_gate.sh <board> <host> <row>[=<limit>]...    board: m4 rk3399 x86 rpi5; `all`: every row
#   v2_gate.sh --dry-run <board> <host> <row>...    what would run, without reaching the host
#   v2_gate.sh --self-test                          the parsers and verdicts, on made-up replies
#
# A row is PASS, FAIL, INFO (measured, the scoreboard has no limit for this board) or MISSING
# (its data was not there). FAIL and MISSING fail the gate: a row never passes unmeasured.
#
#   boot        the WM presented its first frame                            console
#   fns0        no function compiled, in the launch or in any app           console
#   ota         20 pings answered                                           ota ping
#   wakes       idle wakes per second of the whole machine, at most         ota sched, twice
#   idle        core 0's idle time in percent, at least                     ota sched, twice
#   wake-ipi    wake to run p99 in us after an IPI, at most                 ota sched, twice
#   wake-timer  wake to run p99 in us after a deadline, at most             ota sched, twice
#   gpu         desktop fence p95 in ms, at most                            console
#   gpu-panel   panel GPU time p95 in ms, at most                           console
#   input       input poll to app build p99 in ms, at most                  console
#   desklink    median pictures per second given to a viewer, at least      console
#   clocks      the boot's CPU, DDR, interconnect and GPU clock lines       console
#   state       persistent device state equals its digests before the update
#
# <host> may be `-`: then V2_GATE_HOST names it. Other settings, all from the environment:
#   MAKEPAD_OTA_KEY          the board's key, read by the OTA tool
#   V2_GATE_OTA              the OTA tool (dho900-img)
#   V2_GATE_SECONDS          time between the two scheduler samples (120)
#   V2_GATE_MIN_SAMPLES      wakes a p99 needs (100000)
#   V2_GATE_LOG              a saved console log, for what the board's own tail no longer holds
#   V2_GATE_STATE_CMD        a read-only command that prints a digest per persistent file
#   V2_GATE_STATE_BASELINE   that command's output from before the update
set -euo pipefail
export LC_ALL=C

ROWS="boot fns0 ota wakes idle wake-ipi wake-timer gpu gpu-panel input desklink clocks state"

die() { echo "v2_gate: $*" >&2; exit 2; }
usage() { die "usage: v2_gate.sh [--dry-run] <m4|rk3399|x86|rpi5> <host|-> <row>[=<limit>]... | --self-test"; }

# The scoreboard's limit after the first phase, empty where it has none.
limit_of() { # board row
  case "$1 $2" in
    "m4 wakes") echo 7000;;
    "rk3399 idle") echo 85;;
    "m4 wake-ipi") echo 100;;
    "rk3399 wake-ipi") echo 200;;
    "m4 gpu") echo 8;;
    "rk3399 gpu") echo 15;;
    "m4 input") echo 1.5;;
    "m4 desklink") echo 60;;
    "rk3399 desklink") echo 30;;
  esac
}

is_number() { printf '%s\n' "$1" | grep -Eq '^[0-9]+([.][0-9]+)?$'; }

# value of `key=` in a scheduler sample
field() { # file key
  awk -v key="$2=" '{ for (i = 1; i <= NF; i++) if (index($i, key) == 1) { print substr($i, length(key) + 1); exit } }' "$1"
}

# A reply that filled its buffer lost its tail, and a cut number still looks like one.
whole_reply() { # file
  [ -s "$1" ] && [ "$(tail -c 1 "$1" | wc -l)" -eq 1 ] && [ -n "$(field "$1" uptime_ns)" ]
}

# Milliseconds that passed on the board between two samples; fails on a reboot.
elapsed_ms() { # before after
  awk -v a="$(field "$1" uptime_ns)" -v b="$(field "$2" uptime_ns)" 'BEGIN { if (b - a < 1e6) exit 1; printf "%d\n", (b - a) / 1e6 }'
}

# Idle returns per second.
idle_wakes() { # before after
  local ms; ms=$(elapsed_ms "$1" "$2") || return 1
  awk -v ms="$ms" -v e0="$(field "$1" idle_empty)" -v r0="$(field "$1" idle_ran)" \
      -v e1="$(field "$2" idle_empty)" -v r1="$(field "$2" idle_ran)" \
      'BEGIN { if (e0 == "" || r0 == "" || e1 == "" || r1 == "") exit 1; printf "%.0f\n", (e1 + r1 - e0 - r0) * 1000 / ms }'
}

# "<core 0's idle percent> <whole machine's>"
idle_percent() { # before after
  local ms; ms=$(elapsed_ms "$1" "$2") || return 1
  awk -v ms="$ms" -v a="$(field "$1" idle_cs)" -v b="$(field "$2" idle_cs)" 'BEGIN {
    n = split(a, x, ","); if (n == 0 || split(b, y, ",") != n) exit 1
    for (i = 1; i <= n; i++) sum += y[i] - x[i]
    printf "%.1f %.1f\n", (y[1] - x[1]) * 1000 / ms, sum * 1000 / ms / n }'
}

# "<p99 bound> <samples>": the upper bound in us of the bin the p99 is in, `over` past the last.
wake_p99() { # before after key
  awk -v a="$(field "$1" "$3")" -v b="$(field "$2" "$3")" 'BEGIN {
    n = split("30 60 100 200 1000 4000 over", bound, " ")
    if (split(a, x, ",") != n || split(b, y, ",") != n) exit 1
    for (i = 1; i <= n; i++) { d[i] = y[i] - x[i]; if (d[i] < 0) exit 1; total += d[i] }
    if (total == 0) { print "- 0"; exit }
    for (i = 1; i <= n; i++) { seen += d[i]; if (seen >= total * 0.99) { print bound[i], total; exit } } }'
}

# Largest value of `key=<n>ms` over the log lines that contain `tag`.
worst_ms() { # log tag key
  awk -v tag="$2" -v key="$3=" 'index($0, tag) && (at = index($0, key)) {
      v = substr($0, at + length(key)); if (v !~ /^[0-9.]+ms/) next
      sub(/ms.*/, "", v); if (!n++ || v + 0 > max + 0) max = v }
    END { if (!n) exit 1; print max }' "$1"
}

# "<median> <lowest> <seconds>" of the Desk Link timeline's send rate.
send_fps() { # log
  awk '/desk link 1s:/ && (at = index($0, "send_fps=")) { print substr($0, at + 9) + 0 }' "$1" | sort -n |
    awk '{ v[NR] = $1 } END { if (NR < 10) exit 1; print v[int((NR + 1) / 2)], v[1], NR }'
}

launch_line() { grep 'relax-pool-launch v1 ' "$1" | tail -n 1; } # log

BAD=0
say() { # status row text
  printf '%-7s %-10s %s\n' "$1" "$2" "$3"
  case $1 in FAIL|MISSING) BAD=$((BAD + 1));; esac
}

at_most() { # row value unit limit [note]
  if [ -z "$4" ]; then say INFO "$1" "$2 $3${5:-}"
  elif [ "$2" != over ] && awk -v v="$2" -v l="$4" 'BEGIN { exit !(v + 0 <= l + 0) }'; then say PASS "$1" "$2 $3 <= $4${5:-}"
  else say FAIL "$1" "$2 $3 > $4${5:-}"; fi
}

at_least() { # row value unit limit [note]
  if [ -z "$4" ]; then say INFO "$1" "$2 $3${5:-}"
  elif awk -v v="$2" -v l="$4" 'BEGIN { exit !(v + 0 >= l + 0) }'; then say PASS "$1" "$2 $3 >= $4${5:-}"
  else say FAIL "$1" "$2 $3 < $4${5:-}"; fi
}

# One row's verdict from the samples `$DIR/sched0`, `$DIR/sched1` and the log `$DIR/console`.
check() { # board row limit
  local s0=$DIR/sched0 s1=$DIR/sched1 log=$DIR/console v n line
  case $2 in
    wakes|idle|wake-ipi|wake-timer)
      if ! whole_reply "$s0" || ! whole_reply "$s1"; then say MISSING "$2" "no whole scheduler reply"; return; fi
      if ! elapsed_ms "$s0" "$s1" > /dev/null; then say FAIL "$2" "the board restarted between the samples"; return; fi;;
    boot|fns0|gpu|gpu-panel|input|desklink|clocks)
      if [ ! -s "$log" ]; then say MISSING "$2" "no console log"; return; fi;;
  esac
  case $2 in
    boot)
      line=$(launch_line "$log") || line=
      case $line in
        "") say MISSING boot "no launch verdict in the log";;
        *first_present_us=[0-9]*) v=${line##*first_present_us=}; say PASS boot "first frame after ${v%% *} us";;
        *) say FAIL boot "the WM presented no frame";;
      esac;;
    fns0)
      line=$(launch_line "$log") || line=
      if [ -z "$line" ]; then say MISSING fns0 "no launch verdict in the log"; return; fi
      # Every compiled count, one a line: the last launch's and each app's.
      v=$({ printf '%s\n' "$line" | grep -Eo ' compiled=[0-9]+' || echo " compiled=?"
            grep 'barrier=domain_entry' "$log" | grep -Eo ' fns_compiled=[0-9]+' || true; } | sed 's/.*=//')
      n=$(printf '%s\n' "$v" | wc -l | tr -d ' ')
      if printf '%s\n' "$v" | grep -qv '^0$'; then say FAIL fns0 "compiled per launch: $(printf '%s' "$v" | tr '\n' ' ')"
      else say PASS fns0 "0 in the WM and $((n - 1)) app launches"; fi;;
    ota)
      n=$(cat "$DIR/pings")
      if [ "$n" = 20 ]; then say PASS ota "20 of 20 pings answered"
      else say FAIL ota "${n:-0} of 20 pings answered"; fi;;
    wakes)
      if v=$(idle_wakes "$s0" "$s1"); then at_most wakes "$v" "idle wakes/s" "$3"
      else say MISSING wakes "no idle counters in the reply"; fi;;
    idle)
      if v=$(idle_percent "$s0" "$s1"); then at_least idle "${v% *}" "% of core 0" "$3" " (machine ${v#* }%)"
      else say MISSING idle "no idle_cs in the reply"; fi;;
    wake-ipi|wake-timer)
      if ! v=$(wake_p99 "$s0" "$s1" "$(printf '%s' "$2" | tr - _)_us"); then say MISSING "$2" "no bins in the reply"; return; fi
      n=${v#* }; v=${v% *}
      if [ "$n" -eq 0 ] || [ "$n" -lt "$MIN_SAMPLES" ]; then say MISSING "$2" "$n wakes, a p99 needs $MIN_SAMPLES: raise V2_GATE_SECONDS"
      else at_most "$2" "$v" "us p99" "$3" " ($n wakes)"; fi;;
    gpu)
      if v=$(worst_ms "$log" '[hal-agx] desktop' fence_p95); then at_most gpu "$v" "ms desktop fence p95" "$3"
      # The Mali line has no percentile; its slowest frame bounds one.
      elif v=$(worst_ms "$log" '[hal-mali] desktop' worst); then at_most gpu "$v" "ms slowest desktop frame" "$3"
      else say MISSING gpu "no desktop frame lines in the log"; fi;;
    gpu-panel)
      if v=$(worst_ms "$log" '[perf]' '(p95'); then at_most gpu-panel "$v" "ms panel GPU p95" "$3"
      else say MISSING gpu-panel "no [perf] lines in the log"; fi;;
    input)
      if v=$(worst_ms "$log" '[hal-agx] desktop' input_p99); then at_most input "$v" "ms p99" "$3"
      else say MISSING input "no answered input in the log"; fi;;
    desklink)
      if v=$(send_fps "$log"); then
        n=${v#* }; at_least desklink "${v%% *}" "fps median" "$3" " (lowest ${n% *}, ${n#* } s)"
      else say MISSING desklink "fewer than 10 Desk Link lines in the log"; fi;;
    clocks)
      n=$(awk '(at = index($0, "[clk] ")) && / [1-9][0-9]* kHz / { split(substr($0, at), w, " "); if (!seen[w[2]]++) n++ } END { print n + 0 }' "$log")
      if [ "$n" -ge 5 ]; then say PASS clocks "$n running clock sources logged"
      else say MISSING clocks "$n of 5 clock lines in the log"; fi;;
    state)
      if [ ! -s "$DIR/state" ] || [ ! -s "$DIR/state-before" ]; then
        say MISSING state "needs V2_GATE_STATE_CMD and V2_GATE_STATE_BASELINE, both with digests"
      elif cmp -s "$DIR/state" "$DIR/state-before"; then say PASS state "$(wc -l < "$DIR/state" | tr -d ' ') digests unchanged"
      else say FAIL state "persistent device state changed"; fi;;
  esac
}

# Files the gate writes, removed by name.
FILES="sched0 sched1 console pings state state-before"
DIR=
cleanup() {
  [ -n "$DIR" ] || return 0
  local f; for f in $FILES; do rm -f "$DIR/$f"; done
  rmdir "$DIR"
}

needs() { # row...: whether one of them was asked for
  local r; for r in "$@"; do case " $ASKED " in *" $r "*) return 0;; esac; done; return 1
}

# Reads what the asked rows need from the board. What cannot be read stays empty.
collect() { # host
  local ota=${V2_GATE_OTA:-dho900-img} i=0 n=0 f
  for f in $FILES; do : > "$DIR/$f"; done
  if needs ota; then
    while [ "$i" -lt 20 ]; do
      i=$((i + 1))
      if "$ota" ota ping "$1" > /dev/null 2>&1; then n=$((n + 1)); fi
    done
    echo "$n" > "$DIR/pings"
  fi
  if needs wakes idle wake-ipi wake-timer; then
    "$ota" ota sched "$1" > "$DIR/sched0" || true
    if [ -s "$DIR/sched0" ]; then sleep "$SECONDS_BETWEEN"; "$ota" ota sched "$1" > "$DIR/sched1" || true; fi
  fi
  if needs boot fns0 gpu gpu-panel input desklink clocks; then
    if [ -n "${V2_GATE_LOG:-}" ]; then cat "$V2_GATE_LOG" > "$DIR/console" || true
    else "$ota" ota console "$1" > "$DIR/console" || true; fi
  fi
  if needs state && [ -n "${V2_GATE_STATE_CMD:-}" ] && [ -n "${V2_GATE_STATE_BASELINE:-}" ]; then
    # A command that failed half way has not seen every file.
    V2_GATE_HOST=$1 sh -c "$V2_GATE_STATE_CMD" > "$DIR/state" || : > "$DIR/state"
    cat "$V2_GATE_STATE_BASELINE" > "$DIR/state-before" || true
  fi
}

self_test() {
  local fails=0 count=0 long verdict app f
  expect() { # board row limit wanted-status wanted-text
    local got; got=$(check "$1" "$2" "$3"); count=$((count + 1))
    case $got in "$4 "*"$5"*) ;; *) fails=$((fails + 1)); echo "self-test: $1 $2 '$3': wanted $4 '$5', got: $got" >&2;; esac
  }
  sample() { # file uptime_ns idle_empty idle_ran ipi timer idle_cs
    printf 'uptime_ns=%s tid=7 cpu_ns=5 net_waits=1 rx_frames=2 tx_frames=3\nidle_empty=%s idle_ran=%s ready_lt200us=9 ready_200us_1ms=0 ready_1ms_4ms=0 ready_ge4ms=0\nwake_ipi_us=%s wake_timer_us=%s\nidle_cs=%s media_irqs=4,2\n' \
      "$2" "$3" "$4" "$5" "$6" "$7" > "$DIR/$1"
  }
  for f in $FILES; do : > "$DIR/$f"; done
  MIN_SAMPLES=1000

  # Nothing read: nothing passes.
  for f in $ROWS; do [ "$f" = ota ] || expect m4 "$f" 1 MISSING ""; done
  expect m4 ota "" FAIL "0 of 20"

  sample sched0 1000000000 100 100 0,0,0,0,0,0,0 5,5,5,5,5,5,5 0,100
  sample sched1 11000000000 20100 10100 5000,4940,30,30,0,0,0 995,5,5,5,5,5,25 900,1000
  expect m4 wakes 7000 PASS "3000 idle wakes/s"
  expect m4 wakes 2999 FAIL "3000 idle wakes/s"
  expect x86 wakes "" INFO "3000 idle wakes/s"
  expect rk3399 idle 85 PASS "90.0 % of core 0 >= 85 (machine 90.0%)"
  expect rk3399 idle 95 FAIL "90.0 %"
  expect m4 wake-ipi 100 PASS "60 us p99 <= 100 (10000 wakes)"
  expect m4 wake-ipi 30 FAIL "60 us p99"
  # 20 of the 1010 wakes came after the last bound.
  expect m4 wake-timer 5000 FAIL "over us p99 > 5000 (1010 wakes)"
  MIN_SAMPLES=100000; expect m4 wake-ipi 100 MISSING "10000 wakes"; MIN_SAMPLES=1000
  # A reply cut inside its last number, an older kernel's reply, a reboot.
  long=$(cat "$DIR/sched1"); printf '%s' "${long%?}" > "$DIR/sched1"
  expect m4 wakes 7000 MISSING "no whole"
  printf 'uptime_ns=11000000000 responder_tid=7\nidle_empty=20100 idle_ran=10100\n' > "$DIR/sched1"
  expect m4 wakes 7000 PASS "3000"
  expect m4 wake-ipi 100 MISSING "no bins"
  expect m4 idle 1 MISSING "no idle_cs"
  sample sched1 500000000 1 1 0,0,0,0,0,0,0 0,0,0,0,0,0,0 0,0
  expect m4 wakes 7000 FAIL "restarted"

  verdict='[jit-boot] relax-pool-launch v1 hit gen=3 required=9 linked=9 missing=0 compiled=0 demand=0 urgent=0 front=ready'
  app='[jit-obs] barrier=domain_entry domain=2 app=demo boot_path=pool_v2 fns_compiled='
  printf '%s\n' "$verdict first_present_us=812000 elapsed_us=900000" "${app}0 legacy_reads=0" > "$DIR/console"
  expect m4 boot "" PASS "812000 us"
  expect m4 fns0 "" PASS "0 in the WM and 1 app launches"
  printf '%s\n' "${app}12 legacy_reads=0" >> "$DIR/console"
  expect m4 fns0 "" FAIL "0 0 12"
  expect m4 gpu 8 MISSING "no desktop"
  printf '%s\n' "$verdict first_present_us=- elapsed_us=900000" > "$DIR/console"
  expect m4 boot "" FAIL "no frame"
  printf '%s\n' "$verdict first_present_us=1 elapsed_us=2" | sed 's/ compiled=0/ compiled=4/' > "$DIR/console"
  expect m4 fns0 "" FAIL "4"

  {
    echo "[hal-agx] desktop size=8x8 on=1 frames=9 worst=40.0ms fence_p95=6.10ms other_p95=- input_p99=-"
    echo "[hal-agx] desktop size=8x8 on=1 frames=9 worst=9.0ms fence_p95=5.20ms other_p95=30.00ms input_p99=0.25ms"
    echo "[perf] t=1.0s fps=60 p50=16.0ms p95=17.0ms gpu=3.0ms(p95=12.5ms) vop=0.4ms"
    for f in 0 1 2 3 4 5 6 7 8 9; do echo "desk link 1s: frames 60 · encode_fps=6$f.0 send_fps=6$f.0"; done
    for f in a53 a72 ddr cci gpu; do echo "[clk] $f pll 800000 kHz (clksel=0x81)"; done
  } > "$DIR/console"
  expect m4 gpu 8 PASS "6.10 ms"
  expect m4 gpu 6 FAIL "6.10 ms"
  expect m4 input 1.5 PASS "0.25 ms"
  expect rk3399 gpu-panel 20 PASS "12.5 ms"
  expect rk3399 desklink 30 PASS "64 fps median >= 30 (lowest 60, 10 s)"
  expect m4 desklink 70 FAIL "64 fps"
  expect rk3399 clocks "" PASS "5 running"
  sed 's/800000 kHz/0 kHz/' "$DIR/console" > "$DIR/state"; cat "$DIR/state" > "$DIR/console"
  expect rk3399 clocks "" MISSING "0 of 5"
  echo "[hal-mali] desktop size=8x8 frames=81 gpu=12.0ms (js0=10.0ms) wait=3.0ms worst=14.0ms" > "$DIR/console"
  expect rk3399 gpu 15 PASS "14.0 ms slowest"

  printf 'aa /one\nbb /two\n' > "$DIR/state-before"; cat "$DIR/state-before" > "$DIR/state"
  expect m4 state "" PASS "2 digests"
  echo 'cc /two' >> "$DIR/state"; expect m4 state "" FAIL "changed"
  echo 20 > "$DIR/pings"; expect m4 ota "" PASS "20 of 20"
  echo 19 > "$DIR/pings"; expect m4 ota "" FAIL "19 of 20"

  if [ "$fails" -ne 0 ]; then echo "self-test: $fails of $count checks failed" >&2; return 1; fi
  echo "self-test: $count checks passed"
}

[ $# -ge 1 ] || usage
if [ "$1" = --self-test ]; then
  DIR=$(mktemp -d); trap cleanup EXIT
  self_test
  exit
fi
DRY=
if [ "$1" = --dry-run ]; then DRY=1; shift; fi
[ $# -ge 3 ] || usage
BOARD=$1 HOST=$2; shift 2
case $BOARD in m4|rk3399|x86|rpi5) ;; *) usage;; esac
if [ "$HOST" = - ]; then HOST=${V2_GATE_HOST:-}; fi
case $HOST in ""|-*|*[!A-Za-z0-9.:_-]*) die "no usable host: name it, or pass - and set V2_GATE_HOST";; esac
SECONDS_BETWEEN=${V2_GATE_SECONDS:-120} MIN_SAMPLES=${V2_GATE_MIN_SAMPLES:-100000}
for n in "$SECONDS_BETWEEN" "$MIN_SAMPLES"; do
  case $n in ""|*[!0-9]*) die "not a whole number: $n";; esac
done
if [ "$1" = all ]; then
  [ $# -eq 1 ] || die "all takes no other rows"
  # shellcheck disable=SC2086
  set -- $ROWS
fi
ASKED=
for row in "$@"; do
  case " $ROWS " in *" ${row%%=*} "*) ;; *) die "no row ${row%%=*}; rows: $ROWS";; esac
  case $row in *=*) is_number "${row#*=}" || die "not a limit: $row";; esac
  ASKED="$ASKED ${row%%=*}"
done
limit_for() { case $1 in *=*) echo "${1#*=}";; *) limit_of "$BOARD" "$1";; esac; } # row[=limit]
if [ -n "$DRY" ]; then
  for row in "$@"; do limit=$(limit_for "$row"); echo "would check $BOARD ${row%%=*}, limit ${limit:-none}"; done
  exit 0
fi

DIR=$(mktemp -d); trap cleanup EXIT
collect "$HOST"
for row in "$@"; do check "$BOARD" "${row%%=*}" "$(limit_for "$row")"; done
if [ "$BAD" -ne 0 ]; then echo "v2_gate: $BAD of $# rows not passed"; exit 1; fi
echo "v2_gate: no row failed"
