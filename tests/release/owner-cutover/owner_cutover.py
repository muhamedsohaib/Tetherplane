"""Owner-local, two-phase binary-only Windows agent cutover.

No shell, external network, credential export, task creation or permission expansion.
Only authenticated, read-only probes of the original configured loopback browser bridge.
Only the exact pre-existing task may be stopped/restarted, after separately
verified preflight and a nonce-bound apply marker. No marker = no cutover.
"""
import base64
import hashlib
import io
import json
import os
import re
import socket
import ipaddress
import shutil
import struct
import sys
import time
import threading
import uuid
import zipfile
from pathlib import Path


class GateError(RuntimeError):
    pass


def require(ok, msg):
    if not ok:
        raise GateError(msg)


def digest_bytes(data):
    return hashlib.sha256(data).hexdigest()


def digest(path):
    h = hashlib.sha256()
    with Path(path).open('rb') as f:
        for block in iter(lambda: f.read(1024 * 1024), b''):
            h.update(block)
    return h.hexdigest()


def same_path(a, b):
    return os.path.normcase(os.path.abspath(a)) == os.path.normcase(os.path.abspath(b))


def save_new(path, value):
    path = Path(path)
    require(not path.exists(), 'receipt already exists: ' + path.name)
    temp = path.with_name(path.name + '.' + uuid.uuid4().hex + '.part')
    with temp.open('x', encoding='utf-8', newline='\n') as f:
        json.dump(value, f, indent=2, ensure_ascii=True)
        f.write('\n'); f.flush(); os.fsync(f.fileno())
    # On Windows rename does not replace an existing destination.
    require(not path.exists(), 'concurrent receipt')
    temp.rename(path)


def load(path):
    return json.loads(Path(path).read_text(encoding='utf-8-sig'))


def pe_gui(data):
    require(data[:2] == b'MZ' and len(data) >= 64, 'invalid executable')
    off = struct.unpack_from('<I', data, 60)[0]
    require(off + 94 <= len(data) and data[off:off+4] == b'PE\0\0', 'invalid PE')
    require(struct.unpack_from('<H', data, off+4)[0] == 0x8664, 'not x64')
    require(struct.unpack_from('<H', data, off+24)[0] == 0x20b, 'not PE32+')
    require(struct.unpack_from('<H', data, off+92)[0] == 2, 'not GUI subsystem')


def read_archive(raw, plan):
    require(digest_bytes(raw) == plan['archive_sha256'], 'archive digest mismatch')
    with zipfile.ZipFile(io.BytesIO(raw)) as z:
        require(sorted(z.namelist()) == ['manifest.json','native-report.json','tetherd-agentw.exe'], 'archive members differ')
        require(z.testzip() is None, 'archive CRC failure')
        m = json.loads(z.read('manifest.json').decode('utf-8-sig'))
        r = json.loads(z.read('native-report.json').decode('utf-8-sig'))
        exe = z.read('tetherd-agentw.exe')
    require(m['source_commit'] == plan['source_commit'] and str(m['workflow_run']) == plan['workflow_run'], 'source/run mismatch')
    require(digest_bytes(exe) == m['agent_sha256'] == plan['candidate_sha256'] and len(exe) == m['bytes'], 'binary digest/size mismatch')
    require(r['agent_sha256'] == m['agent_sha256'] and r['status'] == 'SCOPED_DIRECT_AND_NESTED_DETACHMENT_PASS', 'native receipt mismatch')
    pe_gui(exe)
    return exe


def config_values(args):
    require(isinstance(args, list) and len(args) % 2 == 0 and all(isinstance(x,str) for x in args), 'configuration is not a pair array')
    values = {}
    for key,val in zip(args[::2],args[1::2]):
        require(key.startswith('--') and val and not val.startswith('--'), 'unexpected configuration shape')
        require(key not in values or key == '--allow', 'duplicate configuration option')
        values.setdefault(key,[]).append(val)
    return values


