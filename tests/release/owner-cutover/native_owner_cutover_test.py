"""Actual Task Scheduler/NTFS/GUI transaction on a disposable Windows CI runner only."""
import base64
import io
import json
import os
from pathlib import Path
import shutil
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


def scenario(api,base,old,new,mode):
    root=base/mode;root.mkdir();(root/'DISPOSABLE_CI_FIXTURE').touch()
    live=root/'tp-fixture.exe';shutil.copyfile(old,live)
    profile=root/'profile.json';profile.write_text(json.dumps({'principal_id':'test-owner'}),encoding='utf-8')
    cred=root/'dummy-credential';cred.write_text('synthetic-fixture-only',encoding='utf-8')
    state=root/'state';state.mkdir()
    cfg=root/'args.json';cfg.write_text(json.dumps(['--device-id','CI-FIXTURE','--relay-url','wss://invalid.example/test','--principal-profile',str(profile),'--device-credential-file',str(cred),'--state-dir',str(state),'--allow',str(root)]),encoding='utf-8')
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
        api.start(name);old_pid=m.wait_until(lambda:m.running_one(api,name,live),25,'fixture start failed')
        pins={str(p):m.file_pin(api,p) for p in [live,profile,cred,cfg]};task_hash=api.task_hash(name)
        plan=dict(home=str(Path.home()),pythonw=sys.executable,receipt_root=str(root/'receipts'),live=str(live),task=name,source_commit='synthetic',workflow_run='synthetic',archive_sha256=m.digest_bytes(raw),candidate_sha256=m.digest_bytes(exe),old_sha256=m.digest(live),allowed_config_paths=[str(cfg)],device='CI-FIXTURE',principal='test-owner',policy_revision=1,apply_timeout=3 if mode=='no_apply' else 30,accept_timeout=3 if mode=='rollback' else 30)
        errors=[];stop_controller=threading.Event()
        def controller():
            try:
                if mode=='no_apply': return
                def find():
                    rows=list(Path(plan['receipt_root']).glob('run-*/preflight.json'))
                    return rows[0] if rows else None
                pre=m.wait_until(find,30,'preflight missing');run=pre.parent;p=m.load(pre)
                require(p['staged_acl_matches'] and p['rollback_fixtures']==['after-backup','after-install','None'],'preflight did not qualify rollback')
                m.save_new(run/'apply.json',dict(nonce=p['nonce'],preflight_sha256=m.digest(pre),candidate_sha256=plan['candidate_sha256'],authorized=True))
                if mode=='rollback':return
                proof=m.wait_until(lambda:m.load(run/'candidate-running.json') if (run/'candidate-running.json').exists() else None,45,'candidate-running missing')
                trigger=root/'probe-request.tmp'
                trigger.write_text('\n'.join([sys.executable,str(run/'live-probe.pyw'),p['nonce']]),encoding='utf-8');trigger.rename(root/'probe-request.txt')
                probe=m.wait_until(lambda:m.load(run/'live-probe.json') if (run/'live-probe.json').exists() else None,12,'probe receipt missing')
                require(probe['parent_pid']==proof['candidate_pid'] and m.console_clean(probe['start']) and m.console_clean(probe['end']),'live probe failed')
                m.save_new(run/'acceptance.json',dict(nonce=p['nonce'],candidate_pid=proof['candidate_pid'],candidate_sha256=plan['candidate_sha256'],principal='test-owner',policy_revision=1,authenticated_calls_passed=True,capability_ceiling_verified=True,denial_verified=True,scoped_windowless_passed=True,probe_pid=probe['pid']))
            except BaseException as e:errors.append(repr(e))
        thread=threading.Thread(target=controller,daemon=True);thread.start()
        result=m.cutover(plan,raw,api);thread.join(2)
        report=dict(mode=mode,result=result,controller_errors=errors,controller_finished=not thread.is_alive())
        expected={'accepted':'ACCEPTED_LENO_SCOPED_PILOT','rollback':'ROLLED_BACK','no_apply':'ABORTED_BEFORE_STOP'}[mode]
        require(result['status']==expected,repr(report))
        require(not errors and not thread.is_alive(),'controller failed: '+repr(report))
        require(api.task_hash(name)==task_hash and all(m.file_pin(api,p)==v for p,v in pins.items() if p!=str(live)),'protected fixture changed')
        require(m.digest(live)==(plan['candidate_sha256'] if mode=='accepted' else plan['old_sha256']),'unexpected final binary')
        require(api.acl(live)==pins[str(live)][1],'final ACL changed')
        if mode=='no_apply':require(m.running_one(api,name,live)==old_pid,'no-apply changed live process')
        else:require(m.running_one(api,name,live)!=old_pid,'expected fresh process')
        report['task_and_protected_unchanged']=True;report['final_binary_and_acl_match']=True
        run=next(Path(plan['receipt_root']).glob('run-*'))
        if (run/'observer-report.json').exists():report['observer']=m.load(run/'observer-report.json')
        return report
    finally:
        task=api.task(name)
        if task.GetInstances(0).Count:
            api.stop(name);m.wait_until(lambda:api.stopped(name,live),25,'fixture stop failed')
        api.folder.DeleteTask(name,0)


def parent(root,old,new):
    report={'scope':'synthetic disposable Windows CI task; no live device, no real credentials','status':'INCONCLUSIVE','cases':[]}
    try:
        api=m.Windows();require(m.console_clean(api.console()),'GUI parent not console-free')
        for mode in ['no_apply','rollback','accepted']:
            report['cases'].append(scenario(api,root,old,new,mode))
        report['status']='NATIVE_OWNER_TRANSACTION_FIXTURES_PASS'
    except BaseException as e:report['error']=repr(e)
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
