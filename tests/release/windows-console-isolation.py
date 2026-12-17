"""Test-only successor to 89f9798. Never run on a live owner desktop.
Uses the exact original agent artifact and four independently observed cases.
"""
import ctypes as c
from ctypes import wintypes as w
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import threading
import time
import uuid
from console_causality import assess, correlate, FILETIME_EPOCH, lifecycle_verified

EXPECTED = '05739caf42fbe201cca39bcb79983d45adeb1a1ce86c4dfbfb6300d39cb226dc'
DETACHED = 8
NEW_CONSOLE = 16
NO_WINDOW = 0x08000000
SHOW, FOREGROUND = 0x8002, 3
SCRIPT = Path(__file__).resolve()


def require(value, message):
    if not value: raise RuntimeError(message)


def hosted_only():
    require(os.name == 'nt' and os.environ.get('GITHUB_ACTIONS') == 'true' and
            os.environ.get('RUNNER_ENVIRONMENT') == 'github-hosted', 'disposable GitHub-hosted Windows only')


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name,path)
    module = importlib.util.module_from_spec(spec);spec.loader.exec_module(module);return module


def win():
    k=c.WinDLL('kernel32',use_last_error=True)
    k.GetConsoleWindow.restype=w.HWND;k.GetConsoleCP.restype=w.UINT
    k.GetConsoleProcessList.argtypes=[c.POINTER(w.DWORD),w.DWORD];k.GetConsoleProcessList.restype=w.DWORD
    return k


def own_console():
    k=win();a=(w.DWORD*32)();c.set_last_error(0)
    n=k.GetConsoleProcessList(a,len(a));err=c.get_last_error()
    return {'count':int(n),'error':err,'hwnd':int(k.GetConsoleWindow() or 0),'cp':int(k.GetConsoleCP())}


def clean(v): return v.get('count')==v.get('hwnd')==v.get('cp')==0 and v.get('error') in (0,6)


def external_console(pid):
    # Exact live inspection logic from GUI-25; only called on held, owned lab children.
    k=win();require(clean(own_console()),'observer has console')
    k.AttachConsole.argtypes=[w.DWORD];k.AttachConsole.restype=w.BOOL
    k.FreeConsole.restype=w.BOOL
    c.set_last_error(0)
    if not k.AttachConsole(pid): return {'attached':False,'error':c.get_last_error()}
    try: return {'attached':True,'state':own_console()}
    finally: require(k.FreeConsole(),'observer FreeConsole failed')


def now_ft(): return FILETIME_EPOCH + time.time_ns()//100


def save(path,obj):
    with path.open('x',encoding='utf-8') as f: json.dump(obj,f,indent=2);f.flush();os.fsync(f.fileno())


def wait_json(path, seconds=12):
    deadline=time.monotonic()+seconds
    while time.monotonic()<deadline:
        if path.is_file():
            try: return json.loads(path.read_text(encoding='utf-8'))
            except (OSError,ValueError): pass
        time.sleep(.02)
    raise RuntimeError('receipt timeout: '+path.name)


def foreground():
    u=c.WinDLL('user32',use_last_error=True);u.GetForegroundWindow.restype=w.HWND
    return int(u.GetForegroundWindow() or 0)


def session_id(pid):
    k=win();k.ProcessIdToSessionId.argtypes=[w.DWORD,c.POINTER(w.DWORD)];k.ProcessIdToSessionId.restype=w.BOOL
    out=w.DWORD();return int(out.value) if k.ProcessIdToSessionId(pid,c.byref(out)) else None