PROBE_SOURCE = r'''"""One nonce-bound GUI probe; no subprocess, network or desktop control."""
import ctypes as c
from ctypes import wintypes as w
import hashlib,json,os,sys,time
from pathlib import Path
k=c.WinDLL('kernel32',use_last_error=True)
k.GetConsoleWindow.restype=w.HWND
k.GetConsoleCP.restype=w.UINT
k.GetConsoleProcessList.argtypes=[c.POINTER(w.DWORD),w.DWORD]
k.GetConsoleProcessList.restype=w.DWORD
def sample():
    b=(w.DWORD*32)();c.set_last_error(0);n=k.GetConsoleProcessList(b,len(b))
    return dict(count=int(n),error=c.get_last_error(),hwnd=int(k.GetConsoleWindow() or 0),cp=int(k.GetConsoleCP()))
def clean(v): return v['count']==v['hwnd']==v['cp']==0 and v['error'] in (0,6)
nonce=sys.argv[1]
start=sample();time.sleep(.35);end=sample()
result=dict(nonce=nonce,pid=os.getpid(),parent_pid=os.getppid(),interpreter_sha256=hashlib.sha256(Path(sys.executable).read_bytes()).hexdigest(),start=start,end=end)
with Path(__file__).with_name('live-probe.json').open('x',encoding='utf-8') as f:
    json.dump(result,f,indent=2);f.flush();os.fsync(f.fileno())
raise SystemExit(0 if clean(start) and clean(end) else 3)
'''


class WindowObserver:
    """Observe only top-level show/foreground event attribution; never input or titles."""
    def __init__(self):
        self.events=[];self.errors=[];self.samples=0
        self.ready=threading.Event();self.stop=threading.Event();self.thread=None

    def start(self):
        import ctypes as c
        from ctypes import wintypes as w
        def worker():
            hooks=[];u=None
            try:
                u=c.WinDLL('user32',use_last_error=True);k=c.WinDLL('kernel32',use_last_error=True)
                u.GetAncestor.argtypes=[w.HWND,w.UINT];u.GetAncestor.restype=w.HWND
                u.GetWindowThreadProcessId.argtypes=[w.HWND,c.POINTER(w.DWORD)];u.GetWindowThreadProcessId.restype=w.DWORD
                u.GetForegroundWindow.restype=w.HWND
                k.OpenProcess.argtypes=[w.DWORD,w.BOOL,w.DWORD];k.OpenProcess.restype=w.HANDLE
                k.QueryFullProcessImageNameW.argtypes=[w.HANDLE,w.DWORD,w.LPWSTR,c.POINTER(w.DWORD)];k.QueryFullProcessImageNameW.restype=w.BOOL
                k.CloseHandle.argtypes=[w.HANDLE];k.CloseHandle.restype=w.BOOL
                kind=c.WINFUNCTYPE(None,w.HANDLE,w.DWORD,w.HWND,w.LONG,w.LONG,w.DWORD,w.DWORD)
                u.SetWinEventHook.argtypes=[w.DWORD,w.DWORD,w.HMODULE,kind,w.DWORD,w.DWORD,w.DWORD];u.SetWinEventHook.restype=w.HANDLE
                u.UnhookWinEvent.argtypes=[w.HANDLE];u.UnhookWinEvent.restype=w.BOOL
                u.PeekMessageW.argtypes=[c.POINTER(w.MSG),w.HWND,w.UINT,w.UINT,w.UINT];u.PeekMessageW.restype=w.BOOL
                u.TranslateMessage.argtypes=[c.POINTER(w.MSG)];u.DispatchMessageW.argtypes=[c.POINTER(w.MSG)];u.DispatchMessageW.restype=c.c_ssize_t
                def category(pid):
                    h=k.OpenProcess(0x1000,False,pid)
                    if not h:return 'unknown'
                    try:
                        b=c.create_unicode_buffer(32768);n=w.DWORD(len(b))
                        if not k.QueryFullProcessImageNameW(h,0,b,c.byref(n)):return 'unknown'
                        # Retain only a category, never the user's application name or path.
                        name=os.path.basename(b.value).lower()
                        return 'console' if name in ('conhost.exe','openconsole.exe','windowsterminal.exe','cmd.exe','powershell.exe','pwsh.exe','python.exe','py.exe') else 'other'
                    finally:k.CloseHandle(h)
                @kind
                def event(hook,e,hwnd,obj,child,thread,tick):
                    try:
                        if not hwnd or (e==0x8002 and (obj!=0 or child!=0 or u.GetAncestor(hwnd,2)!=hwnd)):return
                        pid=w.DWORD();u.GetWindowThreadProcessId(hwnd,c.byref(pid))
                        if len(self.events)>=4096:raise GateError('observer event limit exceeded')
                        self.events.append((int(e),int(pid.value),category(pid.value)))
                    except BaseException as exc:self.errors.append(type(exc).__name__)
                for e in (0x8002,3):
                    h=u.SetWinEventHook(e,e,None,event,0,0,0)
                    if not h:raise c.WinError(c.get_last_error())
                    hooks.append(h)
                self.ready.set();msg=w.MSG()
                while True:
                    while u.PeekMessageW(c.byref(msg),None,0,0,1):u.TranslateMessage(c.byref(msg));u.DispatchMessageW(c.byref(msg))
                    self.samples+=1
                    if self.stop.wait(.02):break
            except BaseException as exc:self.errors.append(type(exc).__name__);self.ready.set()
            finally:
                for h in hooks:
                    if not u.UnhookWinEvent(h):self.errors.append('unhook_failed')
        self.thread=threading.Thread(target=worker,daemon=True);self.thread.start()
        require(self.ready.wait(3) and not self.errors,'local window observer unavailable')

    def finish(self,pids):
        time.sleep(.35);self.stop.set()
        if self.thread:self.thread.join(3)
        suspect=[(event,pid,kind) for event,pid,kind in self.events if pid in pids or kind in ('console','unknown')]
        complete=self.thread is not None and not self.thread.is_alive() and not self.errors and self.samples>0
        return dict(complete=complete,clean=complete and not suspect,samples=self.samples,event_count=len(self.events),suspect_count=len(suspect),candidate_event_count=sum(pid in pids for _,pid,_ in self.events),console_or_unknown_event_count=sum(kind in ('console','unknown') for _,_,kind in self.events),errors=self.errors[:],scope='top-level show and foreground attribution, no user window titles')


