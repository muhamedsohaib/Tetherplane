import unittest
from console_causality import correlate, assess, FILETIME_EPOCH, receipt_delta_ms, lifecycle_verified

class EvidenceTests(unittest.TestCase):
    def setUp(self):
        self.start={'kind':'start','pid':44,'ppid':11,'session':2,'event_ft':100000,'image':'conhost.exe'}
        self.stop={'kind':'stop','pid':44,'ppid':11,'session':2,'event_ft':140000,'image':'conhost.exe'}
        self.event={'pid':44,'session':2,'event_ft':120000,'callback_ft':121000,'uncertainty_ft':1000,'class':'ConsoleWindowClass','category':'console'}
    def test_short_lived_process_retains_lineage(self):
        a=correlate(self.event,[self.start,self.stop]);self.assertEqual(a['status'],'trace_correlated');self.assertEqual(a['parent_pid'],11)
    def test_pid_reuse_not_guessed(self):
        a=correlate(self.event,[self.start,self.stop,dict(self.start,event_ft=110000)]);self.assertEqual(a['status'],'unresolved')
    def test_stop_before_event_not_live(self):
        self.assertEqual(correlate(dict(self.event,event_ft=150000),[self.start,self.stop])['status'],'unresolved')
    def test_wrong_session_not_correlated(self):
        self.assertEqual(correlate(dict(self.event,session=7),[self.start,self.stop])['status'],'unresolved')
    def test_unknown_session_not_guessed(self):
        self.assertEqual(correlate(dict(self.event,session=None),[self.start,self.stop])['status'],'unresolved')
    def test_boundary_uncertainty_not_guessed(self):
        self.assertEqual(correlate(dict(self.event,event_ft=100500),[self.start,self.stop])['status'],'unresolved')
    def test_callback_identity_not_assumed_event_identity(self):
        ev=dict(self.event,identity={'creation_ft':130000,'status':'identified'})
        self.assertEqual(correlate(ev,[self.start,self.stop])['status'],'unresolved')
    def test_event_delay_not_qualified(self):
        ev=dict(self.event,callback_ft=10000000)
        self.assertEqual(correlate(ev,[self.start,self.stop])['status'],'unresolved')
    def test_trace_start_without_stop_accepted_as_candidate_not_causal_proof(self):
        a=correlate(self.event,[self.start]);self.assertEqual(a['status'],'trace_correlated');self.assertFalse(a['causal_proof'])
    def test_owned_lifecycle_requires_matching_parent(self):
        self.assertTrue(lifecycle_verified([self.start,self.stop],44,11,2))
        self.assertFalse(lifecycle_verified([self.start,self.stop],44,12,2))
    def test_missing_stop_invalidates_lifecycle(self):
        self.assertFalse(lifecycle_verified([self.start],44,11,2))
    def test_reused_pid_invalidates_lifecycle(self):
        self.assertFalse(lifecycle_verified([self.start,self.stop,dict(self.start,event_ft=160000)],44,11,2))
    def test_precision_integer_filetime(self):
        self.assertAlmostEqual(receipt_delta_ms(1797515787290476100,134419893867858403),504.6358,places=3)
    def test_matrix_clean_does_not_grant_field_acceptance(self):
        cases={x:{'valid':True,'events':[],'focus_changed':False} for x in ('baseline','inspector_only','workload_only','combined')}
        a=assess(cases,True,True);self.assertEqual(a['status'],'LAB_NO_REPRODUCTION');self.assertFalse(a['qualification_granted'])
    def test_inspector_effect_not_root_cause_proof(self):
        cases={x:{'valid':True,'events':[],'focus_changed':False} for x in ('baseline','inspector_only','workload_only','combined')}
        cases['inspector_only']['events']=[self.event];cases['combined']['events']=[self.event]
        a=assess(cases,True,True);self.assertEqual(a['status'],'LAB_INTERFERENCE_OBSERVED');self.assertIn('inspector_only',a['affected_cases']);self.assertFalse(a['qualification_granted'])
    def test_missing_control_fails_closed(self):
        cases={x:{'valid':True,'events':[],'focus_changed':False} for x in ('baseline','inspector_only','workload_only','combined')}
        self.assertEqual(assess(cases,False,True)['status'],'INCONCLUSIVE')
    def test_invalid_case_fails_closed(self):
        cases={x:{'valid':True,'events':[],'focus_changed':False} for x in ('baseline','inspector_only','workload_only','combined')};cases['combined']['valid']=False
        self.assertEqual(assess(cases,True,True)['status'],'INCONCLUSIVE')
    def test_missing_case_fails_closed(self):
        self.assertEqual(assess({},True,True)['status'],'INCONCLUSIVE')
    def test_focus_change_without_event_is_failure(self):
        cases={x:{'valid':True,'events':[],'focus_changed':False} for x in ('baseline','inspector_only','workload_only','combined')};cases['baseline']['focus_changed']=True
        self.assertEqual(assess(cases,True,True)['affected_cases'],['baseline'])
if __name__=='__main__': unittest.main()