class Observer:
    def __init__(self, prior):
        self.prior=prior;self.events=[];self.errors=[];self.focus=set();self.ready=threading.Event();self.stop=threading.Event()
    def start(self):
        def loop():
            hooks=[]
            try:
                u=self.prior.user32();k=win();k.GetTickCount64.restype=c.c_ulonglong
                u.GetClassNameW.argtypes=[w.HWND,w.LPWSTR,c.c_int];u.GetClassNameW.restype=c.c_int
                cb_type=c.WINFUNCTYPE(None,w.HANDLE,w.DWORD,w.HWND,w.LONG,w.LONG,w.DWORD,w.DWORD)
                u.SetWinEventHook.argtypes=[w.DWORD,w.DWORD,w.HMODULE,cb_type,w.DWORD,w.DWORD,w.DWORD];u.SetWinEventHook.restype=w.HANDLE
                u.UnhookWinEvent.argtypes=[w.HANDLE];u.UnhookWinEvent.restype=w.BOOL
                u.PeekMessageW.argtypes=[c.POINTER(w.MSG),w.HWND,w.UINT,w.UINT,w.UINT];u.PeekMessageW.restype=w.BOOL
                u.TranslateMessage.argtypes=[c.POINTER(w.MSG)];u.DispatchMessageW.argtypes=[c.POINTER(w.MSG)];u.DispatchMessageW.restype=c.c_ssize_t
                @cb_type
                def event(hook,e,hwnd,obj,child,thread,tick):
                    try:
                        if not hwnd or (e==SHOW and (obj!=0 or child!=0 or u.GetAncestor(hwnd,2)!=hwnd)): return
                        if len(self.events)>=4096: raise RuntimeError('window event overflow')
                        ft=now_ft();current=int(k.GetTickCount64());lag=((current & 0xffffffff)-int(tick)) & 0xffffffff
                        pid=w.DWORD();u.GetWindowThreadProcessId(hwnd,c.byref(pid));p=int(pid.value)
                        cls=c.create_unicode_buffer(256);n=u.GetClassNameW(hwnd,cls,len(cls))
                        class_name=cls.value if n else None
                        ident=self.prior.process_metadata(p) if p else {'status':'unresolved'}
                        # Recheck the owner after native queries; no false attribution after reuse.
                        pid2=w.DWORD();u.GetWindowThreadProcessId(hwnd,c.byref(pid2))
                        if pid2.value!=p: ident={'status':'unresolved','reason':'hwnd_owner_changed'}
                        if ident.get('status')=='identified': ident['creation_ft']=ident.get('creation_filetime')
                        self.events.append({'event':int(e),'pid':p,'session':session_id(p) if p else None,
                            'event_tick_ms':int(tick),'callback_tick_ms':current,'callback_ft':ft,
                            'event_ft':ft-lag*10000,'uncertainty_ft':200000,
                            'class':class_name,'category':ident.get('category','unknown'),'identity':ident})
                    except BaseException as exc:self.errors.append(type(exc).__name__)
                for e in (SHOW,FOREGROUND):
                    h=u.SetWinEventHook(e,e,None,event,0,0,0);require(h,'hook failed');hooks.append(h)
                self.focus.add(int(u.GetForegroundWindow() or 0));self.ready.set();msg=w.MSG()
                while True:
                    while u.PeekMessageW(c.byref(msg),None,0,0,1):u.TranslateMessage(c.byref(msg));u.DispatchMessageW(c.byref(msg))
                    self.focus.add(int(u.GetForegroundWindow() or 0))
                    if self.stop.wait(.005):break
            except BaseException as exc:self.errors.append(type(exc).__name__);self.ready.set()
            finally:
                for h in hooks:
                    if not u.UnhookWinEvent(h):self.errors.append('unhook_failed')
        self.thread=threading.Thread(target=loop,daemon=True);self.thread.start()
        require(self.ready.wait(3) and not self.errors,'observer not ready')
    def finish(self,anchor):
        time.sleep(.35);self.stop.set();self.thread.join(3)
        return {'valid':not self.thread.is_alive() and not self.errors,'events':self.events,
                'focus_changed':self.focus!={anchor},'errors':self.errors,'focus_samples':len(self.focus)}


def stop_owned(proc):
    if proc.poll() is None:proc.kill();proc.wait(timeout=5)


def runner(role, directory, parent):
    require(os.getppid()==parent and clean(own_console()),'owned detached child required')
    prior=load_module('prior',SCRIPT.with_name('windows-launcher-observer.py'))
    ident=prior.process_metadata(os.getpid());require(ident.get('status')=='identified','self identity unavailable')
    save(directory/(role+'.json'),{'pid':os.getpid(),'ppid':parent,'creation_ft':ident['creation_filetime'],'console':own_console()})
    ack=wait_json(directory/(role+'-ack.json'));require(ack['pid']==os.getpid() and ack['creation_ft']==ident['creation_filetime'],'ack identity mismatch')
    if role in ('root','child'):
        child='child' if role=='root' else 'grandchild';exe=Path(sys.executable).with_name('python.exe')
        with (directory/(child+'.out')).open('xb') as out,(directory/(child+'.err')).open('xb') as err:
            p=subprocess.Popen([str(exe),'-B',str(SCRIPT),'runner',child,str(directory),str(os.getpid())],stdin=subprocess.DEVNULL,stdout=out,stderr=err,creationflags=DETACHED)
            try: require(p.wait(timeout=20)==0,'nested child exit')
            finally:stop_owned(p)
    require(clean(own_console()),'end console attachment');save(directory/(role+'-done.json'),{'pid':os.getpid(),'console':own_console()})
    return 0