class Windows:
    def __init__(self):
        require(os.name == 'nt', 'Windows required')
        import ctypes as c
        from ctypes import wintypes as w
        import pythoncom
        import win32com.client
        import win32security as sec
        self.c,self.w,self.sec = c,w,sec
        self.pythoncom = pythoncom
        pythoncom.CoInitialize()
        self.k = c.WinDLL('kernel32',use_last_error=True)
        self.k.GetConsoleWindow.restype = w.HWND
        self.k.GetConsoleCP.restype = w.UINT
        self.k.GetConsoleProcessList.argtypes = [c.POINTER(w.DWORD),w.DWORD]
        self.k.GetConsoleProcessList.restype = w.DWORD
        self.shell = c.WinDLL('shell32',use_last_error=True)
        self.shell.CommandLineToArgvW.argtypes = [w.LPCWSTR,c.POINTER(c.c_int)]
        self.shell.CommandLineToArgvW.restype = c.POINTER(w.LPWSTR)
        self.k.LocalFree.argtypes=[c.c_void_p];self.k.LocalFree.restype=c.c_void_p
        self.scheduler=win32com.client.Dispatch('Schedule.Service')
        self.scheduler.Connect()
        self.folder=self.scheduler.GetFolder('\\')
        self.wmi=win32com.client.GetObject('winmgmts:\\\\.\\root\\cimv2')
        self.security_flags=1|2|4

    def console(self):
        buf=(self.w.DWORD*32)();self.c.set_last_error(0)
        n=int(self.k.GetConsoleProcessList(buf,len(buf)))
        return dict(count=n,error=self.c.get_last_error(),hwnd=int(self.k.GetConsoleWindow() or 0),cp=int(self.k.GetConsoleCP()))

    def argv(self, args):
        n=self.c.c_int();p=self.shell.CommandLineToArgvW('fixture.exe '+args,self.c.byref(n))
        require(bool(p),'cannot parse task arguments')
        try: return [p[i] for i in range(1,n.value)]
        finally: self.k.LocalFree(self.c.cast(p,self.c.c_void_p))

    def task(self,name): return self.folder.GetTask(name)

    def task_hash(self,name): return digest_bytes(str(self.task(name).Xml).encode('utf-8'))

    def acl(self,path):
        sd=self.sec.GetFileSecurity(str(path),self.security_flags)
        return self.sec.ConvertSecurityDescriptorToStringSecurityDescriptor(sd,1,self.security_flags)

    def clone_acl(self,src,dst):
        # Only fresh transaction-owned stages/fixtures reach this method.
        # Never modify source security, enable privileges or accept an approximation.
        require(not same_path(src,dst),'source and destination coincide')
        sd=self.sec.GetFileSecurity(str(src),self.security_flags)
        source=self.acl(src)
        if source==self.acl(dst):
            return
        def component(descriptor,flag):
            return self.sec.ConvertSecurityDescriptorToStringSecurityDescriptor(descriptor,1,flag)
        def differs():
            actual=self.sec.GetFileSecurity(str(dst),self.security_flags)
            return [flag for flag in (1,2,4) if component(sd,flag)!=component(actual,flag)]
        # A newly created same-parent file may already have the exact inherited
        # DACL. Changing it unnecessarily can recalculate inheritance.
        diff=differs()
        identity=sum(flag for flag in (1,2) if flag in diff)
        if identity:
            self.sec.SetFileSecurity(str(dst),identity,sd)
        if source==self.acl(dst):
            return
        # Use the file-system security API and the original inheritance mode.
        if 4 in differs():
            control=sd.GetSecurityDescriptorControl()[0]
            flags=4|(0x80000000 if control&0x1000 else 0x20000000)
            # pywin32's SECURITY_INFORMATION argument is parsed as signed C long.
            signed_flags=flags if flags<0x80000000 else flags-0x100000000
            self.sec.SetNamedSecurityInfo(str(dst),1,signed_flags,None,None,sd.GetSecurityDescriptorDacl(),None)
        if source==self.acl(dst):
            return
        # SetFileSecurity without inheritance-transition flags is a second
        # bounded copy attempt on the same empty fixture, not on a live file.
        # Keep the original descriptor, including ACE order and control bits.
        diff=differs()
        if 4 in diff:
            self.sec.SetFileSecurity(str(dst),4,sd)
        actual=self.sec.GetFileSecurity(str(dst),self.security_flags)
        diff=[label for flag,label in ((1,'owner'),(2,'group'),(4,'dacl')) if component(sd,flag)!=component(actual,flag)]
        require(not diff and source==self.acl(dst),'exact staged security mismatch: '+','.join(diff or ['descriptor'])+'; source control='+hex(sd.GetSecurityDescriptorControl()[0])+'; stage control='+hex(actual.GetSecurityDescriptorControl()[0]))

    def processes(self,live):
        live=Path(live)
        q="SELECT ProcessId,ExecutablePath,Name FROM Win32_Process WHERE Name='"+live.name.replace("'","''")+"'"
        return sorted(int(p.ProcessId) for p in self.wmi.ExecQuery(q) if p.ExecutablePath and same_path(p.ExecutablePath,live))

    def children(self,pid):
        q='SELECT ProcessId FROM Win32_Process WHERE ParentProcessId='+str(int(pid))
        return sorted(int(p.ProcessId) for p in self.wmi.ExecQuery(q))

    def stop(self,name): self.task(name).Stop(0)
    def start(self,name): self.task(name).Run('')

    def observer(self): return WindowObserver()

    def stopped(self,name,live):
        task=self.task(name)
        return task.State==3 and task.GetInstances(0).Count==0 and not self.processes(live)


