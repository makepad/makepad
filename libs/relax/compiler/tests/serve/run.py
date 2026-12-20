#!/usr/bin/env python3
"""Socket protocol (a Unix socket; loopback TCP on Windows) and CLI integration. Fixture copies and logs survive for inspection.
run.py [/path/to/relax] (the relax binary, or makepad's; without one, from a makepad checkout's
workspace root: makepad's host build)."""
import concurrent.futures, json, os, pathlib, shutil, signal, socket, subprocess, sys, tempfile, time
if len(sys.argv) > 1:
    relax = pathlib.Path(sys.argv[1]).resolve()
else:
    subprocess.run(['cargo', 'build', '--profile', 'host', '-q', '-p', 'makepad-run', '--bin', 'makepad'], check=True)
    relax = pathlib.Path(os.environ.get('CARGO_TARGET_DIR', 'target')).resolve() / 'host' / ('makepad.exe' if os.name == 'nt' else 'makepad')
here = pathlib.Path(__file__).resolve().parent
work = pathlib.Path(tempfile.mkdtemp(prefix='relax-serve-'))
fixture = work / 'fixture'
shutil.copytree(here / 'fixture', fixture)
cache = work / 'cache'
env = dict(os.environ, RELAX_CACHE_DIR=str(cache), RELAX_CACHE='off',
           RELAX_STD=str(here.parents[1] / 'std'),
           CARGO_NET_OFFLINE='true', RELAX_OFFLINE='1')
source = fixture / 'main.rs'
original = source.read_text()
fixed = original.replace('Missing', 'i32')
log = open(work / 'serve.log', 'w')
child = subprocess.Popen([str(relax), 'serve', '--workspace', str(fixture)], env=env, stdout=log, stderr=log)
endpoint = None
stale = None
# A check server of another build (what an upgrade leaves running): every answer names its compiler
# and carries a verdict this build would not give. On a loopback port (a build before the Unix
# sockets), or on a Unix socket at the path given.
STALE_SERVER = """
import json, socket, sys
if len(sys.argv) > 1:
    s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen(); print(sys.argv[1], flush=True)
else:
    s = socket.socket(); s.bind(('127.0.0.1', 0)); s.listen(); print(s.getsockname()[1], flush=True)
# (a client that only probes whether it still listens closes at once: it is no reason to stop)
while True:
    c, _ = s.accept(); f = c.makefile('rwb')
    try:
        f.readline()
        f.write(json.dumps(dict(id=1, result=dict(workspace='', compiler='stale build', packages=[], uptime_s=0,
            diagnostics=[dict(code='E0373', message='a stale verdict')], summary=dict(errors=1)))).encode() + b'\\n')
        f.flush()
    except OSError: pass
    try: c.close()
    except OSError: pass
"""

def parse_endpoint(text):
    """(address, token, pid): `unix <socket path> <token> <pid>` or the TCP `<port> <token> <pid>`."""
    text = text.rstrip('\n')
    if text.startswith('unix '):
        path, token, pid = text[5:].rsplit(' ', 2)
        return path, token, int(pid)
    port, token, pid = text.split()
    return ('127.0.0.1', int(port)), token, int(pid)

def published(path):
    try: return parse_endpoint(path.read_text())
    except (OSError, ValueError): return None

def await_endpoint():
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        entries = list(cache.glob('serve/*/endpoint'))
        if entries and published(entries[0]):
            return entries[0]
        assert child.poll() is None, (child.returncode, (work/'serve.log').read_text())
        time.sleep(.02)
    raise AssertionError('endpoint timeout')

class Client:
    def __init__(self, token=None):
        address, self.token, _ = parse_endpoint(endpoint.read_text())
        if token is not None: self.token = token
        if isinstance(address, str):
            self.socket = socket.socket(socket.AF_UNIX); self.socket.settimeout(180); self.socket.connect(address)
        else:
            self.socket = socket.create_connection(address, timeout=180)
        self.file = self.socket.makefile('rwb')
        self.id = 0
    def call(self, method, **params):
        self.id += 1
        self.file.write((json.dumps(dict(id=self.id, token=self.token, method=method, params=params))+'\n').encode())
        self.file.flush()
        reply = json.loads(self.file.readline())
        assert reply['id'] == self.id, reply
        assert 'error' not in reply, reply
        return reply['result']
    def close(self):
        self.file.close(); self.socket.close()