def inspect_receipt(prior,directory,role,parent,attach):
    r=wait_json(directory/(role+'.json'));require(r['ppid']==parent and clean(r['console']),'receipt mismatch')
    pid=r['pid'];k=win();k.OpenProcess.argtypes=[w.DWORD,w.BOOL,w.DWORD];k.OpenProcess.restype=w.HANDLE
    k.CloseHandle.argtypes=[w.HANDLE];k.CloseHandle.restype=w.BOOL
    k.WaitForSingleObject.argtypes=[w.HANDLE,w.DWORD];k.WaitForSingleObject.restype=w.DWORD
    hold=k.OpenProcess(0x101000,False,pid);require(hold,'owned identity handle unavailable')
    try:
        ident=prior.process_metadata(pid)
        require(ident.get('status')=='identified' and ident.get('creation_filetime')==r['creation_ft'] and ident.get('parent_pid')==parent and k.WaitForSingleObject(hold,0)==258,'independent identity mismatch')
        timing={'role':role,'pid':pid,'ppid':parent,'creation_ft':r['creation_ft'],'before_ft':now_ft(),'attach_called':attach}
        timing['external']=external_console(pid) if attach else None;timing['after_ft']=now_ft()
        require(k.WaitForSingleObject(hold,0)==258 and clean(own_console()),'observer or target changed')
        if attach:require(timing['external']=={'attached':False,'error':6},'external console gate failed')
        save(directory/(role+'-inspection.json'),timing)
        save(directory/(role+'-ack.json'),{'pid':pid,'creation_ft':r['creation_ft']})
        return pid
    finally:k.CloseHandle(hold)


def nested(prior,agent,cui,directory,attach):
    # Mirrors the existing exact-artifact stdio fixture. Synthetic account, temporary root, no relay.
    nonce=str(uuid.uuid4());system=os.environ['SystemRoot']
    env=dict(os.environ)
    # Use only inherited CI marker plus the minimal existing fixture environment, not credentials.
    env={k:env[k] for k in ('GITHUB_ACTIONS','RUNNER_ENVIRONMENT') if k in env}
    env.update(SystemRoot=system,WINDIR=system,PATH=str(Path(system)/'System32'),TEMP=str(directory),TMP=str(directory),HOME=str(directory),USERPROFILE=str(directory),APPDATA=str(directory),LOCALAPPDATA=str(directory))
    with (directory/'agent.out').open('xb') as out,(directory/'agent.err').open('xb') as err:
        p=subprocess.Popen([str(agent),'--stdio-rpc','--allow',str(directory)],stdin=subprocess.PIPE,stdout=out,stderr=err,creationflags=NO_WINDOW,cwd=directory,env=env)
        try:
            req=dict(protocol_version='1.0',request_id=nonce,device_id='isolated-fixture',capability='process.run',arguments=dict(program=str(cui.with_name('pythonw.exe')),args=['-B',str(SCRIPT),'runner','root',str(directory),str(p.pid)],wait_ms=15000,pty=False),actor=dict(id='windows-ci-fixture',kind='ai_client'),session_id=None,response_mode='normal',idempotency_key=None,preconditions=[],expectations=[])
            p.stdin.write((json.dumps(req)+'\n').encode());p.stdin.close()
            parent=p.pid
            for role in ('root','child','grandchild'):parent=inspect_receipt(prior,directory,role,parent,attach)
            require(p.wait(timeout=25)==0,'agent exit')
            for role in ('root','child','grandchild'):require(clean(wait_json(directory/(role+'-done.json'))['console']),'end receipt not detached')
        finally:stop_owned(p)
    reply=prior.lab.response((directory/'agent.out').read_bytes(),nonce)
    require(reply.get('status')=='success' and reply['data'].get('exit_code')==0 and reply['data'].get('running') is False and reply['data'].get('pty') is False,'RPC not successful')


