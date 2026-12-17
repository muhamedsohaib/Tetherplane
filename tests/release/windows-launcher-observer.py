"""Disposable Windows CI only; exercise exact engineering artifact, never live fleet."""
import ctypes as C
from ctypes import wintypes as W
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import threading
import time

SPEC=importlib.util.spec_from_file_location('launcher_lab',Path(__file__).with_name('windows-launcher-lab.py'))
lab=importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(lab)
EXPECTED='05739caf42fbe201cca39bcb79983d45adeb1a1ce86c4dfbfb6300d39cb226dc'
SHOW=0x8002
FOREGROUND=3


def user32():
    u=C.WinDLL('user32',use_last_error=True)
    u.GetForegroundWindow.restype=W.HWND
    u.GetAncestor.argtypes=[W.HWND,W.UINT]
    u.GetAncestor.restype=W.HWND
    u.GetWindowThreadProcessId.argtypes=[W.HWND,C.POINTER(W.DWORD)]
    u.GetWindowThreadProcessId.restype=W.DWORD
    return u


# Record process identity at delivery of a window event, not just the PID.
# Snapshot/handle disagreements or inaccessible/exited processes are explicit
# evidence gaps. They must never be relabelled as unrelated or harmless.
class PROCESSENTRY32W(C.Structure):
    _fields_=[('dwSize',W.DWORD),('cntUsage',W.DWORD),('th32ProcessID',W.DWORD),
              ('th32DefaultHeapID',C.c_size_t),('th32ModuleID',W.DWORD),
              ('cntThreads',W.DWORD),('th32ParentProcessID',W.DWORD),
              ('pcPriClassBase',W.LONG),('dwFlags',W.DWORD),
              ('szExeFile',W.WCHAR*260)]


def process_metadata(pid):
    k=C.WinDLL('kernel32',use_last_error=True)
    k.OpenProcess.argtypes=[W.DWORD,W.BOOL,W.DWORD];k.OpenProcess.restype=W.HANDLE
    k.CloseHandle.argtypes=[W.HANDLE];k.CloseHandle.restype=W.BOOL
    k.GetProcessTimes.argtypes=[W.HANDLE]+[C.POINTER(W.FILETIME)]*4;k.GetProcessTimes.restype=W.BOOL
    k.QueryFullProcessImageNameW.argtypes=[W.HANDLE,W.DWORD,W.LPWSTR,C.POINTER(W.DWORD)]
    k.QueryFullProcessImageNameW.restype=W.BOOL
    k.ProcessIdToSessionId.argtypes=[W.DWORD,C.POINTER(W.DWORD)];k.ProcessIdToSessionId.restype=W.BOOL
    k.WaitForSingleObject.argtypes=[W.HANDLE,W.DWORD];k.WaitForSingleObject.restype=W.DWORD
    k.CreateToolhelp32Snapshot.argtypes=[W.DWORD,W.DWORD];k.CreateToolhelp32Snapshot.restype=W.HANDLE
    k.Process32FirstW.argtypes=[W.HANDLE,C.POINTER(PROCESSENTRY32W)];k.Process32FirstW.restype=W.BOOL
    k.Process32NextW.argtypes=[W.HANDLE,C.POINTER(PROCESSENTRY32W)];k.Process32NextW.restype=W.BOOL
    def identify(handle):
        times=[W.FILETIME() for _ in range(4)]
        if not k.GetProcessTimes(handle,*[C.byref(t) for t in times]): raise C.WinError(C.get_last_error())
        return (int(times[0].dwHighDateTime)<<32)|int(times[0].dwLowDateTime)
    def snapshot():
        snap=k.CreateToolhelp32Snapshot(2,0)
        if snap==C.c_void_p(-1).value or not snap: raise C.WinError(C.get_last_error())
        try:
            entry=PROCESSENTRY32W();entry.dwSize=C.sizeof(entry)
            if not k.Process32FirstW(snap,C.byref(entry)):raise C.WinError(C.get_last_error())
            table={}
            while True:
                table[int(entry.th32ProcessID)]=int(entry.th32ParentProcessID)
                if not k.Process32NextW(snap,C.byref(entry)):
                    if C.get_last_error()!=18:raise C.WinError(C.get_last_error())
                    break
            return table
        finally:k.CloseHandle(snap)
    row={'pid':int(pid),'status':'unresolved'}
    handle=k.OpenProcess(0x101000,False,pid)
    if not handle:
        row['error']='event_process_open_failed';row['win32_error']=C.get_last_error();return row
    try:
        row['creation_filetime']=identify(handle)
        if k.WaitForSingleObject(handle,0)!=258:raise RuntimeError('event_process_not_live')
        b=C.create_unicode_buffer(32768);n=W.DWORD(len(b))
        if not k.QueryFullProcessImageNameW(handle,0,b,C.byref(n)):raise C.WinError(C.get_last_error())
        # Classify the image without retaining user paths or unrelated application names.
        name=Path(b.value).name.lower()
        row['category']='console' if name in ('conhost.exe','openconsole.exe','windowsterminal.exe','cmd.exe','powershell.exe','pwsh.exe','python.exe','py.exe') else 'other'
        row['image']=name if row['category']=='console' else None
        session=W.DWORD()
        if not k.ProcessIdToSessionId(pid,C.byref(session)):raise C.WinError(C.get_last_error())
        row['session_id']=int(session.value)
        table=snapshot()
        if pid not in table:raise RuntimeError('event_process_not_in_snapshot')
        parent=table[pid];row['parent_pid']=parent
        ph=k.OpenProcess(0x101000,False,parent) if parent else None
        if ph:
            try:
                row['parent_creation_filetime']=identify(ph)
                if row['parent_creation_filetime']>row['creation_filetime']:raise RuntimeError('parent_pid_reused')
            finally:k.CloseHandle(ph)
        else:row['parent_identity_gap']='parent_unavailable'
        if k.WaitForSingleObject(handle,0)!=258:raise RuntimeError('event_process_exited_during_observation')
        row['status']='identified'
    except Exception as exc:
        row['error']=type(exc).__name__+': '+str(exc)
    finally:k.CloseHandle(handle)
    return row