def cli(*args):
    p = subprocess.run([str(relax), *args], cwd=fixture, env=env, text=True, capture_output=True, timeout=180)
    return p, [json.loads(s) for s in p.stdout.splitlines()]

def stable(rows):
    rows = [dict(r) for r in rows]
    rows[-1]['ms'] = 0
    return rows

def position(anchor, token):
    lines = fixed.splitlines()
    line = next(i for i,l in enumerate(lines) if anchor in l)
    return dict(path=str(source), line=line+1, col=lines[line].index(token)+1)

try:
    endpoint = await_endpoint()
    assert len(endpoint.parent.name) == 16
    if os.name != 'nt':
        assert endpoint.stat().st_mode & 0o777 == 0o600
        sock = pathlib.Path(published(endpoint)[0])
        assert endpoint.read_text().startswith('unix ') and sock.is_socket() and sock.stat().st_mode & 0o777 == 0o600, endpoint.read_text()
        assert len(str(sock)) <= 96, sock
    duplicate = subprocess.run([str(relax), 'serve'], cwd=fixture, env=env, capture_output=True, text=True, timeout=20)
    assert duplicate.returncode == 0 and duplicate.stdout == endpoint.read_text(), duplicate
    client = Client()
    assert client.call('status')['packages'] == []
    initial = client.call('check', pkg='serve_fixture')
    print('initial warm check:', initial['summary'], flush=True)
    one, rows = cli('check', '--no-serve', '--json', 'serve_fixture')
    assert one.returncode == 1 and not one.stderr, one.stderr
    assert initial['diagnostics'] == rows[:-1], (initial, rows)
    assert any(d['code'] == 'E0425' for d in initial['diagnostics'])
    auto, auto_rows = cli('check', '--json', 'serve_fixture')
    assert auto.returncode == one.returncode and stable(auto_rows) == stable(rows), (auto, rows)
    client.call('didChange', path=str(source), text=fixed)
    clean = client.call('check', pkg='serve_fixture')
    print('fixed warm check:', clean['summary'], flush=True)
    assert clean['diagnostics'] == [], clean
    for anchor, token, kind, typ in [('let field', 'local', 'local', 'Counter'), ('let field', 'value', 'field', 'i32'), ('let call', 'read', 'fn', 'i32')]:
        value = client.call('hover', **position(anchor,token))
        assert value and value['kind'] == kind and typ in value['type'], (token,value)
        print('hover', token, value, flush=True)
    defs = client.call('definition', **position('let _result','helper'))
    assert defs and defs[0]['line'] == 13, defs
    schema = client.call('schema', pkg='serve_fixture', path='crate::Counter')
    assert schema['kind'] == 'struct' and 'documented counter' in schema['docs'] and 'Used by' in schema['docs'], schema
    assert schema['fields'][0]['type'] == 'i32' and 'Current count' in schema['fields'][0]['docs'], schema
    assert any(m['name'] == 'read' and 'Read the count' in m['docs'] for m in schema['methods']), schema
    assert client.call('status')['packages'][0]['items'] >= 3
    other = client.call('schema', pkg='serve_other', path='Other')
    assert other['traits'] and any(m['name']=='read' for m in other['methods']), other
    variants = client.call('schema', pkg='serve_other', path='Choice')['variants']
    assert [v['name'] for v in variants] == ['Empty','Value','Named'], variants
    assert variants[1]['fields'][0]['type'] == 'u32'
    assert len(client.call('status')['packages']) == 2
    nested = subprocess.run([str(relax),'check','--json','serve_other'],cwd=fixture/'other',env=env,capture_output=True,text=True,timeout=180)
    assert nested.returncode == 0 and len(list(cache.glob('serve/*/endpoint'))) == 1, nested
    # Loading a second package must not invalidate the first package's editor state.
    assert client.call('hover', **position('let field','value'))['type'] == 'i32'
    # Several connections share the same package writer.
    def parallel(_):
        c = Client()
        try: return c.call('check', pkg='serve_fixture')['diagnostics']
        finally: c.close()
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        assert list(pool.map(parallel, range(4))) == [[],[],[],[]]
    # Unsaved content survives disk edits; text:null restores the disk version.
    source.write_text(original + '\n')
    time.sleep(.25)
    assert client.call('check', pkg='serve_fixture')['diagnostics'] == []
    client.call('didChange', path=str(source), text=None)
    assert client.call('check', pkg='serve_fixture')['diagnostics']
    # Watcher pushes after a real edit; a separate connection avoids event/response mixing.
    subscriber = Client()
    subscriber.call('subscribe', pkg='serve_fixture')
    source.write_text(fixed)
    event = json.loads(subscriber.file.readline())
    assert event['event'] == 'diagnostics' and event['pkg'] == 'serve_fixture' and not event['diagnostics'], event
    print('watch warm check:', event['summary'], flush=True)
    subscriber.close()
    source.write_text(fixed.replace('#[allow(dead_code)] ', ''))
    one, one_rows = cli('check', '--no-serve', '--json', 'serve_fixture')
    auto, serve_rows = cli('check', '--json', 'serve_fixture')
    assert one.returncode == auto.returncode == 0, (one.stderr, auto.stderr)
    assert stable(serve_rows) == stable(one_rows), (serve_rows, one_rows)
    warning, summary = one_rows
    assert summary['errors'] == 0 and summary['warnings'] == 1, summary
    assert (warning['severity'], warning['code'], warning['phase'], warning['line'], warning['col']) == ('warning', 'RW0001', 'lint', 12, 4), warning
    assert 'dead_code' in warning['message'], warning
    source.write_text(fixed)
    one, rows = cli('check', '--no-serve', '--json', 'serve_fixture')
    auto, auto_rows = cli('check', '--json', 'serve_fixture')
    assert one.returncode == auto.returncode == 0 and stable(rows) == stable(auto_rows)
    for method,args in [('schema',['Counter']),('hover',[str(source),'16','23']),('definition',[str(source),'18','19'])]:
        p,_ = cli(method,'serve_fixture',*args)
        assert p.returncode == 0, (method,p.stderr)
    # An edit of a manifest drops the package; its next check loads it again, as one-shot would.
    manifest = fixture / 'Cargo.toml'
    plain = manifest.read_text()
    manifest.write_text(plain.replace('[[bin]]', '[dependencies]\nserve_other = { path = "other" }\n[[bin]]'))
    reloaded = client.call('check', pkg='serve_fixture')
    one, rows = cli('check', '--no-serve', '--json', 'serve_fixture')
    assert reloaded['diagnostics'] == rows[:-1], (reloaded, rows)
    assert 'a manifest of serve_fixture changed' in (work/'serve.log').read_text()
    manifest.write_text(plain)
    assert client.call('check', pkg='serve_fixture')['diagnostics'] == [], 'the restored manifest loads the package again'
    one, rows = cli('check', '--no-serve', '--json', 'serve_fixture')
    bad = Client('0'*64)
    bad.file.write(b'{"id":7,"token":"bad","method":"status","params":{}}\n'); bad.file.flush()
    assert json.loads(bad.file.readline())['error']['code'] == -32001
    assert bad.file.readline() == b''
    bad.close()
    malformed = Client()
    malformed.file.write(b'{\n'); malformed.file.flush()
    assert json.loads(malformed.file.readline())['error']['code'] == -32700
    malformed.close()
    socket_path = published(endpoint)[0]
    client.call('shutdown'); client.close()
    assert child.wait(timeout=15) == 0
    assert not endpoint.exists() and not (endpoint.parent/'lock').exists()
    if isinstance(socket_path, str): assert not os.path.exists(socket_path)
    # Explicit startup and automatic connection use the same endpoint and log.
    started, rows = cli('check', '--serve', '--json', 'serve_fixture')
    assert started.returncode == 0 and 'starting the check server' in started.stderr, started
    c = Client(); c.call('shutdown'); c.close()
    deadline = time.monotonic()+15
    while endpoint.exists() and time.monotonic()<deadline: time.sleep(.02)
    assert not endpoint.exists()
    # `serve stop` stops the workspace's server the same way.
    child = subprocess.Popen([str(relax),'serve','--workspace',str(fixture)],env=env,stdout=log,stderr=log)
    endpoint = await_endpoint()
    stopped, _ = cli('serve', 'stop')
    assert stopped.returncode == 0 and 'stopped the check server' in stopped.stderr, stopped
    assert child.wait(timeout=15) == 0 and not endpoint.exists()
    # A server of another compiler is stopped by the pid it recorded, and a plain check starts this
    # compiler's (RELAX_CACHE=off checks in-process: the plain check here runs with the store, and
    # verbose to say each step): one on a loopback port (a build before the Unix sockets: its
    # endpoint is `port token pid`), and on a Unix host one on a Unix socket.
    auto_env = {k: v for k, v in env.items() if k != 'RELAX_CACHE'}
    auto_env['RELAX_VERBOSE'] = '1'
    for kind in ['tcp'] + (['unix'] if os.name != 'nt' else []):
        # (a short folder: macOS limits a socket path to 104 bytes)
        stale_args = [str(pathlib.Path(tempfile.mkdtemp(prefix='relax-stale-', dir='/tmp')) / 's.sock')] if kind == 'unix' else []
        stale = subprocess.Popen([sys.executable, '-c', STALE_SERVER, *stale_args], stdout=subprocess.PIPE, text=True)
        where = stale.stdout.readline().strip()
        fd = os.open(endpoint, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        line = f'unix {where} {"0"*64} {stale.pid}\n' if kind == 'unix' else f'{where} {"0"*64} {stale.pid}\n'
        os.write(fd, line.encode()); os.close(fd)
        p = subprocess.run([str(relax), 'check', '--json', 'serve_fixture'], cwd=fixture, env=auto_env, text=True, capture_output=True, timeout=180)
        upgraded, upgraded_rows = p, [json.loads(s) for s in p.stdout.splitlines()]
        # it answers the ask to stop without stopping: SIGTERM ends it, a few seconds later, never minutes
        assert 'runs another compiler (stale build): stopped it' in upgraded.stderr and 'starting the check server' in upgraded.stderr, (kind, upgraded.stderr)
        assert 'sending SIGTERM' in upgraded.stderr and 'SIGKILL' not in upgraded.stderr, (kind, upgraded.stderr)
        assert upgraded.returncode == one.returncode and stable(upgraded_rows) == stable(rows), (kind, upgraded, upgraded_rows)
        assert stale.wait(timeout=15) == (-signal.SIGTERM if os.name != 'nt' else 1)
        stale.stdout.close()
        c = Client(); c.call('shutdown'); c.close()
        deadline = time.monotonic()+15
        while endpoint.exists() and time.monotonic()<deadline: time.sleep(.02)
        assert not endpoint.exists()
        if kind == 'unix': os.unlink(stale_args[0]); os.rmdir(os.path.dirname(stale_args[0]))
        stale = None
    # SIGTERM cleanup and idle cleanup exercise the exact same lease guard.
    for args, terminate in [([],True),(['--idle-min','0.002'],False)]:
        child = subprocess.Popen([str(relax),'serve','--workspace',str(fixture),*args],env=env,stdout=log,stderr=log)
        endpoint = await_endpoint()
        socket_path = published(endpoint)[0]
        if terminate: child.send_signal(signal.SIGTERM)
        assert child.wait(timeout=15) == 0
        assert not endpoint.exists() and not (endpoint.parent/'lock').exists()
        if isinstance(socket_path, str): assert not os.path.exists(socket_path)
    print('serve: PASS; artifacts', work)
finally:
    if endpoint is not None and endpoint.exists():
        try:
            cleanup = Client(); cleanup.call('shutdown'); cleanup.close()
        except (OSError, ValueError, AssertionError): pass
    if stale is not None and stale.poll() is None: stale.kill(); stale.wait()
    if child.poll() is None:
        child.terminate()
        try: child.wait(timeout=15)
        except subprocess.TimeoutExpired: child.kill(); child.wait()
    log.close()
