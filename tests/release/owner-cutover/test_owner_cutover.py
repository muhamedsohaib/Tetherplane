import tempfile
import unittest
import json
from pathlib import Path
from unittest.mock import patch
import owner_cutover as m


class FilesAPI:
    def acl(self, path): return 'fixture-acl'
    def clone_acl(self, src, dst): pass


class OwnerCutoverTests(unittest.TestCase):
    def test_acl_clone_preserves_matching_inherited_dacl(self):
        class SD:
            def __init__(self, owner, group, dacl):
                self.parts={1:owner,2:group,4:dacl}
            def GetSecurityDescriptorControl(self):return (0x8404,1)
            def GetSecurityDescriptorDacl(self):return self.parts[4]
        class Security:
            def __init__(self,od,gd,dd,force_fallback=False):
                self.src=SD('source-owner','source-group','source-dacl')
                self.dst=SD('other-owner' if od else 'source-owner','other-group' if gd else 'source-group','other-dacl' if dd else 'source-dacl')
                self.calls=[];self.force_fallback=force_fallback
            def GetFileSecurity(self,path,flags):return self.src if path=='src' else self.dst
            def ConvertSecurityDescriptorToStringSecurityDescriptor(self,sd,version,flags):
                return '|'.join(sd.parts[k] for k in (1,2,4) if flags&k)
            def SetFileSecurity(self,path,flags,sd):
                self.calls.append(('set',path,flags))
                for k in (1,2,4):
                    if flags&k:self.dst.parts[k]=sd.parts[k]
            def SetNamedSecurityInfo(self,path,kind,flags,owner,group,dacl,sacl):
                self.calls.append(('named',path,flags))
                if not self.force_fallback:self.dst.parts[4]=dacl
        for od,gd,dd,fallback in ((False,False,False,False),(True,False,False,False),(False,True,False,False),(True,True,True,False),(False,False,True,True)):
            api=object.__new__(m.Windows)
            api.sec=Security(od,gd,dd,fallback);api.security_flags=7
            api.clone_acl('src','dst')
            self.assertEqual(api.acl('src'),api.acl('dst'))
            expected=[]
            if od or gd:expected.append(('set','dst',(1 if od else 0)|(2 if gd else 0)))
            if dd:expected.append(('named','dst',0x20000004))
            if fallback:expected.append(('set','dst',4))
            self.assertEqual(api.sec.calls,expected)

    def test_acl_failure_never_writes_stage_payload(self):
        class RefusingAPI(FilesAPI):
            def clone_acl(self,src,dst):raise m.GateError('security mismatch')
        with tempfile.TemporaryDirectory() as d:
            source=Path(d)/'original';source.write_bytes(b'original')
            stage=Path(d)/'stage'
            with self.assertRaises(m.GateError):
                m.copy_bytes_pinned(RefusingAPI(),b'candidate',stage,source,m.digest_bytes(b'candidate'))
            self.assertEqual(stage.read_bytes(),b'')
            self.assertEqual(source.read_bytes(),b'original')

    def test_archive_exact(self):
        p=Path(__file__).parent.parent/'TP-Leno-launcher-candidate-d9ba8520.zip'
        if not p.exists(): self.skipTest('real artifact not available in portable fixture')
        raw=p.read_bytes()
        plan=dict(archive_sha256='685c9d1b28ea2c53fbd3eff62f0aa872d1f5c6a552b579e54eb7f54f3b3668cf',source_commit='d9ba85205b0548bb32abf4f587c74b06bba43285',workflow_run='49770050857',candidate_sha256='6028ad2b79aa0af272e9aa0e2c818671bb6623b67b003e71562d48550a21563c')
        self.assertEqual(m.digest_bytes(m.read_archive(raw,plan)),plan['candidate_sha256'])
        with self.assertRaises(m.GateError): m.read_archive(raw+b'X',plan)

    def test_profile_change_only(self):
        profile=dict(principal_id='legacy',authentication='local_process_binding',allowed_devices=['Leno'],allowed_capabilities=['device.status'],allowed_directories=['fixture'])
        plan=dict(old_principal='legacy',principal='verified-owner',device='Leno',expected_profile=profile,expected_capability_count=1,expected_root_count=1)
        raw=json.dumps(profile,indent=2).replace('\n','\r\n').encode()
        updated=m.profile_rebind(raw,plan)
        self.assertEqual(updated,raw.replace(b'"legacy"',b'"verified-owner"'))
        for changed in [dict(profile,allowed_capabilities=['device.status','process.run']),dict(profile,principal_id='different'),dict(profile,allowed_directories=['other'])]:
            with self.assertRaises(m.GateError):m.profile_rebind(json.dumps(changed).encode(),plan)
        with self.assertRaises(m.GateError):m.profile_rebind(raw.replace(b'"principal_id":',b'"principal_id":"legacy", "principal_id":',1),plan)

    def test_dual_restoration_independent(self):
        with tempfile.TemporaryDirectory() as d:
            api=FilesAPI();rows=[]
            for name in ['profile','binary']:
                a,b,c,e=(Path(d)/(name+x) for x in ['.live','.stage','.backup','.failed'])
                a.write_bytes(b'old');b.write_bytes(b'new');op=m.file_pin(api,a);np=m.file_pin(api,b)
                m.switch(api,a,b,c,op,np);rows.append((a,c,e,op,np))
            rows[0][1].write_bytes(b'bad')
            with self.assertRaises(m.GateError):m.restore_pair(api,rows)
            self.assertEqual(rows[1][0].read_bytes(),b'old')
            self.assertEqual(rows[0][0].read_bytes(),b'new')

    def test_rollback_each_interruption(self):
        with tempfile.TemporaryDirectory() as d:
            p=Path(d)/'live.exe';p.write_bytes(b'live untouched')
            self.assertEqual(m.rollback_fixtures(FilesAPI(),p,'test'),['after-backup','after-install','None'])
            self.assertEqual(p.read_bytes(),b'live untouched')

    def test_concurrent_unknown_binary_is_preserved(self):
        with tempfile.TemporaryDirectory() as d:
            a,b,c,e=(Path(d)/x for x in ['live','stage','backup','failed'])
            a.write_bytes(b'old');b.write_bytes(b'new');api=FilesAPI();op=m.file_pin(api,a);np=m.file_pin(api,b)
            m.switch(api,a,b,c,op,np);a.write_bytes(b'unrelated')
            with self.assertRaises(m.GateError): m.restore(api,a,c,e,op,np)
            self.assertEqual(a.read_bytes(),b'unrelated');self.assertEqual(c.read_bytes(),b'old')

    def test_bad_backup_not_restored(self):
        with tempfile.TemporaryDirectory() as d:
            a,b,c,e=(Path(d)/x for x in ['live','stage','backup','failed'])
            a.write_bytes(b'old');b.write_bytes(b'new');api=FilesAPI();op=m.file_pin(api,a);np=m.file_pin(api,b)
            m.switch(api,a,b,c,op,np);c.write_bytes(b'bad')
            with self.assertRaises(m.GateError): m.restore(api,a,c,e,op,np)
            self.assertEqual(a.read_bytes(),b'new')

    def test_stale_and_missing_markers(self):
        with tempfile.TemporaryDirectory() as d:
            p=Path(d)/'marker.json'
            with self.assertRaises(m.GateError): m.marker(p,{'nonce':'current'},.01)
            m.save_new(p,{'nonce':'previous'})
            with self.assertRaises(m.GateError): m.marker(p,{'nonce':'current'},.1)
            with self.assertRaises(m.GateError): m.save_new(p,{'nonce':'overwrite'})
            self.assertEqual(m.load(p),{'nonce':'previous'})

    def test_browser_dependency_exact_binding(self):
        with tempfile.TemporaryDirectory() as d:
            p=Path(d)/'token';p.write_text('synthetic-token')
            plan={'device':'Leno'}
            for values in [{},{'--browser-bridge':['127.0.0.1:17660']},{'--browser-bridge':['192.0.2.1:17660'],'--browser-bridge-token-file':[str(p)]},{'--browser-bridge':['127.0.0.1:17655'],'--browser-bridge-token-file':[str(p)]}]:
                with self.assertRaises(m.GateError):m.original_browser_dependency(values,plan)
            self.assertEqual(m.original_browser_dependency({'--browser-bridge':['127.0.0.1:17660'],'--browser-bridge-token-file':[str(p)]},plan),('127.0.0.1',17660,p))
    def test_browser_dependency_no_auth_fallback(self):
        import socketserver,threading
        with tempfile.TemporaryDirectory() as d:
            token=Path(d)/'token';token.write_text('synthetic-token')
            seen=[];phase={'value':'standby'}
            class Handler(socketserver.StreamRequestHandler):
                def handle(self):
                    q=json.loads(self.rfile.readline(65537));seen.append(q['type'])
                    assert q['token']=='synthetic-token'
                    if phase['value']=='standby':r=dict(status='error',error=dict(code='capability_unavailable'))
                    elif phase['value']=='denied':r=dict(status='error',error=dict(code='permission_denied'))
                    elif q['type']=='handshake':r=dict(status='success',data=dict(operations=['status']))
                    else:
                        assert q['capability']=='browser.status'
                        r=dict(status='success',data=dict(available=True))
                    self.wfile.write((json.dumps(dict(request_id=q['request_id'],**r))+'\n').encode())
            with socketserver.TCPServer(('127.0.0.1',0),Handler) as server:
                worker=threading.Thread(target=server.serve_forever,daemon=True);worker.start()
                try:
                    dep=('127.0.0.1',server.server_address[1],token)
                    self.assertFalse(m.browser_dependency_ready(dep))
                    phase['value']='ready';self.assertTrue(m.browser_dependency_ready(dep))
                    phase['value']='denied'
                    with self.assertRaises(m.GateError):m.browser_dependency_ready(dep)
                    self.assertEqual(seen,['handshake','handshake','invoke','handshake'])
                finally:server.shutdown();worker.join(2)

    def test_config_gates(self):
        self.assertEqual(m.config_values(['--device-id','Leno','--allow','a','--allow','b'])['--allow'],['a','b'])
        for args in [[],['--device-id'],['--device-id','--bad'],['--device-id','Leno','--device-id','X'],['device-id','Leno']]:
            if not args: continue
            with self.assertRaises(m.GateError): m.config_values(args)

    def test_console_gate(self):
        good=dict(count=0,error=6,hwnd=0,cp=0)
        self.assertTrue(m.console_clean(good))
        for k in ['count','hwnd','cp','error']:
            b=dict(good);b[k]=5;self.assertFalse(m.console_clean(b))
        self.assertFalse(m.console_clean({}))

    def test_failed_windows_init_has_receipt(self):
        with tempfile.TemporaryDirectory() as d:
            p=Path(d);plan=dict(receipt_root=str(p/'receipts'),live=str(p/'live'),task='fixture',candidate_sha256='0'*64)
            with patch.object(m,'Windows',side_effect=RuntimeError('redacted')):
                r=m.cutover(plan,b'bad')
            self.assertEqual(r['status'],'ABORTED_BEFORE_STOP')
            self.assertEqual(len(list((p/'receipts').glob('run-*/result.json'))),1)


if __name__=='__main__': unittest.main(verbosity=2)