def console_clean(c):
    return c.get('count')==0 and c.get('hwnd')==0 and c.get('cp')==0 and c.get('error') in (0,6)


def file_pin(api,path):
    path=Path(path)
    require(path.is_file() and not path.is_symlink(),'protected file missing or symbolic link')
    return (digest(path),api.acl(path))


def copy_bytes_pinned(api,data,dst,acl_source,expected):
    # Qualify the empty destination before writing binary/profile bytes.
    with Path(dst).open('xb') as f:
        f.flush();os.fsync(f.fileno())
    api.clone_acl(acl_source,dst)
    require(api.acl(dst)==api.acl(acl_source),'empty stage security mismatch')
    with Path(dst).open('r+b') as f:
        require(os.fstat(f.fileno()).st_size==0,'nonempty concurrent stage')
        f.write(data);f.flush();os.fsync(f.fileno())
    require(file_pin(api,dst)==(expected,api.acl(acl_source)),'stage digest/ACL mismatch')


def switch(api,live,stage,backup,old_pin,new_pin,fault=None):
    require(file_pin(api,live)==old_pin and file_pin(api,stage)==new_pin,'pre-swap pins changed')
    require(not backup.exists(),'backup already exists')
    live.rename(backup)
    if fault=='after-backup': raise GateError('injected after-backup')
    stage.rename(live)
    if fault=='after-install': raise GateError('injected after-install')
    require(file_pin(api,backup)==old_pin and file_pin(api,live)==new_pin,'post-swap pins changed')


def restore(api,live,backup,quarantine,old_pin,new_pin):
    if backup.exists():
        require(file_pin(api,backup)==old_pin,'rollback backup mismatch')
        if live.exists():
            if file_pin(api,live)==old_pin: return
            require(digest(live)==new_pin[0],'concurrent unknown binary at target')
            require(not quarantine.exists(),'quarantine exists')
            live.rename(quarantine)
        backup.rename(live)
    require(file_pin(api,live)==old_pin,'original rollback integrity failure')


