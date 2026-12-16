"""Native console-detachment lab for disposable Windows CI only.
No production credentials, fleet actions or release publication.
"""
import ctypes
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import threading
import time
import uuid

DETACHED = 0x00000008
NO_WINDOW = 0x08000000
BASE_BLOB = '90b9b4b22ccfb5f25067c2546c835a9bf8d94ad8'
ANCHOR = '            .stderr(Stdio::piped());\n\n        let mut child = command'
PATCH = '''            .stderr(Stdio::piped());

        // Keep the piped Windows child detached from the caller's console.
        // This does not prevent an application from creating its own UI/console.
        #[cfg(windows)]
        command.creation_flags(0x0000_0008); // DETACHED_PROCESS

        let mut child = command'''


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def save(path, value):
    with path.open('x', encoding='utf-8') as f:
        json.dump(value, f, indent=2)
        f.write('\n')
        f.flush()
        os.fsync(f.fileno())


def load(path):
    return json.loads(path.read_text(encoding='utf-8'))


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def console():
    from ctypes import wintypes as w
    k = ctypes.WinDLL('kernel32', use_last_error=True)
    k.GetConsoleWindow.restype = w.HWND
    k.GetConsoleCP.restype = w.UINT
    k.GetConsoleProcessList.argtypes = [ctypes.POINTER(w.DWORD), w.DWORD]
    k.GetConsoleProcessList.restype = w.DWORD
    buf = (w.DWORD * 32)()
    ctypes.set_last_error(0)
    count = k.GetConsoleProcessList(buf, len(buf))
    return dict(count=count, error=ctypes.get_last_error(), hwnd=int(k.GetConsoleWindow() or 0), cp=k.GetConsoleCP())


def classify(sample):
    if not isinstance(sample, dict) or not all(type(sample.get(k)) is int for k in ('count','error','hwnd','cp')):
        return 'INCONCLUSIVE'
    if sample['count'] > 0 or sample['hwnd'] != 0 or sample['cp'] != 0:
        return 'ATTACHED'
    if sample['count'] == 0 and sample['error'] in (0, 6):
        return 'DETACHED'
    return 'INCONCLUSIVE'


def response(stdout, nonce):
    matches = []
    for line in stdout.decode('utf-8').splitlines():
        if not line.strip():
            continue
        obj = json.loads(line)
        try:
            match = uuid.UUID(obj.get('request_id', '')) == uuid.UUID(nonce)
        except (ValueError, AttributeError, TypeError):
            match = False
        if match:
            matches.append(obj)
    require(len(matches) == 1, 'expected exactly one matching RPC response')
    return matches[0]


def patch_source(source):
    require(source.count(ANCHOR) == 1, 'unexpected source anchor count')
    encoded = source.encode('utf-8')
    require(hashlib.sha1(b'blob ' + str(len(encoded)).encode() + b'\0' + encoded).hexdigest() == BASE_BLOB, 'unexpected baseline source blob')
    return source.replace(ANCHOR, PATCH, 1)


def child(path, nonce, nested_flag=None):
    before = console()
    nested = None
    if nested_flag is not None:
        nested_path = path.with_name('nested.json')
        cui = Path(sys.executable).with_name('python.exe').resolve(strict=True)
        result = subprocess.run(
            [str(cui), '-I', '-B', str(Path(__file__).resolve()), 'child', str(nested_path), nonce],
            stdin=subprocess.DEVNULL, capture_output=True, creationflags=int(nested_flag), timeout=12)
        require(result.returncode == 0, 'nested process failed')
        require(b'PIPE_STDOUT_OK' in result.stdout and b'PIPE_STDERR_OK' in result.stderr, 'nested piped I/O failed')
        nested = load(nested_path)
        require(nested['nonce'] == nonce and nested['image'] == sha(cui) and nested['pid'] != os.getpid(), 'nested identity mismatch')
    time.sleep(0.35)
    save(path, dict(nonce=nonce, pid=os.getpid(), image=sha(Path(sys.executable)), console=before, end_console=console(), nested=nested))
    if sys.stdout is not None:
        print('PIPE_STDOUT_OK', flush=True)
    if sys.stderr is not None:
        print('PIPE_STDERR_OK', file=sys.stderr, flush=True)


