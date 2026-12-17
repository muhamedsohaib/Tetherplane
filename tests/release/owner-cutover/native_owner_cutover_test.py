"""Actual Task Scheduler/NTFS/GUI transaction on a disposable Windows CI runner only."""
import base64
import io
import json
import os
from pathlib import Path
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import uuid
import zipfile
import importlib.util
spec=importlib.util.spec_from_file_location("owner_cutover",Path(__file__).with_name("owner_cutover.py"))
m=importlib.util.module_from_spec(spec);spec.loader.exec_module(m)


def require(ok,msg): m.require(ok,msg)


def synthetic_archive(exe):
    digest=m.digest_bytes(exe)
    stream=io.BytesIO()
    with zipfile.ZipFile(stream,'w',zipfile.ZIP_DEFLATED) as z:
        z.writestr('tetherd-agentw.exe',exe)
        z.writestr('manifest.json',json.dumps(dict(source_commit='synthetic',workflow_run='synthetic',agent_sha256=digest,bytes=len(exe))))
        z.writestr('native-report.json',json.dumps(dict(agent_sha256=digest,status='SCOPED_DIRECT_AND_NESTED_DETACHMENT_PASS')))
    return stream.getvalue()


def dacl_fixture_matrix(api, root):
    # Exercise real same-parent ACL inheritance and an explicitly protected
    # file. Never require an artificial inheritance mismatch to be accepted.
    import win32security as sec
    fixture=root/'dacl-matrix';fixture.mkdir()
    rows=[]
    for mode in ('inherited','protected'):
        src=fixture/(mode+'.original');dst=fixture/(mode+'.stage')
        src.write_bytes(b'fixture')
        if mode=='protected':
            sd=sec.GetFileSecurity(str(src),7)
            dacl=sd.GetSecurityDescriptorDacl()
            sec.SetNamedSecurityInfo(str(src),1,0x80000004-0x100000000,None,None,dacl,None)
        original=api.acl(src)
        m.copy_bytes_pinned(api,b'new-fixture',dst,src,m.digest_bytes(b'new-fixture'))
        require(api.acl(dst)==original and api.acl(src)==original,'native ACL fixture mismatch')
        rows.append(dict(mode=mode,exact=True,source_control=sec.GetFileSecurity(str(src),7).GetSecurityDescriptorControl()[0]))
    return rows


def distinct_fixture_owner(api, path, scratch):
    # Exercise the production failure: new elevated-created file vs original
    # owned by a different SID that the same authenticated token may assign.
    import win32api,win32security as sec
    scratch.write_bytes(b'disposable')
    token=sec.OpenProcessToken(win32api.GetCurrentProcess(),8)
    try:user=sec.GetTokenInformation(token,sec.TokenUser)[0]
    finally:token.Close()
    admin=sec.CreateWellKnownSid(sec.WinBuiltinAdministratorsSid,None)
    original=sec.GetFileSecurity(str(path),1)
    default=sec.GetFileSecurity(str(scratch),1).GetSecurityDescriptorOwner()
    def sid_string(s):return sec.ConvertSidToStringSid(s)
    chosen=admin if sid_string(default)==sid_string(user) else user
    require(sid_string(chosen)!=sid_string(default),'alternate owner unavailable')
    original.SetSecurityDescriptorOwner(chosen,False)
    sec.SetFileSecurity(str(path),1,original)
    require(sid_string(sec.GetFileSecurity(str(path),1).GetSecurityDescriptorOwner())==sid_string(chosen),'fixture owner not set')
    # Leave source and scratch distinct, then prove clone can reconcile.
    require(api.acl(path)!=api.acl(scratch),'fixture mismatch not reproduced')
    api.clone_acl(path,scratch)
    require(api.acl(path)==api.acl(scratch),'native exact clone failed')
    return True