def rollback_fixtures(api,live,nonce):
    old=b'TP-ROLLBACK-OLD'; new=b'TP-ROLLBACK-NEW'
    report=[]
    for fault in ('after-backup','after-install',None):
        stem=live.parent/('tp-fixture-'+nonce+'-'+str(fault))
        a,b,c,d=[stem.with_name(stem.name+s) for s in ('.live','.stage','.backup','.failed')]
        copy_bytes_pinned(api,old,a,live,digest_bytes(old));copy_bytes_pinned(api,new,b,live,digest_bytes(new))
        op,np=file_pin(api,a),file_pin(api,b)
        try: switch(api,a,b,c,op,np,fault)
        except GateError as e:
            require(fault is not None and str(e)=='injected '+fault,'unexpected fixture failure')
        else: require(fault is None,'fault was not exercised')
        restore(api,a,c,d,op,np)
        require(file_pin(api,a)==op,'rollback fixture did not restore exact bytes/ACL')
        report.append(str(fault))
    return report


def wait_until(check,seconds,description):
    end=time.monotonic()+seconds
    while time.monotonic()<end:
        value=check()
        if value: return value
        time.sleep(.25)
    raise GateError(description)


def running_one(api,name,live,old_pid=None):
    task=api.task(name); p=api.processes(live)
    if task.State==4 and task.GetInstances(0).Count==1 and len(p)==1 and p[0]!=old_pid:
        return p[0]
    return None


def marker(path,expected,timeout):
    end=time.monotonic()+timeout
    while time.monotonic()<end:
        if path.exists():
            try: got=load(path)
            except (OSError,ValueError): time.sleep(.25);continue
            require(isinstance(got,dict) and all(got.get(k)==v for k,v in expected.items()),'marker invalid: '+path.name)
            return got
        time.sleep(.25)
    raise GateError('deadline expired: '+path.name)


def profile_rebind(raw, plan):
    """Preserve every byte except the unique top-level principal value."""
    old=plan['old_principal']; new=plan['principal']
    require(old!=new and isinstance(old,str) and isinstance(new,str),'invalid binding plan')
    before=json.loads(raw.decode('utf-8-sig'))
    require(before==plan['expected_profile'],'profile semantics changed since read-only preflight')
    require(before.get('principal_id')==old and before.get('authentication')=='local_process_binding' and before.get('allowed_devices')==[plan['device']], 'unexpected local binding')
    require(len(before['allowed_capabilities'])==plan['expected_capability_count'] and len(before['allowed_directories'])==plan['expected_root_count'],'unexpected ceiling')
    old_token=json.dumps(old,ensure_ascii=True).encode('ascii'); new_token=json.dumps(new,ensure_ascii=True).encode('ascii')
    pattern=rb'("principal_id"\s*:\s*)'+re.escape(old_token)
    candidate,n=re.subn(pattern,lambda m:m.group(1)+new_token,raw)
    require(n==1,'expected exactly one principal value replacement')
    expected=dict(before,principal_id=new)
    require(json.loads(candidate.decode('utf-8-sig'))==expected,'non-principal profile change')
    return candidate


def policy_pin(path,plan):
    p=load(path)
    require(p.get('device_id')==plan['device'] and p.get('owner_principal_id')==plan['principal'] and p.get('revision')==plan['policy_revision'] and p.get('emergency_lockdown') is False,'synchronized owner policy changed')
    owner=p.get('owner_policy') or {}
    require(owner.get('principal_id')==plan['principal'] and owner.get('role')=='owner','owner policy binding differs')


def original_browser_dependency(values, plan):
    """Bind rollback to the original protected browser config, never a substitute."""
    address=values.get('--browser-bridge')
    tokens=values.get('--browser-bridge-token-file')
    require(bool(address)==bool(tokens),'incomplete browser dependency configuration')
    if not address:
        require(plan['device']!='Leno','Leno original browser dependency missing')
        return None
    require(len(address)==len(tokens)==1,'ambiguous browser dependency')
    host,separator,port=address[0].rpartition(':')
    try:
        ip=ipaddress.ip_address(host)
        port=int(port)
    except ValueError:raise GateError('invalid original browser dependency endpoint')
    require(separator and ip.is_loopback and 0<port<65536,'browser dependency must be loopback')
    if plan['device']=='Leno':
        require(address==['127.0.0.1:17660'],'unexpected Leno browser dependency')
    return (str(ip),port,Path(tokens[0]))


