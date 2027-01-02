# unit_watch_body.sh, sourced by unit_watch.sh <session> <out>: land_gate.sh's watch beside one unit's run (its
# `watched`), until it is stopped
# (TERM), or until its session has no process left: the unit ended, said in <out>.ended, and the watch ends with it,
# so its gate takes that end however its wait saw it (a gate whose wait never returned for a unit that had ended
# waited on its watch, which read the empty session as a build going on, and its shard sat 10 min, L1483898, 11-21). The unit hangs, and the watch keeps its JIT stacks in <out>.hung and stops its processes, when:
# - a process of its session parks (a panic, a compile error, a stale access or a failed update waiting at its
#   call: their `makepad: ... parked` line in the unit's output <out> or in a JIT's session log under $TMPDIR).
#   A unit runs unattended, so nobody resumes it; it fails HUNG at the next look with the park's text. An app a
#   test started parked at a compile error and held its unit 64 min, until its lease ended (11-07). A panic
#   that parks for less than a look (an unwatched one's brief wait) goes on by itself and is no hang.
# - or its processes hold more than CEILING_MB together at a look (their RSS summed; 0: no ceiling): a runaway, stopped
#   before its box runs out and ends the whole lease for it. <out>.hung then says what held it (keep_memory): its
#   processes, the largest one's mappings, the JIT's own account, its stacks. A build has the ceiling too.
# - or, while a target's tests run (its `running N tests` to its own `test result:`), it makes no progress
#   for HUNG_QUIET s: no new test result, and its processes do nothing by the node's own idle look (devhub
#   lease/exec.rs `busy`: under IDLE_PCT % of a core, past 0.2 s, and under 1 MB of storage I/O since the quiet
#   began, or a process gone with what it had done). Storage I/O is `io`'s read_bytes and write_bytes, as the
#   lease's scope's io.stat counts it. A socket's or a pipe's traffic is none: a test polling its parked app's
#   remote every 50 ms moved 10-20 KB/s between its own processes at under 1% of a core, read as busy, and held
#   its unit 64 min (11-07). A build (no target's tests running: its compile, a cold JIT's, or its wait for the
#   box's JIT store) is never a hang, and nor is a unit at work, however long it takes: a bound from its warm
#   measure (twice it, then the quiet) failed a cold JIT's `makepad-fab --bin` HUNG at 672 s against a warm 66 s,
#   its first frame at 471 s and a test thread at a core in JIT code (11-09), and would fail every landing that
#   changes the JIT.
# - or, past twice its measure (MEASURE_S: its last run's seconds, 0: none yet), its tests run and make no progress,
#   by the same look, for its measure (at least two looks, at most HUNG_QUIET): the user's rule for a CI leg past
#   twice its measured time (11-02) is its JIT's capture and a failure with the cause, and a unit is held to its
#   own measure as a whole lease is to its class's (sched.rs say_stalled). Held to the 9 min alone, `test
#   relax-runner` (measured 27 s) sat 9 min, its harness parked reading a child that waited on nothing, and its
#   shard and box with it (L939783, 11-13). A build and a unit at work are still never stopped.
# - or its CPU is no work of its own: no new test result, no I/O and no process gone for HUNG_QUIET s while its
#   tests run, and every process of it busy over a second answers the JIT's why-hung with main idle (or waiting
#   on the GPU) and every busy thread of it in a shared library alone, no frame in the JIT's image or the
#   program's (driver_spin): a thread spinning in a GPU driver's fence wait. Counted as work, such a thread held
#   a unit 732 min (11-08), and a full run's `test makepad-ai-vulkan` (measured 37 s) 35 min, its main idle and
#   one thread at 94% in libnvidia-eglcore, until it was cancelled by hand (11-12). Asked once a minute past the
#   quiet; a process the JIT does not answer for, main at work, or a busy thread with a frame of its own code is
#   work.
# - or its JIT holds it: no new test result, no I/O and no process gone for its quiet while its tests run, and a
#   process of it answers the JIT's why-hung with main blocked on its JIT's own wait (the owner's request, or a
#   build in flight) for its quiet too (jit_blocked): a deadlock the JIT itself reports, whatever its threads'
#   CPU. Its line names the build waited on and its recorded holder. A full run's `ui_semantics` (measured
#   30 s) sat 48 min, main waiting on the owner and the owner on a build it held itself, the owner spinning
#   at a core, so read as work (11-19). Asked with driver_spin, once a minute past the quiet.
# A unit that spins in its own code runs on here: by its stacks a spin there is no different from work (six
# threads in `while !go` and a test thread spinning in a budget callback would have held one for ever, 11-09).
# Such a unit is said, never stopped: once its tests run BUSY_S s with no new test result (its busy measure,
# land_gate.sh's: far past its last one; 0: never), the watch keeps one sample of its state in <out>.busy (as
# <out>.hung's, with its side files under <out>.busy.*), into the lease's keep dir ($DEVHUB_KEEP/<out's dir's
# name>/) too, and says `GATEBUSY <unit> :: <epoch s of its last result> <sample's path in the keep dir> <what the
# sample says>` live on fd 4 (land_gate.sh's at_once: the shard's log, beside its GATESTART lines), which the
# master's check-in lists (bucket.rs slow_units) until the unit ends. A new result after it says `GATEBUSY <unit>
# :: 0`, and a later stall is sampled and said again. Main or the unit's owner decides what to do with it.
# Main or the user stops such a unit by hand (`devhub bucket stop <run> <unit> <why>`): the master tells its lease
# `stop <unit> :: <by> :: <why>` in $DEVHUB_TOLD (beside the dealer's lines, which start with a number), and at its
# next look the watch stops it as hung, `stopped by <by>: <why>, <s> s into the unit` its cause, with its capture.
# Its stop is read once its session's end is not (a unit that ended as it was told ended), before anything else
# (a build, a park, a unit at work), and only its own unit's (BUSY_UNIT): a stop for another unit of the shard,
# or a watch with no unit named (a --list), reads none. (An in-process hub's tick kept a Fab test's wait going
# 40 min beside its app at 0%, `grow_live`, and nothing but a cancel of the whole run could end it, 11-27.)
# Otherwise there is no time cap: a unit that works runs as long as it works. HUNG_QUIET is 9 min, a minute under
# its lease's own look (sched.rs QUIET_STALL_MS, 10 min), so a hung test fails as itself and never makes its lease
# look hung and hold its box (a makepad-app-amp test sat in a GStreamer pipeline, its lease idle 10 min with
# hundreds of packages to go, holding its box's WM restart until it was cancelled, 11-07).
# Before it stops them, the watch keeps their state in <out>.hung, the cause first: each JIT's `capture` (the
# first-frame timeout's: why-hung, every stack, waits, the JIT's queue, its HAL shell, pace and pump (the WM wire),
# its flight recording, kept beside as <out>.<pid>.mkpf), every thread's state, CPU over a second and kernel wait
# channel (a driver's own threads too, where a JIT's walk stops), the box's WMs' uptimes (a display reset under
# the unit) and the GPU's (nvidia-smi: said if it has not answered, never waited on past the capture).
# The most it held at once, in MB in <out>.peak (the tests run's GATEPEAK), and its five largest processes then in
# <out>.peak.by (peak_look). At each look, `<s into the unit> <KB its processes hold> <test results so far>` into
# <out>.rss: the timeline its tests' times are read against (land_gate.sh test_times).
# The watch records the most `run --unattended` processes seen together in the session in <out>.apps so the next
# shard can reserve two slots (one app took 80 s to start and another got too little CPU for its test to pass, 11-26).
# B: the JIT command for the captures (`makepad`); HUNG_QUIET, HUNG_LOOK (s between looks), IDLE_PCT; BUSY_S,
# BUSY_UNIT (its GATEBUSY and stop name); MEASURE_S; CEILING_MB; DEVHUB_TOLD (the lease's told lines, read for its stop). What sources this gives it its clock and /proc: `now`, `proc`, `nap`,
# wait_s <s>, read_gpu <file> and wall (the epoch s).
set -u
watch_here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
session=$1 out=$2
HUNG_QUIET=${HUNG_QUIET:-540} HUNG_LOOK=${HUNG_LOOK:-10} IDLE_PCT=${IDLE_PCT:-5} B=${B:-makepad}
BUSY_S=${BUSY_S:-0} BUSY_UNIT=${BUSY_UNIT:-} MEASURE_S=${MEASURE_S:-0} CEILING_MB=${CEILING_MB:-0}
# quiet_now: the quiet that fails it now, into quiet, and what it says of it into past: HUNG_QUIET, or past twice its
# measure, that measure (at least two looks, at most HUNG_QUIET)
quiet_now() {
  quiet=$HUNG_QUIET past=""
  [ "$MEASURE_S" -gt 0 ] && [ "$now" -ge $((2 * MEASURE_S)) ] || return 0
  local q=$MEASURE_S
  [ "$q" -ge $((2 * HUNG_LOOK)) ] || q=$((2 * HUNG_LOOK))
  [ "$q" -lt "$HUNG_QUIET" ] || return 0
  quiet=$q past=", past twice its measured $MEASURE_S s"
}
# unit_activity: the session's processes' CPU in µs (/proc stat utime, stime, cutime, cstime at 100 Hz), storage
# I/O bytes (io read_bytes + write_bytes) and resident memory in KB: their RSS now, summed (status VmRSS), and the
# largest one's own peak (VmHWM: between looks too; its pid in ua_hwm_pid) into ua_cpu, ua_io, ua_rss and ua_hwm,
# their pids into ua_pids and each one's RSS into ua_prss, without a fork. A process that exits between the glob and
# its read, or whose stat line comes back short, is skipped: under set -u its missing fields ended the watch, and its
# unit read HUNG with 10 passed and none failed (11-26)
unit_activity() {
  local p s f k v h r argv=() i
  ua_cpu=0; ua_io=0; ua_rss=0; ua_hwm=0; ua_hwm_pid=""; ua_pids=(); ua_prss=(); ua_apps=0
  for p in "$proc"/[0-9]*; do
    read -r s 2>/dev/null < "$p/stat" || continue
    s=${s##*) }; read -r -a f <<< "$s"
    [ "${f[3]-}" = "$session" ] || continue
    ua_pids+=("${p##*/}")
    if mapfile -d '' -t argv 2>/dev/null < "$p/cmdline"; then
      for ((i = 1; i + 1 < ${#argv[@]}; i++)); do
        if [[ ${argv[i]} = run && ${argv[i+1]} = --unattended ]]; then ua_apps=$((ua_apps + 1)); break; fi
      done
    fi
    ua_cpu=$((ua_cpu + (${f[11]:-0} + ${f[12]:-0} + ${f[13]:-0} + ${f[14]:-0}) * 10000))
    while read -r k v; do case $k in read_bytes:|write_bytes:) ua_io=$((ua_io + v));; esac; done 2>/dev/null < "$p/io"
    h=0 r=0
    while read -r k v _; do case $k in VmHWM:) h=$v;; VmRSS:) r=$v; break;; esac; done 2>/dev/null < "$p/status"
    ua_rss=$((ua_rss + r)); ua_prss+=("$r")
    [ "$h" -le "$ua_hwm" ] || { ua_hwm=$h; ua_hwm_pid=${p##*/}; }
  done
}
# gb <KB>: in GB to a tenth, into gbv; cmd_of <pid>: its command line cut to 80 characters (its name without one),
# into cmd; neither forks
gb() { local t=$(( ($1 * 10 + 524288) / 1048576 )); gbv="$((t / 10)).$((t % 10)) GB"; }
cmd_of() {
  local -a a=()
  mapfile -d '' -t a 2>/dev/null < "$proc/$1/cmdline"
  cmd="${a[*]}"
  [ -n "$cmd" ] || read -r cmd 2>/dev/null < "$proc/$1/comm" || cmd="pid $1"
  cmd=${cmd:0:80}
}
# peak_look: the most the unit held at once so far, in KB in peak: its processes' RSS summed at this look, or one
# process's own peak (VmHWM, between looks too) when that is more. Never their VmHWMs summed: peaks of different
# moments, and of processes long gone by then, read a force_mode unit's 12 GB as 30 GB, which every shard it
# was dealt to was fitted by (11-10). At a new peak, its five largest processes then, largest first, into
# <out>.peak.by: a build the unit set off is named
peak_look() {
  local i j k n=${#ua_pids[@]} by="" idx=()
  [ "$ua_apps" -le "$apps_max" ] || apps_max=$ua_apps
  if [ "$ua_hwm" -gt "$ua_rss" ]; then
    [ "$ua_hwm" -gt "$peak" ] || return 0
    peak=$ua_hwm; gb "$ua_hwm"; cmd_of "$ua_hwm_pid"
    by="$gbv $cmd (its own peak, between looks)"
  else
    [ "$ua_rss" -gt "$peak" ] || return 0
    peak=$ua_rss
    for ((i = 0; i < n; i++)); do idx+=("$i"); done
    for ((i = 0; i < n && i < 5; i++)); do
      for ((j = i + 1; j < n; j++)); do
        [ "${ua_prss[idx[j]]}" -le "${ua_prss[idx[i]]}" ] || { k=${idx[i]}; idx[i]=${idx[j]}; idx[j]=$k; }
      done
      gb "${ua_prss[idx[i]]}"; cmd_of "${ua_pids[idx[i]]}"
      by+="${by:+; }$gbv $cmd"
    done
  fi
  printf '%s\n' "$by" > "$out.peak.by"
}
# parked_line: the first park of the unit that waits past a look, from <out> and its processes' session logs
# (tui.rs: $TMPDIR/relax-session-<pid>-<ns>.log), with the compile error it parked at; none: empty
parked_line() {
  local f files=("$out") line s p
  for p in "${ua_pids[@]}"; do
    for f in "${TMPDIR:-/tmp}/relax-session-$p-"*.log; do [ -e "$f" ] && files+=("$f"); done
  done
  for f in "${files[@]}"; do
    while IFS= read -r line; do
      case $line in
        "relax: panic parked on thread "*" s -- attach: "*)
          s=${line% s -- attach: *}; s=${s##* for }
          [[ $s =~ ^[0-9]+$ ]] && [ "$s" -le "$HUNG_LOOK" ] && continue ;;
        *"compile error parked"*)
          p=$(grep -m1 -E 'compile error in ' "$f" 2>/dev/null | cut -c1-300)
          [ -z "$p" ] || line="$p; $line" ;;
      esac
      echo "${line:0:600}"; return
    done < <(grep -E '^relax: (panic parked on thread |compile error parked on thread |stale access parked as P[0-9]|.* -- parked as P[0-9]+ \(the app holds still)' "$f" 2>/dev/null)
  done
}
# out_state: from the unit's output, the test results it reported (out_results) and whether a target's tests run
# now (out_in 1: a `running N tests` has no `test result:` of its own after it). A test that runs one of its
# target's tests again in a child process whose output is the unit's (the harness's self-exec) adds the child's own
# `running 1 test` to `test result:` inside its target's: nested, not its target's end. Read as its end, it made
# the rest of relax-compiler's tests a build here, and one idle in a test that waited on such a child held its
# shard 28 min to 1h38m, never HUNG, and its run ended with no verdict, three times (11-11, 11-12)
out_state() {
  read -r out_results out_in < <(awk '/^running [0-9]+ tests?$/ { d++ } /^test result:/ { if (d) d-- } /^test .* \.\.\. / { n++ } END { print n + 0, (d > 0) }' "$out" 2>/dev/null)
}
# threads <pid>...: each thread of them: its state, its CPU in % of a core over a second, its kernel wait channel
threads() {
  local p t s f n=() c0=() i=0
  for p in "$@"; do for t in "$proc/$p"/task/[0-9]*; do
    read -r s 2>/dev/null < "$t/stat" || continue
    s=${s##*) }; read -r -a f <<< "$s"; n+=("${t#"$proc"/}"); c0+=($((${f[11]:-0} + ${f[12]:-0})))
  done; done
  wait_s 1
  for t in "${n[@]}"; do
    read -r s 2>/dev/null < "$proc/$t/stat" || { i=$((i + 1)); continue; }
    local comm=${s#*(}; comm=${comm%)*}; s=${s##*) }; read -r -a f <<< "$s"
    echo "  $t $comm ${f[0]-?} $((${f[11]:-0} + ${f[12]:-0} - c0[i]))% wchan $(cat "$proc/$t/wchan" 2>/dev/null)"
    i=$((i + 1))
  done
}
# keep_state <file> <why> <side>: its processes' state into <file>, the cause first (the header's list), its side
# files (the GPU's answer, the JITs' flight recordings) as <side>.gpu and <side>.<pid>.mkpf; what the JIT says
# into cause and the busiest thread into top
keep_state() {
  local file=$1 why=$2 side=$3 gpu=$3.gpu th caps="" p a path c
  cause="" top=""
  unit_activity
  # the GPU's read first, beside the rest
  read_gpu "$gpu"
  # its threads as they are, before the captures make its JITs busy
  th=$(threads "${ua_pids[@]}")
  for p in "${ua_pids[@]}"; do
    a=$($B inspect "$p" capture "why=the tests gate: $why" as=json 2>&1 | head -c 20000)
    path=$(sed -n 's/.*"path":"\([^"]*\)".*/\1/p' <<< "$a" | head -1)
    c=$(sed -n 's/.*"cause":"\(\([^"\\]\|\\.\)*\)".*/\1/p' <<< "$a" | head -1)
    [ -n "$cause" ] || cause=$c
    caps+="-- pid $p: capture${path:+ $path}"$'\n'
    if [ -n "$path" ] && [ -f "$path" ]; then
      caps+=$(head -c 600000 "$path")$'\n'
      [ ! -f "${path%.txt}.mkpf" ] || cp "${path%.txt}.mkpf" "$side.$p.mkpf"
    else
      caps+="$a"$'\n'
    fi
  done
  # the busiest thread: a spin the JIT's walk cannot follow (into a driver without unwind tables) still shows here
  top=$(awk '{ for (i = 2; i <= NF; i++) if ($i ~ /^[0-9]+%$/ && $i + 0 > best) { best = $i + 0; line = $0 } } END { if (best > 0) print line }' <<< "$th" | sed 's/^ *//')
  { echo "== $why${cause:+; Relax says: $cause}${top:+; the busiest thread: $top}; their state"
    echo "-- threads (pid/task/tid, name, state, % of a core over 1 s, kernel wait channel)"; echo "$th"
    echo "-- the box's WMs"
    $B inspect list 2>/dev/null | sed -n 's/.*"pid":\([0-9]*\),"app":"\([^"]*wm[^"]*\)".*/\1 \2/p' | while read -r p a; do
      echo "  $a pid $p up $(ps -o etimes= -p "$p" 2>/dev/null | tr -d ' ') s"
    done
    echo "-- the GPU"
    if [ ! -e "$gpu" ]; then echo "  (no nvidia-smi on this box)"
    elif grep -q '^== answered$' "$gpu"; then grep -v '^== answered$' "$gpu"
    else echo "  (nvidia-smi has not answered by the end of the capture: the driver may be stuck)"; cat "$gpu"; fi
    printf '%s' "$caps"; } > "$file" 2>&1
}
# keep_memory <file> <why>: what the unit holds into <file>, the cause first. Its processes are stopped (SIGSTOP) so it
# grows no further; the largest goes on for its JIT's answers alone, each at most 20 s.
keep_memory() {
  local file=$1 why=$2 p i big="" most=0
  for p in "${ua_pids[@]}"; do kill -STOP "$p" 2>/dev/null; done
  for i in "${!ua_pids[@]}"; do [ "${ua_prss[i]}" -le "$most" ] || { most=${ua_prss[i]} big=${ua_pids[i]}; }; done
  { echo "== $why; their state"
    echo "-- its processes, the largest first"
    for i in "${!ua_pids[@]}"; do gb "${ua_prss[i]}"; cmd_of "${ua_pids[i]}"; echo "${ua_prss[i]}   $gbv pid ${ua_pids[i]} $cmd"; done | sort -rn | head -12 | cut -d' ' -f2-
    echo "-- pid $big: its resident memory by mapping (GB, mappings, name)"
    # (a mapping's header line: <from>-<to> <perms> <offset> <dev> <inode> [<name>])
    awk '/^[0-9a-f]+-[0-9a-f]+ / { name = $6; for (i = 7; i <= NF; i++) name = name " " $i; if (name == "") name = "anonymous " $2; n[name]++; next }
      /^Rss:/ { kb[name] += $2 } END { for (m in kb) printf "%d\t  %.2f %d %s\n", kb[m], kb[m] / 1048576, n[m], m }' "$proc/$big/smaps" 2>/dev/null | sort -rn | head -12 | cut -f2-
    kill -CONT "$big" 2>/dev/null
    echo "-- Relax's account of pid $big"
    timeout -k 1 20 $B inspect "$big" memory 2>&1 | head -c 20000 | sed 's/^/  /'
    echo; echo "-- its stacks"
    timeout -k 1 20 $B inspect "$big" capture "why=the tests gate: $why" 2>&1 | head -c 600000; } > "$file" 2>&1
}
# driver_spin: the unit's threads busy over a second (threads), when each of their processes answers the JIT's
# why-hung with main idle or waiting on the GPU and each thread of it busy in that probe (its own line's cpu_pct,
# or other_threads' `<name> T<n> <state> <pct>%: <top>`) runs in shared libraries alone: what spins, as `pid 7:
# main idle, T28 94% in libnvidia-eglcore.so.610.57.04`; else empty (none busy, no answer, main at work, or a
# frame of its own)
driver_spin() {
  local th p a d said="" pids=()
  th=$(threads "${ua_pids[@]}")
  while read -r p; do pids+=("$p"); done < <(awk -v min="$IDLE_PCT" '{ for (i = 2; i < NF; i++) if ($i ~ /^[0-9]+%$/ && $(i + 1) == "wchan" && $i + 0 >= min) { split($1, t, "/"); print t[1]; break } }' <<< "$th" | sort -u)
  [ "${#pids[@]}" -gt 0 ] || return 0
  for p in "${pids[@]}"; do
    a=$($B inspect "$p" why-hung as=json 2>/dev/null | head -c 200000)
    d=$(awk -v min="$IDLE_PCT" '
      function lib(m) { return m ~ /\.(so|dylib|dll)(\.[0-9]+)*$/ }
      /^\{"verdict":/ { match($0, /"verdict":"[^"]*"/); v = substr($0, RSTART + 11, RLENGTH - 12) }
      /^\{"thread":/ {
        c = 0; if (match($0, /"cpu_pct":[0-9.]+/)) c = substr($0, RSTART + 10, RLENGTH - 10) + 0
        if (c < min) next
        id = "?"; if (match($0, /"id":"[^"]*"/)) id = substr($0, RSTART + 6, RLENGTH - 7)
        r = $0; n = 0; in1 = ""
        while (match(r, /"in":"[^"]*"/)) { m = substr(r, RSTART + 6, RLENGTH - 7); r = substr(r, RSTART + RLENGTH); n++; if (!lib(m)) own = 1; else if (in1 == "") in1 = m }
        if (!n) own = 1; else spin = spin (spin == "" ? "" : ", ") id " " c "% in " in1
      }
      /^\{"other_threads":/ {
        r = $0
        while (match(r, / T[0-9]+ [a-z ]+ [0-9]+%: [^"]*/)) {
          e = substr(r, RSTART, RLENGTH); r = substr(r, RSTART + RLENGTH)
          split(e, h, "%: "); c = h[1]; sub(/.* /, "", c)
          if (c + 0 < min) continue
          m = h[2]; sub(/\+0x[0-9a-f]+$/, "", m)
          if (!lib(m)) own = 1; else { split(e, w, " "); spin = spin (spin == "" ? "" : ", ") w[1] " " c "% in " m }
        }
      }
      END { if (!own && spin != "" && (v == "idle" || v == "gpu wait")) print "main " v ", " spin }' <<< "$a")
    [ -n "$d" ] || return 0
    said+="${said:+; }pid $p: $d"
  done
  echo "$said"
}
# jit_blocked: the first process of the unit whose JIT's why-hung says main is blocked on its JIT's own wait (main
# waits on the owner's request or on a build in flight) for $quiet s or more, as `pid 7: main blocked on its Relax Compiler for
# 608.8 s, on build #292211 core::mem::drop, whose recorded holder is run-owner (T37)` (the build and its holder when
# the JIT's chain names one); else empty (no answer, main at work, or blocked on its own program's waits)
jit_blocked() {
  local p a d
  for p in "${ua_pids[@]}"; do
    a=$($B inspect "$p" why-hung as=json 2>/dev/null | head -c 200000)
    d=$(awk -v min="$quiet" '
      /^\{"verdict":/ {
        if (!match($0, /"verdict":"[^"]*"/) || substr($0, RSTART + 11, RLENGTH - 12) != "blocked") exit
        if (!match($0, /"why":"([^"\\]|\\.)*"/)) exit
        w = substr($0, RSTART + 7, RLENGTH - 8)
        if (substr(w, 1, 17) != "main is blocked: ") exit
        first = substr(w, 18); i = index(first, " -> "); if (i) first = substr(first, 1, i - 1)
        if (!index(first, "waits: owner (") && !index(first, "waits: build #")) exit
        if (!match(first, / for [0-9.]+ s/)) exit
        s = substr(first, RSTART + 5, RLENGTH - 7)
        if (s + 0 < min) exit
        b = ""; i = index(w, "waits: build #")
        if (i) {
          r = substr(w, i + 7); j = index(r, " held by ")
          if (j) { name = substr(r, 1, j - 1); r = substr(r, j + 9); k = index(r, " for "); if (k) b = ", on " name ", whose recorded holder is " substr(r, 1, k - 1) }
        }
        print "main blocked on its Relax Compiler for " s " s" b
        exit
      }' <<< "$a")
    [ -z "$d" ] || { echo "pid $p: $d"; return 0; }
  done
}
# look_line: this look into <out>.rss (no fork)
look_line() { printf '%s %s %s\n' "$now" "$ua_rss" "$out_results" >> "$out.rss"; }
# say <line>: live, on fd 4 (land_gate.sh's at_once: the shard's log); none there, nowhere
say() { { printf '%s\n' "$1" >&4; } 2> /dev/null || :; }
# busy_said: its stall was said (GATEBUSY); moved: when its tests last moved (a build, a new result); r1: its results then
busy_said="" moved=0 r1=0
# told_fd, told_buf: $DEVHUB_TOLD, open once it is there, and the start of a line its writer has not ended yet
told_fd="" told_buf="" stop_why=""
# stop_line: a stop told for this unit (`stop $BUSY_UNIT :: <by> :: <why>`) since the last look, its cause into
# stop_why; only the lines appended since (no fork, nothing read twice)
stop_line() {
  local line rest who msg prefix="stop ${BUSY_UNIT:-} :: "
  [ -n "${BUSY_UNIT:-}" ] && [ -n "${DEVHUB_TOLD:-}" ] || return 1
  if [ -z "$told_fd" ]; then
    [ -r "$DEVHUB_TOLD" ] || return 1
    exec {told_fd}< "$DEVHUB_TOLD" || { told_fd=""; return 1; }
  fi
  while :; do
    # (a line not ended yet waits in told_buf for the rest)
    if IFS= read -r -u "$told_fd" line; then line=$told_buf$line told_buf=""; else told_buf+=$line; return 1; fi
    [[ $line == "$prefix"* ]] || continue
    rest=${line#"$prefix"}
    if [[ $rest == *" :: "* ]]; then who=${rest%% :: *} msg=${rest#* :: }; else who=${rest% ::} msg=""; fi
    stop_why="stopped by ${who:-main}${msg:+: $msg}, $now s into the unit"
    return 0
  done
}
stop() {
  echo $((peak / 1024)) > "$out.peak"; echo "$apps_max" > "$out.apps"
  [ -z "$told_fd" ] || { exec {told_fd}<&-; told_fd=""; }
}
peak=0 apps_max=0
trap '[ -z "$nap" ] || kill "$nap" 2>/dev/null; stop; exit 0' TERM
since=$now rsince=$now spin_at=0
unit_activity; c0=$ua_cpu; i0=$ua_io; peak_look
out_state; r0=$out_results; look_line
why=""
while :; do
  wait_s "$HUNG_LOOK"
  unit_activity; over=$(( (now - since) * 1000000 ))
  peak_look
  # (its session's leader is the unit's own process, setsid in place: it leads it while it lives)
  if [ "${#ua_pids[@]}" = 0 ] && [ ! -e "$proc/$session" ]; then
    echo "its session has no process left, $now s into the unit: the unit ended" > "$out.ended"; stop; exit 0
  fi
  if stop_line; then why=$stop_why; break; fi
  if [ "$CEILING_MB" -gt 0 ] && [ "$ua_rss" -gt $((CEILING_MB * 1024)) ]; then
    gb "$ua_rss"; held=$gbv; gb $((CEILING_MB * 1024))
    why="memory: it held $held, past its ceiling of $gbv ($(head -c 200 "$out.peak.by" | tr '\n' ' ')), $now s into the unit"
    stop; keep_memory "$out.hung" "$why"; memory_kept=1; break
  fi
  parked=$(parked_line)
  if [ -n "$parked" ]; then why="a process of it parked, which nobody resumes in a gate: $parked"; break; fi
  out_state; look_line
  # its tests moved (a build, a new result), or they ran BUSY_S s since with no new result: a stall, said once
  if [ "$out_in" != 1 ] || [ "$out_results" -gt "$r1" ]; then
    if [ -n "$busy_said" ]; then
      say "GATEBUSY $BUSY_UNIT :: 0"
      if [ -n "${kept_busy_dir:-}" ]; then
        python3 -I "$watch_here/test_failures.py" --manifest "$DEVHUB_KEEP/$kept_busy_dir/gate-manifest.jsonl" --kind busy_clear --unit "$BUSY_UNIT" 4>&-
      fi
    fi
    busy_said="" moved=$now r1=$out_results
  elif [ "$BUSY_S" -gt 0 ] && [ -z "$busy_said" ] && [ $((now - moved)) -ge "$BUSY_S" ]; then
    keep_state "$out.busy" "busy: no new test result for $((now - moved)) s while its tests ran, $now s into the unit; nothing stops it" "$out.busy"
    busy_dir=$(basename "$(dirname "$out")"); busy_file=$(basename "$out").busy
    kept=$busy_dir/$busy_file; kept_busy_dir=""
    if [ -n "${DEVHUB_KEEP:-}" ]; then
      valid=1
      for seg in "$busy_dir" "$busy_file"; do
        case "$seg" in ""|"."|".."|-*|*/*|*\\*|*[[:space:][:cntrl:]]*) valid="";; esac
      done
      if [ -n "$valid" ] && mkdir -p -- "$DEVHUB_KEEP/$busy_dir" && cp -p -- "$out.busy" "$DEVHUB_KEEP/$kept" && [ -f "$watch_here/test_failures.py" ]; then
        python3 -I "$watch_here/test_failures.py" --manifest "$DEVHUB_KEEP/$busy_dir/gate-manifest.jsonl" \
          --run-pointer "$DEVHUB_KEEP/gate-run.${DEVHUB_LEASE:-local}" "$busy_dir" --kind busy --unit "$BUSY_UNIT" "$busy_file" 4>&- && kept_busy_dir=$busy_dir
      fi
    fi
    s="${cause:+Relax says: $cause; }${top:+the busiest thread: $top}"
    say "GATEBUSY $BUSY_UNIT :: $(( $(wall) - (now - moved) )) $kept ${s:0:300}"
    busy_said=1
  fi
  # progress: a build (no target's tests run), a new test result, a process gone with what it had done or storage
  # I/O; its CPU past IDLE_PCT of a core too, unless that CPU spins outside its code past the quiet (driver_spin)
  if [ "$out_in" != 1 ] || [ "$out_results" -gt "$r0" ] || [ "$ua_cpu" -lt "$c0" ] || [ "$ua_io" -lt "$i0" ] || [ $((ua_io - i0)) -gt 1048576 ]; then
    since=$now rsince=$now; c0=$ua_cpu; i0=$ua_io; r0=$out_results; continue
  fi
  quiet_now
  if [ $((ua_cpu - c0)) -gt $(( over * IDLE_PCT / 100 > 200000 ? over * IDLE_PCT / 100 : 200000 )) ]; then
    since=$now; c0=$ua_cpu; i0=$ua_io
    if [ $((now - rsince)) -ge "$quiet" ] && [ "$now" -ge "$spin_at" ]; then
      spin_at=$((now + 60)); spin=$(driver_spin)
      if [ -n "$spin" ]; then why="its processes did no work of their own (no test result, no I/O; their CPU a spin outside their code: $spin) for $((now - rsince)) s while its tests ran, $now s into the unit$past"; break; fi
      held=$(jit_blocked)
      if [ -n "$held" ]; then why="its Relax Compiler held it (no test result, no I/O; $held) for $((now - rsince)) s while its tests ran, $now s into the unit$past"; break; fi
    fi
    continue
  fi
  if [ $((now - since)) -ge "$quiet" ]; then why="its processes did nothing (no test result, under $IDLE_PCT% of a core, no I/O) for $((now - since)) s while its tests ran, $now s into the unit$past"; break; fi
done
stop
[ -n "${memory_kept:-}" ] || keep_state "$out.hung" "$why" "$out"
# its processes only: the session started for it
for p in "$proc"/[0-9]*; do
  read -r s 2>/dev/null < "$p/stat" || continue
  s=${s##*) }; read -r -a f <<< "$s"
  [ "${f[3]-}" = "$session" ] && kill -KILL "${p##*/}" 2>/dev/null
done
exit 0