def scenario(api,base,old,new,mode):
    root=base/mode;root.mkdir();(root/'DISPOSABLE_CI_FIXTURE').touch()
    # Unique basename prevents cross-scenario WMI name ambiguity.
    live=root/('tp-fixture-'+uuid.uuid4().hex+'.exe');shutil.copyfile(old,live)
    profile=root/'profile.json';original_profile=dict(principal_id='legacy-owner',authentication='local_process_binding',allowed_devices=['CI-FIXTURE'],allowed_capabilities=['device.status'],allowed_directories=[str(root)])
    profile.write_text(json.dumps(original_profile,indent=2),encoding='utf-8')
    # Both real transaction targets have a deliberately non-default owner.
    binary_owner_case=distinct_fixture_owner(api,live,root/'binary-owner-fixture')
    profile_owner_case=distinct_fixture_owner(api,profile,root/'profile-owner-fixture')
    cred=root/'dummy-credential';cred.write_text('synthetic-fixture-only',encoding='utf-8')
    state=root/'state';state.mkdir();(state/'policy').mkdir()
    (state/'policy'/'synchronized-policy.json').write_text(json.dumps(dict(device_id='CI-FIXTURE',owner_principal_id='test-owner',revision=1,emergency_lockdown=False,owner_policy=dict(principal_id='test-owner',role='owner'))),encoding='utf-8')
    browser_token=root/'browser.token';browser_token.write_text('synthetic-fixture-token',encoding='utf-8')
    dependency={'ready':True,'unavailable_probes':0}
    class BrowserFixture(socketserver.StreamRequestHandler):
        def handle(self):
            q=json.loads(self.rfile.readline(65537))
            require(q.get('token')=='synthetic-fixture-token','fixture browser authentication failed')
            if not dependency['ready']:
                dependency['unavailable_probes']+=1
                reply=dict(status='error',error=dict(code='capability_unavailable'))
            elif q['type']=='handshake':reply=dict(status='success',data=dict(operations=['status']))
            else:
                require(q.get('capability')=='browser.status','unexpected fixture browser operation')
                reply=dict(status='success',data=dict(available=True))
            self.wfile.write((json.dumps(dict(request_id=q['request_id'],**reply))+'\n').encode())
    bridge=socketserver.TCPServer(('127.0.0.1',0),BrowserFixture)
    bridge_thread=threading.Thread(target=bridge.serve_forever,daemon=True);bridge_thread.start()
    cfg=root/'args.json';cfg.write_text(json.dumps(['--device-id','CI-FIXTURE','--relay-url','wss://invalid.example/test','--principal-profile',str(profile),'--device-credential-file',str(cred),'--state-dir',str(state),'--allow',str(root),'--browser-bridge','127.0.0.1:'+str(bridge.server_address[1]),'--browser-bridge-token-file',str(browser_token)]),encoding='utf-8')
    exe=Path(new).read_bytes();raw=synthetic_archive(exe)
    name='TP-CI-Cutover-'+uuid.uuid4().hex
    d=api.scheduler.NewTask(0);d.RegistrationInfo.Description='Disposable Tetherplane CI transaction test'
    user=api.scheduler.ConnectedUser
    if api.scheduler.ConnectedDomain and '\\' not in user:user=api.scheduler.ConnectedDomain+'\\'+user
    d.Principal.UserId=user;d.Principal.LogonType=3;d.Principal.RunLevel=0
    d.Settings.Enabled=True;d.Settings.AllowDemandStart=True;d.Settings.DisallowStartIfOnBatteries=False;d.Settings.StopIfGoingOnBatteries=False;d.Settings.ExecutionTimeLimit='PT5M'
    a=d.Actions.Create(0);a.Path=str(live);a.Arguments='--arguments-file "'+str(cfg)+'"';a.WorkingDirectory=str(root)
    api.folder.RegisterTaskDefinition(name,d,2,user,None,3,None)
    try:
        api.start(name)
        # Stabilize actual task/process identity before the transaction. Do not
        # weaken the production guard, ignore children, or retry a failed cutover.
        observed=[]
        def stable_idle():
            task=api.task(name)
            pids=api.processes(live)
            child_ids=api.children(pids[0]) if len(pids)==1 else None
            current=dict(state=int(task.State),instances=int(task.GetInstances(0).Count),pids=pids,children=child_ids)
            observed.append(current)
            if len(observed)>=4 and all(x==current for x in observed[-4:]) and current['state']==4 and current['instances']==1 and len(pids)==1 and child_ids==[]:
                return pids[0]
            return None
        try:old_pid=m.wait_until(stable_idle,25,'fixture stable idle identity unavailable')
        finally:m.save_new(root/'initial-task-observations.json',observed)
        pins={str(p):m.file_pin(api,p) for p in [live,profile,cred,cfg,browser_token]};task_hash=api.task_hash(name)
        plan=dict(home=str(Path.home()),pythonw=sys.executable,receipt_root=str(root/'receipts'),live=str(live),task=name,source_commit='synthetic',workflow_run='synthetic',archive_sha256=m.digest_bytes(raw),candidate_sha256=m.digest_bytes(exe),old_sha256=m.digest(live),allowed_config_paths=[str(cfg)],device='CI-FIXTURE',old_principal='legacy-owner',principal='test-owner',expected_profile=original_profile,expected_profile_path=str(profile),expected_capability_count=1,expected_root_count=1,policy_revision=1,apply_timeout=3 if mode=='no_apply' else 30,accept_timeout=3 if mode=='rollback' else 30,rollback_dependency_timeout=10)
        errors=[];stop_controller=threading.Event()
        def controller():
            try:
                if mode=='no_apply': return
                def find():
                    rows=list(Path(plan['receipt_root']).glob('run-*/preflight.json'))
                    return rows[0] if rows else None
                pre=m.wait_until(find,30,'preflight missing');run=pre.parent;p=m.load(pre)
                require(p['staged_acl_matches'] and p['rollback_fixtures']==['after-backup','after-install','None'],'preflight did not qualify rollback')
                require(p['profile_rollback_fixtures']==['after-backup','after-install','None'] and p['profile_only_principal_changed'] and p['profile_acl_matches'],'profile qualification missing')
                require(p['original_browser_required'] and p['original_browser_ready'],'browser dependency preflight missing')
                if mode=='dependency_loss_before_apply':dependency['ready']=False
                m.save_new(run/'apply.json',dict(nonce=p['nonce'],preflight_sha256=m.digest(pre),candidate_sha256=plan['candidate_sha256'],profile_new_sha256=p['profile_new_sha256'],authorized=True))
                if mode in ('rollback','profile_after_backup','profile_after_install','dependency_loss_before_apply','rollback_dependency_recovers'):return
                proof=m.wait_until(lambda:m.load(run/'candidate-running.json') if (run/'candidate-running.json').exists() else None,45,'candidate-running missing')
                trigger=root/'probe-request.tmp'
                trigger.write_text('\n'.join([sys.executable,str(run/'live-probe.pyw'),p['nonce']]),encoding='utf-8');trigger.rename(root/'probe-request.txt')
                probe=m.wait_until(lambda:m.load(run/'live-probe.json') if (run/'live-probe.json').exists() else None,12,'probe receipt missing')
                require(probe['parent_pid']==proof['candidate_pid'] and m.console_clean(probe['start']) and m.console_clean(probe['end']),'live probe failed')
                m.save_new(run/'acceptance.json',dict(nonce=p['nonce'],candidate_pid=proof['candidate_pid'],candidate_sha256=plan['candidate_sha256'],principal='test-owner',policy_revision=1,profile_new_sha256=p['profile_new_sha256'],authenticated_calls_passed=True,capability_ceiling_verified=True,denial_verified=True,scoped_windowless_passed=True,probe_pid=probe['pid']))
            except BaseException as e:errors.append(repr(e))
        thread=threading.Thread(target=controller,daemon=True);thread.start()
        old_switch=m.switch
        def injected(api_arg,live_arg,stage,backup,op,np,fault=None):
            if live_arg==profile and mode=='rollback_dependency_recovers':
                dependency['ready']=False
                timer=threading.Timer(3,lambda:dependency.update(ready=True));timer.daemon=True;timer.start()
                return old_switch(api_arg,live_arg,stage,backup,op,np,'after-install')
            if live_arg==profile and mode in ('profile_after_backup','profile_after_install'):
                return old_switch(api_arg,live_arg,stage,backup,op,np,mode.removeprefix('profile_').replace('_','-'))
            return old_switch(api_arg,live_arg,stage,backup,op,np,fault)
        m.switch=injected
        try: result=m.cutover(plan,raw,api)
        finally: m.switch=old_switch
        thread.join(2)
        report=dict(mode=mode,result=result,controller_errors=errors,controller_finished=not thread.is_alive(),initial_task_observations=observed[-4:])
        expected={'accepted':'ACCEPTED_LENO_SCOPED_PILOT','rollback':'ROLLED_BACK','no_apply':'ABORTED_BEFORE_STOP','profile_after_backup':'ROLLED_BACK','profile_after_install':'ROLLED_BACK','dependency_loss_before_apply':'ABORTED_BEFORE_STOP','rollback_dependency_recovers':'ROLLED_BACK'}[mode]
        guard=next(Path(plan['receipt_root']).glob('run-*/process-guard.json'),None)
        if guard:report['process_guard']=m.load(guard)
        require(result['status']==expected,repr(report))
        require(not errors and not thread.is_alive(),'controller failed: '+repr(report))
        require(api.task_hash(name)==task_hash and all(m.file_pin(api,p)==v for p,v in pins.items() if p not in (str(live),str(profile))),'protected fixture changed')
        expected_profile=dict(original_profile,principal_id='test-owner') if mode=='accepted' else original_profile
        require(m.load(profile)==expected_profile and api.acl(profile)==pins[str(profile)][1],'profile semantics or ACL changed')
        if mode!='accepted':require(m.file_pin(api,profile)==pins[str(profile)],'original profile bytes not restored')
        else:
            require(m.file_pin(api,Path(result['profile_backup']))==pins[str(profile)],'profile rollback copy not exact')
        report['distinct_binary_owner_case']=binary_owner_case
        report['distinct_profile_owner_case']=profile_owner_case
        report['profile_and_acl_verified']=True
        require(m.digest(live)==(plan['candidate_sha256'] if mode=='accepted' else plan['old_sha256']),'unexpected final binary')
        require(api.acl(live)==pins[str(live)][1],'final ACL changed')
        if mode in ('no_apply','dependency_loss_before_apply'):
            require(m.running_one(api,name,live)==old_pid,'pre-stop abort changed live process')
        else:require(m.running_one(api,name,live)!=old_pid,'expected fresh process')
        if mode in ('dependency_loss_before_apply','rollback_dependency_recovers'):
            require(dependency['unavailable_probes']>0,'dependency failure was not actually observed')
            if mode=='rollback_dependency_recovers':
                require(result.get('original_files_restored') and result.get('original_browser_ready_for_rollback'),'rollback readiness gate missing')
            report['dependency_loss_observed']=True
        report['dependency_probes_unavailable']=dependency['unavailable_probes']
        report['task_and_protected_unchanged']=True;report['final_binary_and_acl_match']=True
        run=next(Path(plan['receipt_root']).glob('run-*'))
        if (run/'observer-report.json').exists():report['observer']=m.load(run/'observer-report.json')
        return report
    finally:
        bridge.shutdown();bridge.server_close();bridge_thread.join(2)
        task=api.task(name)
        if task.GetInstances(0).Count:
            api.stop(name);m.wait_until(lambda:api.stopped(name,live),25,'fixture stop failed')
        api.folder.DeleteTask(name,0)