def browser_dependency_ready(dependency):
    """Exact token-authenticated handshake/status; no tabs, writes, or token receipts."""
    if dependency is None:return True
    host,port,token_path=dependency
    token=token_path.read_text(encoding='utf-8').strip()
    require(bool(token) and len(token)<=4096,'original browser token invalid')
    def rpc(operation):
        request_id=uuid.uuid4().hex
        request=dict(type='handshake' if operation=='handshake' else 'invoke',request_id=request_id,token=token)
        if operation!='handshake':request.update(capability='browser.status',arguments={})
        try:
            with socket.create_connection((host,port),timeout=1.5) as s:
                s.settimeout(1.5)
                s.sendall((json.dumps(request)+'\n').encode('utf-8'))
                with s.makefile('rb') as f:line=f.readline(65537)
        except OSError:return None
        require(len(line)<=65536,'browser dependency response too large')
        if not line:return None
        try:response=json.loads(line)
        except (ValueError,UnicodeError):raise GateError('browser dependency protocol error')
        require(isinstance(response,dict) and response.get('request_id')==request_id,'browser dependency response mismatch')
        if response.get('status')=='success':
            require(isinstance(response.get('data'),dict),'browser dependency success missing data')
            return response['data']
        error=response.get('error') or {}
        if isinstance(error,dict) and error.get('code') in ('capability_unavailable','disconnected','timeout'):return None
        raise GateError('browser dependency authorization or protocol failure')
    hello=rpc('handshake')
    if hello is None:return False
    operations=hello.get('operations')
    require(isinstance(operations,list) and 'status' in operations,'browser dependency handshake incomplete')
    status=rpc('status')
    return status is not None and status.get('available') is True


def restore_pair(api, targets):
    # Try both restorations independently; never gate restoration on candidate validity.
    errors=[]
    for live,backup,quarantine,old_pin,new_pin in targets:
        try: restore(api,live,backup,quarantine,old_pin,new_pin)
        except BaseException as e: errors.append(str(e) if isinstance(e,GateError) else type(e).__name__)
    require(not errors,'one or more original pins could not be restored: '+ '; '.join(errors))