def run(root,agent,cui):
    hosted_only();require(clean(own_console()),'GUI driver not detached')
    prior=load_module('prior',SCRIPT.with_name('windows-launcher-observer.py'))
    require(prior.lab.sha(agent)==EXPECTED,'agent hash mismatch');root.mkdir(exist_ok=False)
    session=session_id(os.getpid());require(session is not None and session>0,'interactive lab session unavailable')
    ps=Path(os.environ['SystemRoot'])/'System32'/'WindowsPowerShell'/'v1.0'/'powershell.exe'
    report={'qualification_granted':False,'scope':'isolated hosted Windows only','cases':{}}
    trace=None
    with (root/'trace.out').open('xb') as out,(root/'trace.err').open('xb') as err:
        try:
            trace=subprocess.Popen([str(ps),'-NoProfile','-NonInteractive','-File',str(SCRIPT.with_name('windows-console-trace.ps1')),'-Directory',str(root),'-SessionId',str(session)],stdin=subprocess.DEVNULL,stdout=out,stderr=err,creationflags=DETACHED)
            deadline=time.monotonic()+25
            while not (root/'trace-ready').is_file():
                require(trace.poll() is None and time.monotonic()<deadline,'WMI trace not ready');time.sleep(.05)
            require(foreground(),'lab foreground missing')
            for name in ('baseline','inspector_only','workload_only','combined'):
                d=root/name;d.mkdir();p=None
                try:
                    if name=='inspector_only':
                        p=subprocess.Popen([str(cui.with_name('pythonw.exe')),'-B',str(SCRIPT),'runner','idle',str(d),str(os.getpid())],stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,creationflags=DETACHED)
                        wait_json(d/'idle.json') # pre-existing detached target; start outside observation interval
                    anchor=foreground();require(anchor,'lab foreground missing');obs=Observer(prior);obs.start();failure=None;phase_start=now_ft()
                    try:
                        if name=='baseline':time.sleep(6)
                        elif name=='inspector_only':
                            inspect_receipt(prior,d,'idle',os.getpid(),True);require(p.wait(timeout=10)==0,'inspector target failed')
                        else:nested(prior,agent,cui,d,name=='combined')
                    except BaseException as e:failure=repr(e)
                    finally:
                        item=obs.finish(anchor);item['valid']=item['valid'] and failure is None;item['failure']=failure;item['phase_start_ft']=phase_start;item['phase_end_ft']=now_ft();item['inspections']=[json.loads(q.read_text(encoding='utf-8')) for q in sorted(d.glob('*-inspection.json'))];report['cases'][name]=item
                finally:
                    if p:stop_owned(p)
            # External short-lived visible console positive control, strictly isolated hosted CI.
            anchor=foreground();obs=Observer(prior);obs.start();p=None
            try:
                p=subprocess.Popen([str(cui),'-I','-B','-c','import time; time.sleep(0.35)'],creationflags=NEW_CONSOLE)
                control_pid=p.pid;require(p.wait(timeout=8)==0,'positive console child failed')
            finally:
                if p:stop_owned(p)
                control=obs.finish(anchor)
            control['client_pid']=control_pid;report['control']=control
            (root/'trace-stop').touch(exist_ok=False);require(trace.wait(timeout=15)==0 and (root/'trace-complete').is_file(),'WMI trace incomplete')
            rows=[json.loads(line) for line in (root/'process-events.ndjson').read_text(encoding='utf-8-sig').splitlines()]
            # Both process-start and process-stop must have been recorded for the external control client.
            client_trace=lifecycle_verified(rows,control_pid,os.getpid(),session)
            for item in [*report['cases'].values(),control]:
                for e in item['events']:e['correlation']=correlate(e,rows)
            for name,item in report['cases'].items():
                expected=0 if name=='baseline' else 1 if name=='inspector_only' else 3
                lifecycle=(len(item['inspections'])==expected and all(lifecycle_verified(rows,x['pid'],x['ppid'],session) for x in item['inspections']))
                item['owned_lifecycle_verified']=lifecycle
                item['valid']=item['valid'] and lifecycle
            console_events=[e for e in control['events'] if e['event']==SHOW and (e['category']=='console' or e['class'] in ('ConsoleWindowClass','CASCADIA_HOSTING_WINDOW_CLASS'))]
            visible_console=bool(console_events)
            # The actual window owner must have trace-supported lineage, not merely the client that launched it.
            owner_trace=any(e['correlation']['status']=='trace_correlated' for e in console_events)
            control_pass=control['valid'] and client_trace and visible_console and owner_trace
            relevant={control_pid}
            for item in [*report['cases'].values(),control]:
                relevant.update(e['pid'] for e in item['events']);relevant.update(x['pid'] for x in item.get('inspections',[]))
            report['relevant_process_events']=[r for r in rows if r['pid'] in relevant]
            report.update(assess(report['cases'],control_pass,True),control_pass=control_pass,trace_rows=len(rows),positive_control_client_trace=client_trace,positive_control_console_show=visible_console,positive_control_window_owner_trace=owner_trace)
        except BaseException as exc:report.update(status='INCONCLUSIVE',error=repr(exc),qualification_granted=False)
        finally:
            if trace:stop_owned(trace)
            save(root/'isolation-report.json',report)
    return 0 if report.get('status') in ('LAB_NO_REPRODUCTION','LAB_INTERFERENCE_OBSERVED') else 1


if __name__=='__main__':
    hosted_only()
    mode,*args=sys.argv[1:]
    if mode=='runner':raise SystemExit(runner(args[0],Path(args[1]),int(args[2])))
    if mode=='parent':raise SystemExit(run(Path(args[0]),Path(args[1]),Path(args[2])))
    if mode=='drive':
        root=Path(args[0]).resolve();agent=Path(args[1]).resolve(strict=True);cui=Path(sys.executable).resolve(strict=True)
        p=subprocess.run([str(cui.with_name('pythonw.exe')),'-B',str(SCRIPT),'parent',str(root),str(agent),str(cui)],creationflags=DETACHED,timeout=300)
        print((root/'isolation-report.json').read_text(encoding='utf-8'));raise SystemExit(p.returncode)
    raise SystemExit('unknown mode')