def parent(root,old,new):
    report={'scope':'synthetic disposable Windows CI task; no live device, no real credentials','status':'INCONCLUSIVE','cases':[]}
    try:
        api=m.Windows();require(m.console_clean(api.console()),'GUI parent not console-free')
        report['dacl_matrix']=dacl_fixture_matrix(api,root)
        for mode in ['no_apply','dependency_loss_before_apply','profile_after_backup','profile_after_install','rollback_dependency_recovers','rollback','accepted']:
            report['cases'].append(scenario(api,root,old,new,mode))
        report['status']='NATIVE_OWNER_TRANSACTION_FIXTURES_PASS'
    except BaseException as e:
        import traceback
        report['error']=repr(e)
        report['traceback']=traceback.format_exc()
    m.save_new(root/'native-transaction-report.json',report)
    return 0 if report['status']=='NATIVE_OWNER_TRANSACTION_FIXTURES_PASS' else 1


if __name__=='__main__':
    require(os.name=='nt' and os.environ.get('GITHUB_ACTIONS')=='true','disposable Windows CI only')
    if sys.argv[1]=='parent':raise SystemExit(parent(Path(sys.argv[2]),Path(sys.argv[3]),Path(sys.argv[4])))
    root=Path(sys.argv[2]).resolve();root.mkdir(exist_ok=False)
    cui=Path(sys.executable).resolve(strict=True);gui=cui.with_name('pythonw.exe').resolve(strict=True)
    child=subprocess.run([str(gui),'-I','-B',str(Path(__file__).resolve()),'parent',str(root),str(Path(sys.argv[3]).resolve()),str(Path(sys.argv[4]).resolve())],capture_output=True,creationflags=0x00000008,timeout=180)
    print((root/'native-transaction-report.json').read_text(encoding='utf-8'),flush=True)
    raise SystemExit(child.returncode)