def cutover(plan,raw,api=None):
    """Requires owner-local GUI launch; no apply until independent marker."""
    root=Path(plan['receipt_root']);root.mkdir(parents=True,exist_ok=True)
    nonce=uuid.uuid4().hex;run=root/('run-'+nonce);run.mkdir(exist_ok=False)
    status=dict(nonce=nonce,stage='STARTED',qualification_granted=False)
    save_new(run/'started.json',status)
    stop_attempted=False; old_pin=None; protected={}; task_hash=None; old_pid=None; observer=None; observation=None
    live=Path(plan['live']);name=plan['task'];backup=live.with_name(live.name+'.before-'+nonce)
    stage=live.with_name(live.name+'.stage-'+nonce);quarantine=live.with_name(live.name+'.failed-'+nonce)
    candidate=plan['candidate_sha256']
    profile_path=profile_old_pin=profile_new_pin=profile_backup=profile_stage=profile_quarantine=policy_path=None
    original_dependency=None
    def assert_protected(profile_pin=None):
        require(api.task_hash(name)==task_hash,'task XML changed')
        require(all(file_pin(api,p)==pin for p,pin in protected.items()),'protected file changed')
        policy_pin(policy_path,plan)
        require(file_pin(api,profile_path)==(profile_old_pin if profile_pin is None else profile_pin),'profile pin changed')
    try:
        api=api or Windows()
        require(same_path(Path.home(),plan['home']),'wrong owner-local home')
        require(same_path(sys.executable,plan['pythonw']),'wrong GUI interpreter')
        require(console_clean(api.console()),'owner-local GUI parent attached to console')
        exe=read_archive(raw,plan)
        old_pin=file_pin(api,live);require(old_pin[0]==plan['old_sha256'],'live baseline changed')
        task=api.task(name);definition=task.Definition
        require(task.State==4 and task.GetInstances(0).Count==1,'existing task not singly running')
        require(definition.Principal.LogonType==3,'unexpected task logon mode')
        require(definition.Actions.Count==1,'existing task has multiple actions')
        action=definition.Actions.Item(1)
        require(action.Type==0 and same_path(action.Path,live),'unexpected task action')
        args=api.argv(action.Arguments)
        require(len(args)==2 and args[0]=='--arguments-file','unexpected task arguments')
        config=Path(args[1]);require(any(same_path(config,x) for x in plan['allowed_config_paths']),'unknown task argument file')
        values=config_values(load(config))
        require(values.get('--device-id')==[plan['device']] and len(values.get('--relay-url',[]))==1 and values['--relay-url'][0].startswith('wss://'),'device/relay configuration mismatch')
        require(len(values.get('--state-dir',[]))==1 and Path(values['--state-dir'][0]).is_dir(),'state path missing')
        protected[str(config)]=file_pin(api,config)
        for key in ('--device-credential-file','--principal-profile','--browser-bridge-token-file','--relay-ca-cert'):
            if key not in values:
                require(key not in ('--device-credential-file','--principal-profile'),'required protected file absent')
                continue
            p=Path(values[key][0])
            if key=='--principal-profile':
                profile_path=p
                require(same_path(p,plan['expected_profile_path']),'unexpected local profile path')
                profile_old_pin=file_pin(api,p)
            else: protected[str(p)]=file_pin(api,p)
        original_dependency=original_browser_dependency(values,plan)
        require(browser_dependency_ready(original_dependency),'original browser dependency not ready before staging')
        policy_path=Path(values['--state-dir'][0])/'policy'/'synchronized-policy.json'
        policy_pin(policy_path,plan)
        profile_raw=profile_path.read_bytes()
        require(digest_bytes(profile_raw)==profile_old_pin[0],'profile changed during read')
        profile_new=profile_rebind(profile_raw,plan)
        profile_backup=profile_path.with_name(profile_path.name+'.before-'+nonce)
        profile_stage=profile_path.with_name(profile_path.name+'.stage-'+nonce)
        profile_quarantine=profile_path.with_name(profile_path.name+'.failed-'+nonce)
        task_hash=api.task_hash(name)
        old_pid=running_one(api,name,live)
        # Persist the actual failed boundary; identity and child checks are
        # separate, with the same fail-closed behavior as before.
        if old_pid is None:
            save_new(run/'process-guard.json',dict(stage='initial',state=int(api.task(name).State),instances=int(api.task(name).GetInstances(0).Count),matching_pids=api.processes(live),expected_pid=None))
            raise GateError('agent running identity unresolved')
        children=api.children(old_pid)
        if children:
            save_new(run/'process-guard.json',dict(stage='initial',expected_pid=old_pid,children=children))
            raise GateError('agent has active children')
        fixture_results=rollback_fixtures(api,live,nonce)
        profile_fixture_results=rollback_fixtures(api,profile_path,nonce+'-profile')
        copy_bytes_pinned(api,profile_new,profile_stage,profile_path,digest_bytes(profile_new))
        profile_new_pin=file_pin(api,profile_stage)
        require(profile_new_pin[1]==profile_old_pin[1],'staged profile ACL differs')
        copy_bytes_pinned(api,exe,stage,live,candidate);new_pin=file_pin(api,stage)
        require(new_pin[1]==old_pin[1],'staged ACL differs')
        assert_protected();require(file_pin(api,live)==old_pin,'baseline changed during preflight')
        require(running_one(api,name,live)==old_pid and not api.children(old_pid),'agent changed during preflight')
        probe_path=run/'live-probe.pyw'
        with probe_path.open('x',encoding='utf-8',newline='\n') as f: f.write(PROBE_SOURCE)
        require(browser_dependency_ready(original_dependency),'original browser dependency not ready at preflight')
        preflight=dict(original_browser_required=original_dependency is not None,original_browser_ready=True,probe_sha256=digest(probe_path),status='READY_FOR_INDEPENDENT_APPLY',nonce=nonce,device=plan['device'],old_pid=old_pid,old_sha256=old_pin[0],candidate_sha256=candidate,task_hash=task_hash,protected_count=len(protected),protected_unchanged=True,rollback_fixtures=fixture_results,profile_rollback_fixtures=profile_fixture_results,old_principal=plan['old_principal'],new_principal=plan['principal'],profile_old_sha256=profile_old_pin[0],profile_new_sha256=profile_new_pin[0],profile_acl_matches=True,profile_only_principal_changed=True,staged_acl_matches=True,console=api.console(),qualification_granted=False)
        save_new(run/'preflight.json',preflight)
        marker(run/'apply.json',dict(nonce=nonce,preflight_sha256=digest(run/'preflight.json'),candidate_sha256=candidate,profile_new_sha256=profile_new_pin[0],authorized=True),plan.get('apply_timeout',600))
        assert_protected();require(file_pin(api,live)==old_pin and file_pin(api,stage)==new_pin and file_pin(api,profile_stage)==profile_new_pin,'binary/profile pins changed')
        require(running_one(api,name,live)==old_pid and not api.children(old_pid),'active agent children or changed PID')
        require(browser_dependency_ready(original_dependency),'original browser dependency lost before stop')
        observer=api.observer()
        observer.start()
        assert_protected()
        require(running_one(api,name,live)==old_pid and not api.children(old_pid),'agent changed during dependency gate')
        stop_attempted=True
        api.stop(name)
        wait_until(lambda:api.stopped(name,live),20,'original did not exit')
        time.sleep(.5)
        require(api.stopped(name,live),'unexpected restart during stopped interval')
        assert_protected();switch(api,live,stage,backup,old_pin,new_pin)
        switch(api,profile_path,profile_stage,profile_backup,profile_old_pin,profile_new_pin)
        assert_protected(profile_new_pin)
        api.start(name)
        pid=wait_until(lambda:running_one(api,name,live,old_pid),25,'candidate did not start')
        assert_protected(profile_new_pin);require(file_pin(api,live)==new_pin and file_pin(api,backup)==old_pin and file_pin(api,profile_backup)==profile_old_pin,'candidate/rollback pins differ')
        save_new(run/'candidate-running.json',dict(nonce=nonce,candidate_pid=pid,candidate_sha256=candidate,task_hash=task_hash,protected_unchanged=True,profile_new_sha256=profile_new_pin[0],profile_backup_verified=True,backup_verified=True,observer_ready=True,acceptance_pending=True))
        accepted=marker(run/'acceptance.json',dict(nonce=nonce,candidate_pid=pid,candidate_sha256=candidate,principal=plan['principal'],policy_revision=plan['policy_revision'],profile_new_sha256=profile_new_pin[0],authenticated_calls_passed=True,capability_ceiling_verified=True,denial_verified=True,scoped_windowless_passed=True),plan.get('accept_timeout',180))
        probe=load(run/'live-probe.json')
        require(digest(probe_path)==preflight['probe_sha256'] and probe.get('nonce')==nonce and probe.get('parent_pid')==pid and probe.get('pid')==accepted.get('probe_pid') and probe.get('interpreter_sha256')==digest(plan['pythonw']) and console_clean(probe.get('start',{})) and console_clean(probe.get('end',{})),'live probe receipt invalid')
        observation=observer.finish({os.getpid(),pid,probe['pid']}); observer=None
        save_new(run/'observer-report.json',observation)
        require(observation['clean'],'window/focus observation failed')
        assert_protected(profile_new_pin);require(running_one(api,name,live)==pid and file_pin(api,live)==new_pin and file_pin(api,backup)==old_pin and file_pin(api,profile_backup)==profile_old_pin,'final pins changed')
        status.update(status='ACCEPTED_LENO_SCOPED_PILOT',candidate_pid=pid,backup=str(backup),profile_backup=str(profile_backup),profile_new_sha256=profile_new_pin[0],profile_acl_preserved=True,protected_unchanged=True,qualification_granted=True)
    except BaseException as e:
        if observer is not None:
            try:
                observation=observer.finish({os.getpid()})
                if not (run/'observer-report.json').exists(): save_new(run/'observer-report.json',observation)
            except BaseException: pass
        status.update(status='ABORTED_BEFORE_STOP',error_type=type(e).__name__,error=str(e) if isinstance(e,GateError) else 'local operation failed; inspect local exception if needed')
        if stop_attempted:
            try:
                require(api.task_hash(name)==task_hash,'task changed concurrently; no unrelated stop/start')
                if api.processes(live):
                    api.stop(name);wait_until(lambda:api.stopped(name,live),20,'candidate did not exit')
                restore_pair(api,[(profile_path,profile_backup,profile_quarantine,profile_old_pin,profile_new_pin),(live,backup,quarantine,old_pin,new_pin)])
                require(file_pin(api,profile_path)==profile_old_pin and file_pin(api,live)==old_pin,'dual original restoration incomplete')
                status.update(original_hash_verified=True,original_profile_verified=True,original_files_restored=True)
                assert_protected()
                if not api.processes(live):
                    wait_until(lambda:browser_dependency_ready(original_dependency),plan.get('rollback_dependency_timeout',60),'original files restored; browser dependency still unavailable')
                    status['original_browser_ready_for_rollback']=True
                    assert_protected()
                    api.start(name)
                pid=wait_until(lambda:running_one(api,name,live),25,'original restart failed')
                status.update(status='ROLLED_BACK',original_pid=pid,original_hash_verified=file_pin(api,live)==old_pin,original_profile_verified=file_pin(api,profile_path)==profile_old_pin)
            except BaseException as rollback_error:
                status.update(status='RECOVERY_REQUIRED',rollback_error=str(rollback_error) if isinstance(rollback_error,GateError) else 'local rollback operation failed')
    save_new(run/'result.json',status)
    return status