def run_case(root, name, program, flag, agent=None, nested_flag=None):
    d = root / name
    d.mkdir()
    nonce = str(uuid.uuid4())
    receipt = d / 'child.json'
    args = [str(program), '-I', '-B', str(Path(__file__).resolve()), 'child', str(receipt), nonce]
    if nested_flag is not None:
        args.append(str(nested_flag))
    if agent is None:
        p = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, creationflags=flag, cwd=d)
        with p:
            try:
                out, err = p.communicate(timeout=15)
            except subprocess.TimeoutExpired:
                p.kill(); p.communicate(); raise
        require(p.returncode == 0, name + ' child failed')
        pid = p.pid
    else:
        request = dict(protocol_version='1.0', request_id=nonce, device_id='isolated-fixture', capability='process.run', arguments=dict(program=args[0],args=args[1:],wait_ms=8000,pty=False), actor=dict(id='windows-ci-fixture',kind='ai_client'), session_id=None,response_mode='normal',idempotency_key=None,preconditions=[],expectations=[])
        system = os.environ['SystemRoot']
        env = dict(SystemRoot=system,WINDIR=system,PATH=str(Path(system)/'System32'),TEMP=str(d),TMP=str(d),HOME=str(d),USERPROFILE=str(d),APPDATA=str(d),LOCALAPPDATA=str(d))
        q = subprocess.run([str(agent),'--stdio-rpc','--allow',str(d)], input=(json.dumps(request)+'\n').encode(), capture_output=True, cwd=d, env=env, timeout=25, creationflags=NO_WINDOW)
        (d/'agent-stdout.log').write_bytes(q.stdout[:32768]); (d/'agent-stderr.log').write_bytes(q.stderr[:32768])
        require(q.returncode == 0, 'agent transport failed')
        reply = response(q.stdout, nonce)
        require(reply.get('status') == 'success', 'agent RPC failed: ' + str(reply.get('error',{})))
        data = reply['data']
        require(data.get('running') is False and data.get('exit_code') == 0, 'child not successfully terminal')
        require(data.get('pty') is False, 'unexpected PTY')
        pid = data['pid']
        out = data['stdout'].encode(); err = data['stderr'].encode()
    r = load(receipt)
    require(r['nonce'] == nonce and r['pid'] == pid and r['image'] == sha(program), 'receipt identity mismatch')
    require(b'PIPE_STDOUT_OK' in out and b'PIPE_STDERR_OK' in err, name + ' piped I/O failed')
    r['classification'] = classify(r['console'])
    r['end_classification'] = classify(r['end_console'])
    if nested_flag is not None:
        require(isinstance(r['nested'], dict), 'nested receipt missing')
        r['nested_classification'] = classify(r['nested']['console'])
        r['nested_end_classification'] = classify(r['nested']['end_console'])
    save(d/'result.json', r)
    return r