class Observer:
    def __init__(self):
        self.events=[]; self.errors=[]; self.focus=set()
        self.ready=threading.Event(); self.stop=threading.Event(); self.thread=None

    def start(self):
        def worker():
            hooks=[]
            try:
                u=user32()
                kind=C.WINFUNCTYPE(None,W.HANDLE,W.DWORD,W.HWND,W.LONG,W.LONG,W.DWORD,W.DWORD)
                u.SetWinEventHook.argtypes=[W.DWORD,W.DWORD,W.HMODULE,kind,W.DWORD,W.DWORD,W.DWORD]
                u.SetWinEventHook.restype=W.HANDLE
                u.UnhookWinEvent.argtypes=[W.HANDLE];u.UnhookWinEvent.restype=W.BOOL
                u.PeekMessageW.argtypes=[C.POINTER(W.MSG),W.HWND,W.UINT,W.UINT,W.UINT]
                u.PeekMessageW.restype=W.BOOL
                u.TranslateMessage.argtypes=[C.POINTER(W.MSG)]
                u.DispatchMessageW.argtypes=[C.POINTER(W.MSG)]
                u.DispatchMessageW.restype=C.c_ssize_t
                @kind
                def event(hook,e,hwnd,obj,child,thread,tick):
                    try:
                        if not hwnd or (e==SHOW and (obj!=0 or child!=0)): return
                        if e==SHOW and u.GetAncestor(hwnd,2)!=hwnd: return
                        pid=W.DWORD();u.GetWindowThreadProcessId(hwnd,C.byref(pid))
                        self.events.append(dict(event=int(e),hwnd=int(hwnd),pid=int(pid.value),tick=int(tick),utc_ns=time.time_ns(),identity=process_metadata(int(pid.value))))
                    except BaseException as exc: self.errors.append(repr(exc))
                for e in (SHOW,FOREGROUND):
                    h=u.SetWinEventHook(e,e,None,event,0,0,0)
                    if not h: raise C.WinError(C.get_last_error())
                    hooks.append(h)
                self.focus.add(int(u.GetForegroundWindow() or 0));self.ready.set()
                msg=W.MSG()
                while True:
                    while u.PeekMessageW(C.byref(msg),None,0,0,1):
                        u.TranslateMessage(C.byref(msg));u.DispatchMessageW(C.byref(msg))
                    self.focus.add(int(u.GetForegroundWindow() or 0))
                    if self.stop.wait(.01): break
            except BaseException as exc:
                self.errors.append(repr(exc));self.ready.set()
            finally:
                for h in hooks:
                    if not u.UnhookWinEvent(h): self.errors.append('unhook failed')
        self.thread=threading.Thread(target=worker,daemon=True);self.thread.start()
        lab.require(self.ready.wait(3) and not self.errors,'observer setup failed')

    def finish(self):
        time.sleep(.35);self.stop.set()
        if self.thread: self.thread.join(3)
        return dict(complete=self.thread is not None and not self.thread.is_alive() and not self.errors,
                    events=self.events,focus=sorted(self.focus),errors=self.errors)


