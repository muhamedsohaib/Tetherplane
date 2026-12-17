"""Portable evidence rules. Never infer causation or field qualification from a lab trace."""
FILETIME_EPOCH = 116444736000000000
MAX_CALLBACK_LAG_FT = 2_500_000  # 250 ms; reject delayed events rather than guess.
CASES = ('baseline', 'inspector_only', 'workload_only', 'combined')


def receipt_delta_ms(receipt_utc_ns, creation_ft):
    return (receipt_utc_ns - (creation_ft - FILETIME_EPOCH) * 100) / 1_000_000


def correlate(event, trace):
    def unresolved(reason):
        return {'status': 'unresolved', 'reason': reason, 'causal_proof': False}
    try:
        pid, session, t = event['pid'], event['session'], event['event_ft']
        uncertainty = event['uncertainty_ft']
        lag = event['callback_ft'] - t
        if session is None or pid <= 0 or uncertainty < 0 or not 0 <= lag <= MAX_CALLBACK_LAG_FT:
            return unresolved('invalid_session_or_callback_timing')
        low, high = t - uncertainty, t + uncertainty
        ident = event.get('identity', {})
        if ident.get('status') == 'identified' and ident['creation_ft'] > low:
            return unresolved('callback_identity_may_postdate_event')
        rows = sorted((r for r in trace if r['pid'] == pid and r['session'] == session), key=lambda r:r['event_ft'])
        starts = [r for r in rows if r['kind'] == 'start' and r['event_ft'] <= high]
        # Event-time WMI timestamps are not exact GetProcessTimes creation timestamps.
        # Retain all plausible starts; do not resolve PID reuse via nearest timestamp.
        if len(starts) != 1:
            return unresolved('missing_or_multiple_starts')
        start = starts[0]
        if start['event_ft'] >= low:
            return unresolved('start_overlaps_event_uncertainty')
        stops = [r for r in rows if r['kind'] == 'stop' and r['event_ft'] >= start['event_ft']]
        if any(r['event_ft'] <= high for r in stops):
            return unresolved('stop_precedes_or_overlaps_event')
        return {'status':'trace_correlated','parent_pid':start['ppid'],'process_start_event_ft':start['event_ft'],
                'image':start.get('image'), 'session':session,'causal_proof':False}
    except (KeyError, TypeError, ValueError):
        return unresolved('incomplete_evidence')


def assess(cases, positive_control, trace_complete):
    result={'status':'INCONCLUSIVE','qualification_granted':False,'affected_cases':[],'causal_proof':False}
    if not positive_control or not trace_complete or set(cases) != set(CASES):
        return result
    if not all(c.get('valid') is True and isinstance(c.get('events'),list) and type(c.get('focus_changed')) is bool for c in cases.values()):
        return result
    result['affected_cases']=[k for k in CASES if cases[k]['events'] or cases[k]['focus_changed']]
    result['status']='LAB_INTERFERENCE_OBSERVED' if result['affected_cases'] else 'LAB_NO_REPRODUCTION'
    return result


def lifecycle_verified(rows, pid, parent, session):
    """Require one start and one later stop for a known owned process."""
    try:
        matching=[r for r in rows if r['pid']==pid and r['session']==session]
        starts=[r for r in matching if r['kind']=='start']
        stops=[r for r in matching if r['kind']=='stop']
        return (len(starts)==len(stops)==1 and starts[0]['ppid']==parent
                and starts[0]['event_ft']<stops[0]['event_ft'])
    except (KeyError,TypeError,ValueError):
        return False
