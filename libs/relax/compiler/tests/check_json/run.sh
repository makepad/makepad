#!/bin/bash
set -eu
H=$(cd "$(dirname "$0")" && pwd)
BIN=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
T=$(mktemp -d "${TMPDIR:-/tmp}/tmp.XXXXXXXXXX")
export RELAX_CACHE=off
export RELAX_STD="$H/../../std"
export RELAX_CACHE_DIR="$T/target"
: > "$T/actual"
for source in main.rs ok.rs; do
  python3 - "$H" "$source" "$T/units.json" <<'PY'
import json, sys
h, source, out = sys.argv[1:]
json.dump({'version':1,'roots':[0],'units':[{'pkg_id':'path+file://'+h+'#check_json@0.1.0','target':{'kind':['bin'],'name':'check_json','src_path':h+'/'+source,'edition':'2021'},'mode':'build','features':[],'dependencies':[]}]},open(out,'w'))
PY
  set +e
  # J1 includes lowering/codegen diagnostics; those are opt-in for the warm checker.
  "$BIN" check --deep --json --units "$T/units.json" check_json > "$T/raw" 2> "$T/stderr"
  status=$?
  set -e
  expected_status=1
  if [ "$source" = ok.rs ]; then expected_status=0; fi
  [ "$status" -eq "$expected_status" ] || { cat "$T/raw" "$T/stderr"; echo "unexpected status: $status (artifacts: $T)"; exit 1; }
  [ ! -s "$T/stderr" ] || { cat "$T/stderr"; echo "unexpected human output in JSON mode"; exit 1; }
  python3 - "$H" "$T/raw" "$T/actual" <<'PY'
import json,sys
h,source,out=sys.argv[1:]
rows=[json.loads(line) for line in open(source)]
assert rows[-1]['type']=='summary'
assert isinstance(rows[-1]['ms'],int) and rows[-1]['ms']>=0
assert rows[-1]['errors'] == sum(d['severity'] == 'error' for d in rows[:-1])
assert rows[-1]['warnings'] == sum(d['severity'] == 'warning' for d in rows[:-1])
rows[-1]['ms']=0
for d in rows[:-1]:
    d['file']=d['file'].removeprefix(h+'/')
    # a note names its place with the file's path too ("in this macro invocation: <path>:6:1")
    d['notes']=[n.replace(h+'/','') for n in d['notes']]
    if d['suggestion'] and d['suggestion']['replacement']:
        d['suggestion']['replacement'][0]=d['suggestion']['replacement'][0].removeprefix(h+'/')
with open(out,'a') as f:
    for d in rows: f.write(json.dumps(d,ensure_ascii=False,separators=(',',':'))+'\n')
PY
done
cat > "$T/expected" <<'EXPECTED'
{"severity":"error","code":"E0432","message":"unresolved import `crate::Widgte`","file":"main.rs","line":3,"col":12,"end_line":3,"end_col":18,"phase":"resolve","notes":[],"suggestion":{"message":"did you mean `Widget`?","replacement":["main.rs",3,12,3,18,"Widget"]}}
{"severity":"error","code":"RM0001","message":"cannot find macro `greetign` in this scope","file":"main.rs","line":9,"col":1,"end_line":9,"end_col":9,"phase":"macro","notes":[],"suggestion":null}
{"severity":"error","code":"E0425","message":"cannot find type `Widgte` in this scope","file":"main.rs","line":4,"col":11,"end_line":4,"end_col":17,"phase":"typeck","notes":[],"suggestion":{"message":"did you mean `Widget`?","replacement":["main.rs",4,11,4,17,"Widget"]}}
{"severity":"error","code":"E0425","message":"cannot find type `Missing` in this scope","file":"main.rs","line":5,"col":44,"end_line":5,"end_col":51,"phase":"typeck","notes":["in this macro invocation: main.rs:6:1"],"suggestion":null}
{"severity":"warning","code":"RW0001","message":"warning: unused macro definition: `greeting` [unused_macros]","file":"main.rs","line":8,"col":14,"end_line":8,"end_col":14,"phase":"lint","notes":[],"suggestion":null}
{"type":"summary","errors":4,"warnings":1,"ms":0}
{"type":"summary","errors":0,"warnings":0,"ms":0}
EXPECTED
if ! diff -u "$T/expected" "$T/actual"; then
  cat "$T/stderr"
  echo "check_json: FAILED (artifacts: $T)"
  exit 1
fi
rm -rf "$T"
echo "check_json: ok"