def run(root,agent,cui):
    root.mkdir(exist_ok=False)
    report=dict(status='INCONCLUSIVE',scope='isolated Windows CI only',qualification_granted=False)
    u=None;windows=[];control=None
    try:
        lab.require(lab.sha(agent)==EXPECTED,'exact candidate hash mismatch')
        lab.require(lab.classify(lab.console())=='DETACHED','GUI parent console attached')
        u=user32()
        u.CreateWindowExW.argtypes=[W.DWORD,W.LPCWSTR,W.LPCWSTR,W.DWORD,C.c_int,C.c_int,C.c_int,C.c_int,W.HWND,W.HMENU,W.HINSTANCE,W.LPVOID]
        u.CreateWindowExW.restype=W.HWND
        u.ShowWindow.argtypes=[W.HWND,C.c_int];u.ShowWindow.restype=W.BOOL
        u.SetForegroundWindow.argtypes=[W.HWND];u.SetForegroundWindow.restype=W.BOOL
        u.DestroyWindow.argtypes=[W.HWND];u.DestroyWindow.restype=W.BOOL
        control=Observer();control.start()
        try:
            for index in range(2):
                hwnd=u.CreateWindowExW(0,'STATIC','Isolated launcher observer control',0x80000000,
                                        20+index*30,20+index*30,160,80,None,None,None,None)
                lab.require(hwnd,'positive control window not created')
                windows.append(hwnd);u.ShowWindow(hwnd,5);u.SetForegroundWindow(hwnd)
                time.sleep(.4)
                lab.require(u.GetForegroundWindow()==hwnd,'foreground positive control unavailable')
        finally:
            report['control']=control.finish()
        proof=report['control']
        lab.require(proof['complete'],'positive control observer incomplete')
        for hwnd in windows:
            lab.require(any(x['event']==SHOW and x['hwnd']==int(hwnd) for x in proof['events']),'show positive control missing')
            lab.require(any(x['event']==FOREGROUND and x['hwnd']==int(hwnd) for x in proof['events']),'foreground positive control missing')
        for hwnd in windows:
            matched=[x for x in proof['events'] if x['event']==SHOW and x['hwnd']==int(hwnd)]
            lab.require(any(x['identity'].get('status')=='identified' and x['identity'].get('pid')==os.getpid() and x['identity'].get('parent_pid')==os.getppid() and x['identity'].get('creation_filetime',0)>0 and x['identity'].get('parent_creation_filetime',0)>0 for x in matched),'positive control process/parent identity missing')
        anchor=int(windows[-1]);report['positive_control_passed']=True
        report['event_identity_positive_control_passed']=True
        report['cases']=[]
        for name,program,flag in [('direct-cui',cui,None),('nested-cui',cui,lab.DETACHED),('nested-gui',cui.with_name('pythonw.exe'),lab.DETACHED)]:
            lab.require(int(u.GetForegroundWindow() or 0)==anchor,'stable fixture foreground lost')
            obs=Observer();obs.start();case=None;failure=None
            try:
                case=lab.run_case(root,name,program,0,agent,flag)
            except BaseException as exc: failure=repr(exc)
            finally:
                observation=obs.finish()
            item=dict(name=name,receipt=case,observation=observation,error=failure)
            report['cases'].append(item)
            lab.require(not failure and observation['complete'],'case or observer failed')
            lab.require(not observation['events'] and observation['focus']==[anchor],'window or foreground event observed')
            keys=['classification','end_classification']
            if flag is not None: keys.extend(['nested_classification','nested_end_classification'])
            lab.require(all(case.get(k)=='DETACHED' for k in keys),'console attachment observed')
        lab.require(lab.sha(agent)==EXPECTED,'candidate changed')
        report['status']='SCOPED_WINDOW_AND_FOCUS_PASS'
    except BaseException as exc: report['error']=repr(exc)
    finally:
        for hwnd in reversed(windows):
            u.DestroyWindow(hwnd)
        lab.save(root/'observer-report.json',report)
    return 0 if report['status']=='SCOPED_WINDOW_AND_FOCUS_PASS' else 1


if __name__=='__main__':
    lab.require(os.name=='nt' and os.environ.get('GITHUB_ACTIONS')=='true','isolated Windows CI only')
    if sys.argv[1]=='parent':
        raise SystemExit(run(Path(sys.argv[2]),Path(sys.argv[3]),Path(sys.argv[4])))
    root=Path(sys.argv[2]).resolve();agent=Path(sys.argv[3]).resolve(strict=True)
    cui=Path(sys.executable).resolve(strict=True);gui=cui.with_name('pythonw.exe')
    p=subprocess.run([str(gui),'-B',str(Path(__file__).resolve()),'parent',str(root),str(agent),str(cui)],capture_output=True,creationflags=lab.NO_WINDOW,timeout=150)
    print((root/'observer-report.json').read_text(encoding='utf-8'),flush=True)
    raise SystemExit(p.returncode)