def parent(phase, root, cui, agent):
    report = dict(phase=phase, parent=console(), qualification_granted=False)
    try:
        require(classify(report['parent']) == 'DETACHED', 'GUI parent not console-free')
        if phase == 'baseline':
            report['default'] = run_case(root,'default',cui,0)
            report['no_window'] = run_case(root,'no-window',cui,NO_WINDOW)
            report['detached'] = run_case(root,'detached',cui,DETACHED)
            require(report['default']['classification'] == 'ATTACHED', 'default CUI baseline did not reproduce attachment')
            require(report['detached']['classification'] == 'DETACHED', 'detached flag did not pass')
        report['agent_sha256'] = sha(agent)
        report['agent'] = run_case(root,'agent',cui,0,agent)
        expected = 'ATTACHED' if phase == 'baseline' else 'DETACHED'
        require(report['agent']['classification'] == expected, 'exact agent expected '+expected)
        if phase == 'candidate':
            require(report['agent']['end_classification'] == 'DETACHED', 'direct end gate failed')
            gui = cui.with_name('pythonw.exe').resolve(strict=True)
            # Explicit detached descendants only. Arbitrary descendants are not qualified.
            report['nested_cui'] = run_case(root, 'agent-nested-cui', cui, 0, agent, DETACHED)
            report['nested_gui'] = run_case(root, 'agent-nested-gui', gui, 0, agent, DETACHED)
            for case in (report['nested_cui'], report['nested_gui']):
                for key in ('classification', 'end_classification', 'nested_classification', 'nested_end_classification'):
                    require(case[key] == 'DETACHED', 'nested gate failed: ' + key)
        report['status'] = 'EXPECTED_BASELINE_FAILURE' if phase == 'baseline' else 'SCOPED_DIRECT_AND_NESTED_DETACHMENT_PASS'
    except BaseException as exc:
        report['status'] = 'INCONCLUSIVE'; report['error'] = repr(exc)
    save(root/'report.json',report)
    return 0 if report['status'] != 'INCONCLUSIVE' else 1


def drive(phase, root, agent):
    root.mkdir(exist_ok=False)
    cui = Path(sys.executable).resolve(strict=True)
    gui = cui.with_name('pythonw.exe').resolve(strict=True)
    p = subprocess.run([str(gui),'-I','-B',str(Path(__file__).resolve()),'parent',phase,str(root),str(cui),str(agent)], creationflags=NO_WINDOW, timeout=120, capture_output=True)
    report=load(root/'report.json')
    print(json.dumps(report,indent=2),flush=True)
    require(p.returncode==0 and report['status'] != 'INCONCLUSIVE', 'native phase did not pass its gate')


def self_test():
    clean=dict(count=0,error=6,hwnd=0,cp=0)
    require(classify(clean)=='DETACHED','clean')
    for key in ('count','hwnd','cp'):
        require(classify(dict(clean,**{key:1}))=='ATTACHED',key)
        require(classify({k:v for k,v in clean.items() if k!=key})=='INCONCLUSIVE','missing '+key)
    require(classify(dict(clean,error=5))=='INCONCLUSIVE','bad error')
    nonce='a132e393-c698-4375-a925-0d0cc5759db4'
    row={'request_id':nonce.replace('-',''),'status':'success'}
    raw=(json.dumps(row)+'\n').encode()
    require(response(raw,nonce)==row,'canonical UUID mismatch')
    for data in (b'',raw+raw):
        try: response(data,nonce)
        except RuntimeError: pass
        else: raise RuntimeError('invalid response accepted')
    print('11 portable gate assertions passed')


if __name__ == '__main__':
    mode,*args=sys.argv[1:]
    if mode == 'self-test': self_test()
    elif mode == 'patch':
        proof=load(Path(args[0])); source=Path('agent/providers/process/src/session.rs')
        require(proof.get('phase')=='baseline' and proof.get('status')=='EXPECTED_BASELINE_FAILURE' and proof['agent']['classification']=='ATTACHED' and proof['detached']['classification']=='DETACHED','native baseline proof missing')
        source.write_text(patch_source(source.read_text(encoding='utf-8')),encoding='utf-8',newline='\n')
    else:
        require(os.name=='nt' and os.environ.get('GITHUB_ACTIONS')=='true' if mode=='drive' else os.name=='nt','Windows CI only')
        if mode=='child': child(Path(args[0]), args[1], args[2] if len(args) == 3 else None)
        elif mode=='parent': raise SystemExit(parent(args[0],Path(args[1]),Path(args[2]),Path(args[3])))
        elif mode=='drive': drive(args[0],Path(args[1]).resolve(),Path(args[2]).resolve(strict=True))
        else: raise RuntimeError('unknown mode')
