use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{Value, json};
use tether_browser_provider::BrowserProvider;
use tether_core::{
    Actor, ActorKind, CapabilityError, CapabilityProvider, CapabilityRouter, CapabilityState,
    ErrorCode, InvocationEnvelope, LocalPolicyBroker, LocalPolicyConfig, PrincipalProfile,
    ProviderResult, ResponseMode, ResultEnvelope, ResultStatus, SynchronizedDevicePolicy, Timing,
    ToolFamily, TrustedOwnershipRegistry, VerificationStatus, tool_family_for_capability,
};
use tether_desktop_provider::DesktopProvider;
#[cfg(windows)]
use tether_desktop_provider::{
    ForegroundLeaseStore, PrivateClipboard, WindowsHumanActivityMonitor,
    WindowsPhysicalDesktopExecutor, WindowsUiaBackend,
};
use tether_filesystem_provider::FilesystemProvider;
use tether_process_provider::ProcessProvider;
use tether_search_provider::SearchProvider;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::audit::{
    AuditProvider, AuditStore, DegradedObservation, EvidenceContext, EvidenceDispatch,
    EvidenceKeyScope, EvidenceObservation, EvidenceStore,
};
use crate::idempotency::{
    IdempotencyLookup, IdempotencyStore, auto_idempotency_key, conflict_result,
    is_mutation_capability, pending_result, store_failure_result, unavailable_result,
    uncertain_completion_result,
};
use crate::job::JobProvider;

pub struct AgentRuntime {
    router: CapabilityRouter,
    policy: Arc<LocalPolicyBroker>,
    device_provider: Arc<DeviceProvider>,
    browser_provider: Option<Arc<BrowserProvider>>,
    bound_principal_id: Option<String>,
    bound_device_id: Option<String>,
    state_dir: Option<PathBuf>,
    is_relay: bool,
    audit_store: Option<Arc<AuditStore>>,
    idempotency_store: Option<Arc<Mutex<IdempotencyStore>>>,
    policy_update_lock: std::sync::Mutex<()>,
    evidence_store: Option<Arc<EvidenceStore>>,
    health: Arc<CapabilityHealthTracker>,
}

/// Namespaces with trackable health. `batch` is deliberately excluded: it
/// is an in-process combinator whose outcomes aggregate leaf results, so
/// attributing them to `batch` would misreport leaf failures.
const TRACKED_NAMESPACES: &[&str] = &[
    "device",
    "filesystem",
    "search",
    "process",
    "job",
    "audit",
    "browser",
    "desktop",
];

/// Which authority observed degradation. Each heals via its own authority:
/// a healthy probe heals probe-observed degradation, but it must never
/// conceal outcome-observed sub-service failures (only a succeeding
/// execution heals those).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DegradedSource {
    Probe,
    Outcome,
}

#[derive(Clone, Debug)]
struct TrackedHealth {
    state: CapabilityState,
    observed_at_ms: u64,
    reason: Option<String>,
    degraded_source: Option<DegradedSource>,
}

/// Authoritative re-probe outcome. A deliberate fresh check confirms its
/// verdict immediately, unlike noisy single-execution outcomes.
enum ProbeSignal {
    Ready,
    Degraded { reason: &'static str },
    HardFail { code: ErrorCode },
    SoftFail { code: ErrorCode },
}

#[derive(Clone, Debug)]
enum HealthSignal {
    Success,
    SoftFail { code: ErrorCode },
    HardFail { code: ErrorCode },
}

/// Live per-namespace health. Every router outcome and every re-probe
/// updates it; capability reporting reads it. Reasons are fixed templates
/// over namespace + code and never echo provider messages.
#[derive(Default)]
struct CapabilityHealthTracker {
    states: StdMutex<HashMap<String, TrackedHealth>>,
}

impl CapabilityHealthTracker {
    fn new() -> Self {
        Self::default()
    }

    fn record_outcome(&self, capability: &str, result: &ResultEnvelope) {
        let Some(namespace) = split_namespace(capability) else {
            return;
        };
        if !TRACKED_NAMESPACES.contains(&namespace) {
            return;
        }
        let signal = match (&result.status, &result.error) {
            (ResultStatus::Success, _) => HealthSignal::Success,
            (_, Some(error)) => match error.code {
                ErrorCode::Disconnected => HealthSignal::HardFail {
                    code: error.code.clone(),
                },
                ErrorCode::Timeout
                | ErrorCode::CapabilityUnavailable
                | ErrorCode::ProviderFailure => HealthSignal::SoftFail {
                    code: error.code.clone(),
                },
                _ => return,
            },
            (_, None) => return,
        };
        self.apply(namespace, signal, false);
    }

    fn record_probe(&self, namespace: &str, signal: ProbeSignal) {
        if !TRACKED_NAMESPACES.contains(&namespace) {
            return;
        }
        match signal {
            ProbeSignal::Ready => self.apply_probe_ready(namespace),
            ProbeSignal::Degraded { reason } => {
                self.set(
                    namespace,
                    CapabilityState::Degraded,
                    Some(reason.to_owned()),
                    Some(DegradedSource::Probe),
                );
            }
            ProbeSignal::HardFail { code } => {
                self.apply(namespace, HealthSignal::HardFail { code }, true);
            }
            ProbeSignal::SoftFail { code } => {
                self.apply(namespace, HealthSignal::SoftFail { code }, true);
            }
        }
    }

    fn get(&self, namespace: &str) -> Option<TrackedHealth> {
        self.states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(namespace)
            .cloned()
    }

    /// A healthy probe heals everything except outcome-observed
    /// degradation, which only a succeeding execution can confirm away.
    fn apply_probe_ready(&self, namespace: &str) {
        let mut states = self
            .states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stay_degraded = matches!(
            states.get(namespace),
            Some(health)
                if health.state == CapabilityState::Degraded
                    && health.degraded_source == Some(DegradedSource::Outcome)
        );
        if stay_degraded {
            return;
        }

        states.insert(
            namespace.to_owned(),
            TrackedHealth {
                state: CapabilityState::Ready,
                observed_at_ms: now_millis(),
                reason: None,
                degraded_source: None,
            },
        );
    }

    /// `confirmed` distinguishes deliberate probes (condemn directly)
    /// from noisy single outcomes (regress to recovering first).
    /// `observed_at_ms` advances on every applied signal except the
    /// conservative stay (soft signal while disconnected), which neither
    /// confirms nor changes the verdict.
    fn apply(&self, namespace: &str, signal: HealthSignal, confirmed: bool) {
        let mut states = self
            .states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = states.get(namespace);
        let now = now_millis();
        let next: Option<TrackedHealth> = match signal {
            HealthSignal::Success => Some(TrackedHealth {
                state: CapabilityState::Ready,
                observed_at_ms: now,
                reason: None,
                degraded_source: None,
            }),
            HealthSignal::SoftFail { code } => {
                if matches!(
                    current,
                    Some(health) if health.state == CapabilityState::Disconnected
                ) {
                    None
                } else {
                    Some(TrackedHealth {
                        state: CapabilityState::Degraded,
                        observed_at_ms: now,
                        reason: Some(format!("{namespace} impaired ({})", error_code_slug(&code))),
                        degraded_source: Some(DegradedSource::Outcome),
                    })
                }
            }
            HealthSignal::HardFail { code } => {
                let condemn = confirmed
                    || !matches!(
                        current.map(|health| health.state),
                        Some(CapabilityState::Ready | CapabilityState::Degraded)
                    );
                if condemn {
                    Some(TrackedHealth {
                        state: CapabilityState::Disconnected,
                        observed_at_ms: now,
                        reason: Some(format!(
                            "{namespace} unreachable ({})",
                            error_code_slug(&code)
                        )),
                        degraded_source: None,
                    })
                } else {
                    Some(TrackedHealth {
                        state: CapabilityState::Recovering,
                        observed_at_ms: now,
                        reason: Some(format!(
                            "{namespace} recovering after failure ({})",
                            error_code_slug(&code)
                        )),
                        degraded_source: None,
                    })
                }
            }
        };
        if let Some(health) = next {
            // An actual new outcome renews the evidence even when its verdict is unchanged.
            states.insert(namespace.to_owned(), health);
        }
    }

    fn set(
        &self,
        namespace: &str,
        state: CapabilityState,
        reason: Option<String>,
        degraded_source: Option<DegradedSource>,
    ) {
        self.states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                namespace.to_owned(),
                TrackedHealth {
                    state,
                    observed_at_ms: now_millis(),
                    reason,
                    degraded_source,
                },
            );
    }
}

fn split_namespace(capability: &str) -> Option<&str> {
    capability.split_once('.').map(|(namespace, _)| namespace)
}

fn error_code_slug(code: &ErrorCode) -> &'static str {
    match code {
        ErrorCode::Disconnected => "disconnected",
        ErrorCode::Timeout => "timeout",
        ErrorCode::CapabilityUnavailable => "capability_unavailable",
        ErrorCode::ProviderFailure => "provider_failure",
        _ => "error",
    }
}

fn now_millis() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

impl AgentRuntime {
    #[cfg(test)]
    pub fn new(
        allowed_roots: Vec<PathBuf>,
        principal: Option<PrincipalProfile>,
        state_dir: Option<&Path>,
        browser_provider: Option<Arc<BrowserProvider>>,
    ) -> Result<Self, CapabilityError> {
        Self::new_with_device(allowed_roots, principal, state_dir, browser_provider, None)
    }

    pub fn new_with_device(
        allowed_roots: Vec<PathBuf>,
        principal: Option<PrincipalProfile>,
        state_dir: Option<&Path>,
        browser_provider: Option<Arc<BrowserProvider>>,
        bound_device_id: Option<&str>,
    ) -> Result<Self, CapabilityError> {
        Self::new_with_desktop_init(
            allowed_roots,
            principal,
            state_dir,
            browser_provider,
            bound_device_id,
            default_desktop_initializer,
        )
    }

    fn new_with_desktop_init<F>(
        mut allowed_roots: Vec<PathBuf>,
        principal: Option<PrincipalProfile>,
        state_dir: Option<&Path>,
        browser_provider: Option<Arc<BrowserProvider>>,
        bound_device_id: Option<&str>,
        build_desktop: F,
    ) -> Result<Self, CapabilityError>
    where
        F: FnOnce(&Arc<TrustedOwnershipRegistry>) -> Result<Arc<DesktopProvider>, CapabilityError>,
    {
        if allowed_roots.is_empty()
            && let Some(profile) = principal.as_ref()
            && !profile.allowed_directories.is_empty()
        {
            allowed_roots.clone_from(&profile.allowed_directories);
        }
        if allowed_roots.is_empty() {
            allowed_roots.push(std::env::current_dir().map_err(|error| CapabilityError {
                code: ErrorCode::ProviderFailure,
                message: format!("failed to resolve runtime working directory: {error}"),
                recovery_hint: None,
                details: serde_json::json!({}),
            })?);
        }
        let bound_principal_id = principal
            .as_ref()
            .map(|profile| profile.principal_id.clone());
        let bound_device_id = bound_device_id.map(ToOwned::to_owned);
        let job_available = state_dir.is_some();
        let audit_store = if let Some(state_dir) = state_dir.as_ref() {
            Some(Arc::new(AuditStore::new(state_dir)?))
        } else {
            None
        };
        let audit_available = audit_store.is_some();
        let idempotency_store = if let Some(state_dir) = state_dir {
            Some(Arc::new(Mutex::new(IdempotencyStore::new(state_dir)?)))
        } else {
            None
        };
        let evidence_store = if let Some(state_dir) = state_dir {
            Some(Arc::new(EvidenceStore::new(state_dir)?))
        } else {
            None
        };
        let mut policy_config = LocalPolicyConfig::new(allowed_roots);
        if let Some(profile) = principal {
            policy_config = policy_config.with_principal(profile);
        }
        let policy = Arc::new(LocalPolicyBroker::new(policy_config));
        if let Some(dir) = state_dir
            && let Some(persisted) = load_persisted_policy(dir, bound_device_id.as_deref())?
        {
            policy.set_synchronized_policy(Some(persisted));
        }

        let mut router = CapabilityRouter::with_policy(Arc::clone(&policy) as Arc<_>);
        let ownership = Arc::new(TrustedOwnershipRegistry::new());
        let health = Arc::new(CapabilityHealthTracker::new());
        let desktop = build_desktop_components(&ownership, build_desktop);

        let device_provider = Arc::new(DeviceProvider::new(
            Arc::clone(&policy),
            job_available,
            audit_available,
            browser_provider.clone(),
            desktop.capability,
            Arc::clone(&health),
        ));
        router.register(Arc::clone(&device_provider) as Arc<_>)?;
        router.register(Arc::new(FilesystemProvider::with_policy(Arc::clone(
            &policy,
        ))))?;
        router.register(Arc::new(SearchProvider::with_policy(Arc::clone(&policy))))?;
        router.register(Arc::new(ProcessProvider::with_ownership(Arc::clone(
            &ownership,
        ))))?;
        if let Some(state_dir) = state_dir.as_ref() {
            router.register(Arc::new(JobProvider::new(state_dir)?))?;
        } else {
            router.register(Arc::new(UnavailableProvider::new("job")))?;
        }
        if let Some(audit_store) = audit_store.as_ref() {
            router.register(Arc::new(AuditProvider::new(Arc::clone(audit_store))))?;
        } else {
            router.register(Arc::new(UnavailableProvider::new("audit")))?;
        }
        if let Some(browser) = &browser_provider {
            router.register(Arc::clone(browser) as Arc<_>)?;
        } else {
            router.register(Arc::new(UnavailableProvider::new("browser")))?;
        }
        router.register(desktop.provider)?;

        let is_relay = bound_device_id.is_some();
        Ok(Self {
            router,
            policy,
            device_provider,
            browser_provider,
            bound_principal_id,
            bound_device_id,
            state_dir: state_dir.map(Path::to_path_buf),
            is_relay,
            audit_store,
            idempotency_store,
            policy_update_lock: std::sync::Mutex::new(()),
            evidence_store,
            health,
        })
    }

    #[must_use]
    pub fn has_browser_provider(&self) -> bool {
        self.browser_provider.is_some()
    }

    pub async fn refresh_browser_availability(&self) -> bool {
        let Some(browser) = &self.browser_provider else {
            return false;
        };
        let previous = browser.current_capability_report();
        // S3: one bridge round-trip refreshes the cached report and
        // records into the shared tracker, with unreachable
        // (Disconnected) distinguished from impaired.
        match browser.probe_with_report().await {
            Ok(report) => match report.degraded_reason {
                None => self.health.record_probe("browser", ProbeSignal::Ready),
                Some(_) => self.health.record_probe(
                    "browser",
                    ProbeSignal::Degraded {
                        reason: "browser bridge reports unavailable",
                    },
                ),
            },
            Err(error) => match error.code {
                ErrorCode::Disconnected => {
                    self.health.record_probe(
                        "browser",
                        ProbeSignal::HardFail {
                            code: ErrorCode::Disconnected,
                        },
                    );
                }
                code => {
                    self.health
                        .record_probe("browser", ProbeSignal::SoftFail { code });
                }
            },
        }
        previous != browser.current_capability_report()
    }

    pub(crate) fn state_directory(&self) -> Option<&Path> {
        self.state_dir.as_deref()
    }

    #[must_use]
    pub fn applied_policy_revision(&self) -> u64 {
        self.policy
            .synchronized_policy()
            .map_or(0, |policy| policy.revision)
    }

    #[must_use]
    pub fn device_status(&self) -> Value {
        self.device_provider.status()
    }

    #[must_use]
    pub fn device_capabilities(
        &self,
        principal_id: Option<&str>,
        device_id: Option<&str>,
    ) -> Value {
        // Separate ceiling from identity: report capabilities for the
        // authenticated principal, never manufacture owner authority.
        // Local-only stdio without a remote principal may fall back to bound.
        let effective_principal = if self.is_relay {
            principal_id
        } else {
            principal_id.or(self.bound_principal_id.as_deref())
        };
        self.device_provider
            .capabilities_for(effective_principal, device_id)
    }

    pub fn apply_synchronized_policy(
        &self,
        policy: SynchronizedDevicePolicy,
    ) -> Result<Value, CapabilityError> {
        let _guard = self
            .policy_update_lock
            .lock()
            .map_err(|_| CapabilityError {
                code: ErrorCode::ProviderFailure,
                message: "synchronized policy lock was poisoned".to_owned(),
                recovery_hint: None,
                details: json!({}),
            })?;

        if let Some(idempotent_ack) = self.validate_synchronized_policy(&policy)? {
            return Ok(idempotent_ack);
        }

        let revision = policy.revision;
        let device_id = policy.device_id.clone();
        let owner_principal_id = policy.owner_principal_id.clone();
        let updated_by = if policy.updated_by.is_empty() {
            owner_principal_id.clone()
        } else {
            policy.updated_by.clone()
        };

        if let Some(state_dir) = self.state_dir.as_ref() {
            persist_synchronized_policy(state_dir, &policy)?;
        }

        self.policy.set_synchronized_policy(Some(policy));
        self.record_policy_sync_audit(&device_id, &updated_by, revision);

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));

        Ok(json!({
            "deviceId": device_id,
            "revision": revision,
            "applied": true,
            "appliedAtMs": now_ms,
            "status": self.device_status(),
            "capabilities": self.device_capabilities(Some(&owner_principal_id), Some(&device_id)),
        }))
    }

    fn validate_synchronized_policy(
        &self,
        policy: &SynchronizedDevicePolicy,
    ) -> Result<Option<Value>, CapabilityError> {
        let revision = policy.revision;
        let current = self.policy.synchronized_policy();
        let current_revision = current.as_ref().map_or(0, |existing| existing.revision);

        if let Err(message) = policy.validate_invariants() {
            return Err(invalid_arguments_with_details(
                &message,
                json!({ "rejected_revision": revision, "current_revision": current_revision }),
            ));
        }

        if let Some(expected_device_id) = self.bound_device_id.as_deref()
            && policy.device_id != expected_device_id
        {
            return Err(invalid_arguments_with_details(
                &format!(
                    "policy_sync target device '{}' does not match bound device '{}'",
                    policy.device_id, expected_device_id
                ),
                json!({
                    "expected_device_id": expected_device_id,
                    "policy_device_id": policy.device_id,
                    "current_revision": current_revision,
                }),
            ));
        }

        let Some(existing) = current.as_ref() else {
            return Ok(None);
        };
        if existing.device_id != policy.device_id {
            return Err(invalid_arguments_with_details(
                &format!(
                    "policy_sync target device '{}' does not match existing policy device '{}'",
                    policy.device_id, existing.device_id
                ),
                json!({
                    "expected_device_id": existing.device_id,
                    "policy_device_id": policy.device_id,
                    "current_revision": existing.revision,
                }),
            ));
        }
        if revision < existing.revision {
            return Err(invalid_arguments_with_details(
                &format!(
                    "stale policy revision {revision} rejected; current revision is {}",
                    existing.revision
                ),
                json!({
                    "rejected_revision": revision,
                    "current_revision": existing.revision,
                }),
            ));
        }
        if revision == existing.revision {
            if policies_structurally_equal(existing, policy) {
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                return Ok(Some(json!({
                    "deviceId": existing.device_id,
                    "revision": existing.revision,
                    "applied": true,
                    "idempotent": true,
                    "appliedAtMs": now_ms,
                    "status": self.device_status(),
                    "capabilities": self.device_capabilities(
                        Some(&existing.owner_principal_id),
                        Some(&existing.device_id),
                    ),
                })));
            }
            return Err(invalid_arguments_with_details(
                &format!("conflicting policy payload for current revision {revision} rejected"),
                json!({
                    "rejected_revision": revision,
                    "current_revision": existing.revision,
                }),
            ));
        }
        Ok(None)
    }

    fn record_policy_sync_audit(&self, device_id: &str, updated_by: &str, revision: u64) {
        let Some(audit_store) = &self.audit_store else {
            return;
        };
        let synth_invocation = InvocationEnvelope {
            protocol_version: "1.0".into(),
            request_id: Uuid::new_v4(),
            device_id: Some(device_id.to_owned()),
            principal_id: Some(updated_by.to_owned()),
            job_id: None,
            capability: "policy.sync".into(),
            arguments: json!({ "revision": revision }),
            actor: Actor {
                id: updated_by.to_owned(),
                kind: ActorKind::Human,
            },
            session_id: None,
            response_mode: ResponseMode::Compact,
            idempotency_key: None,
            preconditions: vec![],
            expectations: vec![],
        };
        let synth_result = ResultEnvelope {
            protocol_version: "1.0".into(),
            request_id: synth_invocation.request_id,
            status: ResultStatus::Success,
            data: Some(json!({ "revision": revision, "applied": true })),
            delta: None,
            error: None,
            verification: VerificationStatus::Verified,
            continuation: None,
            policy: None,
            timing: Timing { duration_ms: 0 },
        };
        let _ = audit_store.append(&synth_invocation, &synth_result);
    }

    /// FAM-05: operator grants are not independently enforceable on
    /// legacy-profile runtimes (enforcement resolves to the bound
    /// owner), so reject them explicitly instead of widening the
    /// operator to owner authority.
    fn legacy_operator_denial(&self, invocation: &InvocationEnvelope) -> Option<ResultEnvelope> {
        if let (Some(bound), Some(remote)) = (&self.bound_principal_id, &invocation.principal_id)
            && remote != bound
        {
            let operator_attempt = self
                .policy
                .synchronized_policy()
                .and_then(|sync| {
                    sync.resolve_principal(Some(remote.as_str()))
                        .map(|pset| pset.role)
                })
                .is_some_and(|role| role == tether_core::PrincipalRole::Operator);
            if operator_attempt {
                return Some(ResultEnvelope {
                    protocol_version: invocation.protocol_version.clone(),
                    request_id: invocation.request_id,
                    status: ResultStatus::Error,
                    data: None,
                    delta: None,
                    error: Some(CapabilityError {
                        code: ErrorCode::PermissionDenied,
                        message: format!(
                            "operator identity '{remote}' is not supported on a legacy-profile runtime bound to '{bound}'; operator grants require a runtime without a local principal profile"
                        ),
                        recovery_hint: Some(
                            "Run this device without --principal-profile to enforce operator grants, or use the bound owner identity.".into(),
                        ),
                        details: json!({
                            "denial_kind": "operator_on_legacy_runtime",
                            "principal_id": remote,
                        }),
                    }),
                    verification: VerificationStatus::Failed,
                    continuation: None,
                    policy: None,
                    timing: Timing { duration_ms: 0 },
                });
            }
        }
        None
    }

    /// Execution with an explicit transport context for evidence. The
    /// context only feeds the evidence record (transport, generation,
    /// route); dispatch, policy, and results are otherwise identical for
    /// every transport. Callers that own the connection lifecycle pass
    /// their context here; absent fields are recorded as explicit
    /// observation gaps instead of guessed.
    #[allow(
        clippy::too_many_lines,
        reason = "Keep authorization, idempotency, dispatch and evidence ordering together"
    )]
    pub async fn execute_with_context(
        &self,
        mut invocation: InvocationEnvelope,
        context: &EvidenceContext,
    ) -> ResultEnvelope {
        // AUTHORIZATION ACCEPTANCE FIX: local profile is a ceiling,
        // not a manufacturer of authority. For relay ingress the
        // authenticated remote principal is authoritative; missing,
        // mismatched, or unauthorized principals are denied before dispatch.
        // Local-only (stdio) without a remote principal may default to bound
        // to preserve legitimate local execution semantics.
        if self.is_relay {
            if invocation.principal_id.is_none() {
                return ResultEnvelope {
                    protocol_version: invocation.protocol_version.clone(),
                    request_id: invocation.request_id,
                    status: ResultStatus::Error,
                    data: None,
                    delta: None,
                    error: Some(CapabilityError {
                        code: ErrorCode::PermissionDenied,
                        message: "missing authenticated principal for relay invocation".into(),
                        recovery_hint: Some(
                            "Authenticate via the relay with a paired identity.".into(),
                        ),
                        details: json!({"denial_kind":"missing_principal"}),
                    }),
                    verification: VerificationStatus::Failed,
                    continuation: None,
                    policy: None,
                    timing: Timing { duration_ms: 0 },
                };
            }
            if let Some(bound) = &self.bound_principal_id
                && invocation.principal_id.as_deref() != Some(bound.as_str())
            {
                // Any mismatch against local ceiling is denied before dispatch.
                // Operator attempts retain the specific operator_on_legacy_runtime
                // signal when applicable for actionable recovery hints.
                if let Some(denial) = self.legacy_operator_denial(&invocation) {
                    return denial;
                }
                return ResultEnvelope {
                    protocol_version: invocation.protocol_version.clone(),
                    request_id: invocation.request_id,
                    status: ResultStatus::Error,
                    data: None,
                    delta: None,
                    error: Some(CapabilityError {
                        code: ErrorCode::PermissionDenied,
                        message: format!(
                            "authenticated principal '{}' does not match local bound principal '{}'",
                            invocation.principal_id.as_deref().unwrap_or("<none>"),
                            bound
                        ),
                        recovery_hint: Some("Use the bound principal or remove --principal-profile for multi-principal relay use.".into()),
                        details: json!({"denial_kind":"principal_mismatch","bound_principal":bound,"remote_principal":invocation.principal_id}),
                    }),
                    verification: VerificationStatus::Failed,
                    continuation: None,
                    policy: None,
                    timing: Timing { duration_ms: 0 },
                };
            }
        } else {
            // stdio: preserve legitimate local-only semantics — bound
            // profile is the local identity, incoming spoofed/missing
            // principals are intentionally absorbed (local execution).
            if let Some(denial) = self.legacy_operator_denial(&invocation) {
                return denial;
            }
            if let Some(principal_id) = &self.bound_principal_id {
                invocation.principal_id = Some(principal_id.clone());
            }
        }
        let started = Instant::now();

        // Pre-dispatch authorization: current policy is evaluated before
        // the idempotency cache is consulted, so a revoked or narrowed
        // grant can never be served a stored success from when it existed.
        // Denials are rejections before dispatch: they touch neither the
        // cache nor providers, and are never cached as results.
        let pre_denial = self.router.authorize(&invocation);

        // S5: every mutation executes under an idempotency key. Explicitly
        // supplied keys are preserved untouched; a mutation submitted
        // without one gets a deterministic request-scoped auto key so that
        // retrying the same request replays instead of duplicating. The
        // fill happens before the audit clone so the audit trail carries
        // the effective key (auto keys carry the `unkeyed-` prefix).
        // Denied requests get no auto key: nothing was dispatched, so no
        // key was ever in play.
        let auto_key = pre_denial.is_none()
            && is_mutation_capability(&invocation.capability)
            && invocation.idempotency_key.is_none();
        if auto_key {
            invocation.idempotency_key = Some(auto_idempotency_key(&invocation));
        }

        let audit_invocation = invocation.clone();
        let key_scope = match (
            invocation.idempotency_key.is_some(),
            is_mutation_capability(&invocation.capability),
            auto_key,
        ) {
            (false, _, _) => None,
            (true, false, _) => Some(EvidenceKeyScope::Ignored),
            (true, true, true) => Some(EvidenceKeyScope::Auto),
            (true, true, false) => Some(EvidenceKeyScope::Explicit),
        };
        let (result, dispatch) = if let Some(denial) = pre_denial {
            (denial, EvidenceDispatch::Denied)
        } else if invocation.idempotency_key.is_some()
            && is_mutation_capability(&invocation.capability)
        {
            self.execute_idempotent(invocation, auto_key).await
        } else {
            (
                self.execute_and_track(invocation).await,
                EvidenceDispatch::Direct,
            )
        };

        // Degraded health is attached only to paths that actually executed:
        // replay/conflict/store verdicts describe the store, never the
        // provider, and must not borrow an earlier execution's health.
        let degraded = match dispatch {
            EvidenceDispatch::Executed
            | EvidenceDispatch::Direct
            | EvidenceDispatch::DirectUntracked => {
                self.observed_degraded(&audit_invocation.capability)
            }
            EvidenceDispatch::Replayed
            | EvidenceDispatch::Conflict
            | EvidenceDispatch::Pending
            | EvidenceDispatch::StoreUnavailable
            | EvidenceDispatch::StoreFailure
            | EvidenceDispatch::Denied
            | EvidenceDispatch::UncertainCompletion => None,
        };

        let audit_event_id = if let Some(audit_store) = &self.audit_store {
            match audit_store.append(&audit_invocation, &result) {
                Ok(event_id) => Some(event_id),
                Err(error) => {
                    eprintln!("audit append failed: {}", error.message);
                    None
                }
            }
        } else {
            None
        };
        if let Some(evidence_store) = &self.evidence_store {
            let observation = EvidenceObservation {
                invocation: &audit_invocation,
                result: &result,
                context,
                dispatch,
                key_scope,
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                audit_event_id: audit_event_id.as_deref(),
                degraded,
            };
            if let Err(error) = evidence_store.append(&observation) {
                eprintln!("evidence append failed: {}", error.message);
            }
        }
        result
    }

    fn observed_degraded(&self, capability: &str) -> Option<DegradedObservation> {
        let namespace = capability.split_once('.').map(|(namespace, _)| namespace)?;
        let tracked = self.health.get(namespace)?;
        if tracked.state == CapabilityState::Ready {
            return None;
        }
        let state = match tracked.state {
            CapabilityState::Ready => "ready",
            CapabilityState::Degraded => "degraded",
            CapabilityState::Disconnected => "disconnected",
            CapabilityState::Unauthorized => "unauthorized",
            CapabilityState::Recovering => "recovering",
        }
        .to_owned();
        Some(DegradedObservation {
            state,
            reason: tracked.reason,
        })
    }

    /// Router-level execution with health tracking. Outcomes are
    /// recorded from the provider result itself, never from idempotency
    /// replay/conflict/store verdicts (those describe the store, not the
    /// provider's health).
    async fn execute_and_track(&self, invocation: InvocationEnvelope) -> ResultEnvelope {
        let capability = invocation.capability.clone();
        let result = self.router.execute(invocation).await;
        self.health.record_outcome(&capability, &result);
        result
    }

    async fn execute_idempotent(
        &self,
        invocation: InvocationEnvelope,
        auto_key: bool,
    ) -> (ResultEnvelope, EvidenceDispatch) {
        let Some(store) = &self.idempotency_store else {
            // Without a state directory there is no durable store. An
            // explicitly supplied key promises durable deduplication that
            // cannot be honored, so fail truthfully; an auto key is
            // best-effort request dedupe, so execute directly to preserve
            // pre-S5 behavior for stateless operation.
            if auto_key {
                let result = self.execute_and_track(invocation).await;
                return (result, EvidenceDispatch::DirectUntracked);
            }
            return (
                unavailable_result(&invocation),
                EvidenceDispatch::StoreUnavailable,
            );
        };
        let guard = store.lock().await;

        match guard.lookup(&invocation) {
            Ok(IdempotencyLookup::Replay(result)) => (*result, EvidenceDispatch::Replayed),
            Ok(IdempotencyLookup::Conflict) => {
                (conflict_result(&invocation), EvidenceDispatch::Conflict)
            }
            Ok(IdempotencyLookup::Pending) => {
                (pending_result(&invocation), EvidenceDispatch::Pending)
            }
            Ok(IdempotencyLookup::Miss) => {
                if let Err(error) = guard.reserve(&invocation, auto_key) {
                    return (
                        store_failure_result(&invocation, error),
                        EvidenceDispatch::StoreFailure,
                    );
                }

                let result = self.execute_and_track(invocation.clone()).await;
                if let Err(error) = guard.complete(&invocation, &result, auto_key) {
                    // The mutation already executed: a lost completion
                    // record is an uncertain outcome, never a rejection.
                    // The pending reservation stands, so a retry reports
                    // uncertain rather than duplicating or replaying.
                    return (
                        uncertain_completion_result(&invocation, &error),
                        EvidenceDispatch::UncertainCompletion,
                    );
                }
                (result, EvidenceDispatch::Executed)
            }
            Err(error) => (
                store_failure_result(&invocation, error),
                EvidenceDispatch::StoreFailure,
            ),
        }
    }
}

fn policies_structurally_equal(
    left: &SynchronizedDevicePolicy,
    right: &SynchronizedDevicePolicy,
) -> bool {
    left.device_id == right.device_id
        && left.owner_account_id == right.owner_account_id
        && left.owner_principal_id == right.owner_principal_id
        && left.revision == right.revision
        && left.emergency_lockdown == right.emergency_lockdown
        && left.owner_policy == right.owner_policy
        && left.operator_policies == right.operator_policies
}

pub(crate) fn inspect_persisted_policy(
    state_dir: &Path,
    expected_device_id: Option<&str>,
) -> Result<u64, CapabilityError> {
    Ok(load_persisted_policy(state_dir, expected_device_id)?.map_or(0, |policy| policy.revision))
}

fn load_persisted_policy(
    state_dir: &Path,
    expected_device_id: Option<&str>,
) -> Result<Option<SynchronizedDevicePolicy>, CapabilityError> {
    let path = state_dir.join("policy").join("synchronized-policy.json");
    let raw = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(CapabilityError {
                code: ErrorCode::ProviderFailure,
                message: format!(
                    "failed to read persisted synchronized policy {}: {error}",
                    path.display()
                ),
                recovery_hint: Some(
                    "Repair or remove the unreadable persisted policy file after re-authenticating this device."
                        .to_owned(),
                ),
                details: json!({}),
            });
        }
    };
    let parsed = serde_json::from_str::<SynchronizedDevicePolicy>(&raw).map_err(|error| {
        CapabilityError {
            code: ErrorCode::ProviderFailure,
            message: format!(
                "corrupt persisted synchronized policy {}: {error}",
                path.display()
            ),
            recovery_hint: Some(
                "Remove the corrupt policy state file only after verifying expected permissions in the Control Portal."
                    .to_owned(),
            ),
            details: json!({}),
        }
    })?;
    if let Err(message) = parsed.validate_invariants() {
        return Err(CapabilityError {
            code: ErrorCode::ProviderFailure,
            message: format!(
                "invalid persisted synchronized policy {}: {message}",
                path.display()
            ),
            recovery_hint: None,
            details: json!({}),
        });
    }
    if let Some(expected) = expected_device_id
        && parsed.device_id != expected
    {
        return Err(CapabilityError {
            code: ErrorCode::ProviderFailure,
            message: format!(
                "persisted synchronized policy {} targets device '{}' instead of bound device '{expected}'",
                path.display(),
                parsed.device_id
            ),
            recovery_hint: None,
            details: json!({}),
        });
    }
    Ok(Some(parsed))
}

fn persist_synchronized_policy(
    state_dir: &Path,
    policy: &SynchronizedDevicePolicy,
) -> Result<(), CapabilityError> {
    use std::io::Write as _;

    let policy_dir = state_dir.join("policy");
    fs::create_dir_all(&policy_dir).map_err(|error| CapabilityError {
        code: ErrorCode::ProviderFailure,
        message: format!("failed to create policy state directory: {error}"),
        recovery_hint: None,
        details: json!({}),
    })?;
    let target = policy_dir.join("synchronized-policy.json");
    let temp_path = policy_dir.join(format!("synchronized-policy.json.tmp-{}", Uuid::new_v4()));
    let bytes = serde_json::to_vec_pretty(policy).map_err(|error| CapabilityError {
        code: ErrorCode::ProviderFailure,
        message: format!("failed to serialize synchronized policy: {error}"),
        recovery_hint: None,
        details: json!({}),
    })?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|error| CapabilityError {
            code: ErrorCode::ProviderFailure,
            message: format!("failed to open temporary policy file: {error}"),
            recovery_hint: None,
            details: json!({}),
        })?;
    if let Err(error) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&temp_path);
        return Err(CapabilityError {
            code: ErrorCode::ProviderFailure,
            message: format!("failed to flush synchronized policy: {error}"),
            recovery_hint: None,
            details: json!({}),
        });
    }
    drop(file);
    if let Err(error) =
        rename_with_transient_retry(&[10, 20, 40, 80, 120], || fs::rename(&temp_path, &target))
    {
        let _ = fs::remove_file(&temp_path);
        return Err(CapabilityError {
            code: ErrorCode::ProviderFailure,
            message: format!("failed to commit synchronized policy: {error}"),
            recovery_hint: None,
            details: json!({}),
        });
    }
    Ok(())
}

#[cfg(windows)]
fn is_transient_windows_os_error(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

#[cfg(not(windows))]
fn is_transient_windows_os_error(_error: &std::io::Error) -> bool {
    false
}

fn is_transient_rename_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied || is_transient_windows_os_error(error)
}

fn rename_with_transient_retry<F>(delays_ms: &[u64], mut rename_fn: F) -> std::io::Result<()>
where
    F: FnMut() -> std::io::Result<()>,
{
    let mut attempt = 0usize;
    loop {
        match rename_fn() {
            Ok(()) => return Ok(()),
            Err(error) if is_transient_rename_error(&error) && attempt < delays_ms.len() => {
                std::thread::sleep(std::time::Duration::from_millis(delays_ms[attempt]));
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(windows)]
fn default_desktop_initializer(
    ownership: &Arc<TrustedOwnershipRegistry>,
) -> Result<Arc<DesktopProvider>, CapabilityError> {
    let provider = DesktopProvider::with_services(
        Arc::new(WindowsUiaBackend::new()?),
        Arc::clone(ownership),
        Arc::new(PrivateClipboard::new()),
        Arc::new(WindowsHumanActivityMonitor),
        Arc::new(ForegroundLeaseStore::new()),
        Arc::new(WindowsPhysicalDesktopExecutor),
    );
    Ok(Arc::new(provider))
}

#[cfg(not(windows))]
fn default_desktop_initializer(
    _ownership: &Arc<TrustedOwnershipRegistry>,
) -> Result<Arc<DesktopProvider>, CapabilityError> {
    Err(CapabilityError {
        code: ErrorCode::CapabilityUnavailable,
        message: "Windows UIA desktop provider requires a Windows host".into(),
        recovery_hint: Some(
            "Desktop UIA operations require a Windows host with the desktop provider active."
                .into(),
        ),
        details: serde_json::json!({}),
    })
}

struct DesktopCapabilityState {
    operations: Option<Vec<String>>,
    unavailable_reason: Option<String>,
}

struct DesktopComponents {
    provider: Arc<dyn CapabilityProvider>,
    capability: DesktopCapabilityState,
}

fn build_desktop_components<F>(
    ownership: &Arc<TrustedOwnershipRegistry>,
    build_desktop: F,
) -> DesktopComponents
where
    F: FnOnce(&Arc<TrustedOwnershipRegistry>) -> Result<Arc<DesktopProvider>, CapabilityError>,
{
    match build_desktop(ownership) {
        Ok(provider) => DesktopComponents {
            provider,
            capability: DesktopCapabilityState {
                operations: Some(
                    DesktopProvider::operations()
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                ),
                unavailable_reason: None,
            },
        },
        Err(error) => {
            #[cfg(windows)]
            eprintln!(
                "desktop UI Automation unavailable ({}); continuing without desktop provider",
                error.message
            );
            let reason = error.message;
            DesktopComponents {
                provider: Arc::new(UnavailableProvider::with_reason(
                    "desktop",
                    Some(reason.clone()),
                    error.recovery_hint,
                )),
                capability: DesktopCapabilityState {
                    operations: None,
                    unavailable_reason: Some(reason),
                },
            }
        }
    }
}

struct DeviceProvider {
    started: Instant,
    policy: Arc<LocalPolicyBroker>,
    job_available: bool,
    audit_available: bool,
    browser_provider: Option<Arc<BrowserProvider>>,
    desktop: DesktopCapabilityState,
    health: Arc<CapabilityHealthTracker>,
    /// Historical construction evidence for external providers not yet re-observed.
    boot_observed_at_ms: u64,
}

impl DeviceProvider {
    fn new(
        policy: Arc<LocalPolicyBroker>,
        job_available: bool,
        audit_available: bool,
        browser_provider: Option<Arc<BrowserProvider>>,
        desktop: DesktopCapabilityState,
        health: Arc<CapabilityHealthTracker>,
    ) -> Self {
        Self {
            started: Instant::now(),
            policy,
            job_available,
            audit_available,
            browser_provider,
            desktop,
            health,
            boot_observed_at_ms: now_millis(),
        }
    }

    fn status(&self) -> Value {
        json!({
            "agent_version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "uptime_ms": u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "policy_mode": "background_only",
        })
    }

    fn capabilities_for(&self, principal_id: Option<&str>, device_id: Option<&str>) -> Value {
        let providers = self.provider_entries_for(principal_id, device_id);
        let tool_families = self.tool_families_summary(&providers, principal_id, device_id);

        json!({
            "providers": providers,
            "tool_families": Value::Object(tool_families),
            "effective_permissions": self.policy.effective_permissions_summary(principal_id),
            // Filesystem Access Manager: device-reported boundary so the
            // dashboard can distinguish requested rules from what this
            // device can actually enforce within its launch ceiling.
            // Older agents omit this key; the relay treats its absence as
            // "filesystem rules unsupported" and never presents stored
            // grants as acknowledged enforcement.
            "filesystem": self.policy.filesystem_boundary_summary(principal_id),
        })
    }

    fn provider_entries_for(
        &self,
        principal_id: Option<&str>,
        device_id: Option<&str>,
    ) -> Vec<Value> {
        const FS_OPS: &[&str] = &[
            "read",
            "read_many",
            "list",
            "info",
            "write",
            "append",
            "mkdir",
            "move",
            "patch",
        ];
        const PROC_OPS: &[&str] = &[
            "run",
            "read",
            "input",
            "list_sessions",
            "list_system",
            "terminate",
        ];
        const JOB_OPS: &[&str] = &[
            "create",
            "get",
            "list",
            "checkpoint",
            "acquire_lease",
            "release_lease",
        ];
        let (browser_available, browser_unavailable_reason, browser_ops) =
            if let Some(browser) = &self.browser_provider {
                let report = browser.current_capability_report();
                (
                    report.available,
                    report.unavailable_reason,
                    report.operations,
                )
            } else {
                (
                    false,
                    Some("browser bridge is not configured or connected".to_owned()),
                    Vec::new(),
                )
            };
        vec![
            self.provider_entry(
                "device",
                true,
                None,
                &["status", "capabilities"],
                principal_id,
                device_id,
            ),
            self.provider_entry("filesystem", true, None, FS_OPS, principal_id, device_id),
            self.provider_entry(
                "search",
                true,
                None,
                &["start", "read", "stop", "list"],
                principal_id,
                device_id,
            ),
            self.provider_entry("process", true, None, PROC_OPS, principal_id, device_id),
            self.provider_entry("batch", true, None, &["execute"], principal_id, device_id),
            self.provider_entry(
                "job",
                self.job_available,
                (!self.job_available).then_some("durable job provider requires --state-dir"),
                if self.job_available { JOB_OPS } else { &[] },
                principal_id,
                device_id,
            ),
            self.provider_entry(
                "audit",
                self.audit_available,
                (!self.audit_available).then_some("audit store requires --state-dir"),
                if self.audit_available { &["read"] } else { &[] },
                principal_id,
                device_id,
            ),
            self.dynamic_provider_entry(
                "browser",
                browser_available,
                browser_unavailable_reason.as_deref(),
                &browser_ops,
                principal_id,
                device_id,
            ),
            self.desktop_provider_entry(principal_id, device_id),
        ]
    }

    fn desktop_provider_entry(&self, principal_id: Option<&str>, device_id: Option<&str>) -> Value {
        let available = self.desktop.operations.is_some();
        let unavailable_reason = (!available).then(|| {
            self.desktop
                .unavailable_reason
                .as_deref()
                .unwrap_or("desktop provider is unavailable")
        });
        self.dynamic_provider_entry(
            "desktop",
            available,
            unavailable_reason,
            self.desktop.operations.as_deref().unwrap_or(&[]),
            principal_id,
            device_id,
        )
    }

    fn tool_families_summary(
        &self,
        providers: &[Value],
        principal_id: Option<&str>,
        device_id: Option<&str>,
    ) -> serde_json::Map<String, Value> {
        let mut tool_families = serde_json::Map::new();
        for family in ToolFamily::ALL {
            let family_name = family.as_str();
            let matching: Vec<&Value> = providers
                .iter()
                .filter(|p| p["tool_family"].as_str() == Some(family_name))
                .collect();
            let available = matching
                .iter()
                .any(|p| p["available"].as_bool() == Some(true));
            let unavailable_reason = if available {
                Value::Null
            } else {
                matching
                    .iter()
                    .find_map(|p| p["unavailable_reason"].as_str())
                    .map_or(Value::Null, |s| Value::String(s.to_owned()))
            };
            let mut available_ops = Vec::new();
            let mut granted_ops = Vec::new();
            let mut denied_ops = Vec::new();
            for p in &matching {
                let ns = p["namespace"].as_str().unwrap_or_default();
                collect_prefixed_ops(&p["available_operations"], ns, &mut available_ops);
                collect_prefixed_ops(&p["granted_operations"], ns, &mut granted_ops);
                collect_prefixed_ops(&p["denied_operations"], ns, &mut denied_ops);
            }
            let family_probe = match family {
                ToolFamily::Device => "device.status",
                ToolFamily::Files => "filesystem.read",
                ToolFamily::Process => "process.run",
                ToolFamily::Browser => "browser.status",
                ToolFamily::Desktop => "desktop.snapshot",
                ToolFamily::Batch => "batch.execute",
            };
            let granted = !granted_ops.is_empty()
                || self
                    .policy
                    .is_capability_granted(principal_id, device_id, family_probe);
            tool_families.insert(
                family_name.to_owned(),
                json!({
                    "family": family_name,
                    "available": available,
                    "unavailable_reason": unavailable_reason,
                    "granted": granted,
                    "available_operations": available_ops,
                    "granted_operations": granted_ops,
                    "denied_operations": denied_ops,
                }),
            );
        }
        tool_families
    }

    fn provider_entry(
        &self,
        namespace: &str,
        available: bool,
        unavailable_reason: Option<&str>,
        supported: &[&str],
        principal_id: Option<&str>,
        device_id: Option<&str>,
    ) -> Value {
        let supported_strings: Vec<String> = supported.iter().map(|s| (*s).to_owned()).collect();
        self.dynamic_provider_entry(
            namespace,
            available,
            unavailable_reason,
            &supported_strings,
            principal_id,
            device_id,
        )
    }

    fn dynamic_provider_entry(
        &self,
        namespace: &str,
        available: bool,
        unavailable_reason: Option<&str>,
        supported: &[String],
        principal_id: Option<&str>,
        device_id: Option<&str>,
    ) -> Value {
        let available_operations: Vec<String> = if available {
            supported.to_vec()
        } else {
            Vec::new()
        };
        let mut granted_operations = Vec::new();
        let mut denied_operations = Vec::new();
        for op in &available_operations {
            let cap = format!("{namespace}.{op}");
            if self
                .policy
                .is_capability_granted(principal_id, device_id, &cap)
            {
                granted_operations.push(op.clone());
            } else {
                denied_operations.push(op.clone());
            }
        }
        let tool_family = tool_family_for_capability(namespace).map(ToolFamily::as_str);
        let (state, observed_at_ms, reason) = self.resolve_readiness(
            namespace,
            available,
            unavailable_reason,
            &available_operations,
            &granted_operations,
        );

        json!({
            "namespace": namespace,
            "tool_family": tool_family,
            "available": available,
            "unavailable_reason": unavailable_reason,
            "available_operations": available_operations,
            "granted_operations": granted_operations,
            "denied_operations": denied_operations,
            "operations": granted_operations,
            "state": state,
            "observed_at": observed_at_ms,
            "reason": reason,
        })
    }

    /// S3 readiness verdict for one provider entry, layered onto the
    /// policy-driven report without changing its shape. Absence and
    /// denial are decided structurally (never from stale tracking);
    /// everything else reports the live tracker, defaulting to ready
    /// for in-process namespaces (construction is the existence proof)
    /// and to recovering for browser/desktop until a probe or execution
    /// verifies them. Current structural checks are fresh observations;
    /// external probe and execution verdicts keep their actual timestamps.
    /// Live browser re-probe on every capabilities read (S3): the
    /// RPC path never trusts a stale handshake verdict. Records into
    /// the shared tracker; the relay path refreshes the same tracker
    /// through `AgentRuntime::refresh_browser_availability`.
    async fn refresh_browser_probe(&self) {
        let Some(browser) = &self.browser_provider else {
            return;
        };
        match browser.probe_with_report().await {
            Ok(report) => match report.degraded_reason {
                None => self.health.record_probe("browser", ProbeSignal::Ready),
                Some(_) => self.health.record_probe(
                    "browser",
                    ProbeSignal::Degraded {
                        reason: "browser bridge reports unavailable",
                    },
                ),
            },
            Err(error) => match error.code {
                ErrorCode::Disconnected => {
                    self.health.record_probe(
                        "browser",
                        ProbeSignal::HardFail {
                            code: ErrorCode::Disconnected,
                        },
                    );
                }
                code => {
                    self.health
                        .record_probe("browser", ProbeSignal::SoftFail { code });
                }
            },
        }
    }

    fn resolve_readiness(
        &self,
        namespace: &str,
        available: bool,
        unavailable_reason: Option<&str>,
        available_operations: &[String],
        granted_operations: &[String],
    ) -> (CapabilityState, u64, Option<String>) {
        if !available_operations.is_empty() && granted_operations.is_empty() {
            return (
                CapabilityState::Unauthorized,
                now_millis(),
                Some(format!(
                    "{namespace}.* is not granted for the active principal"
                )),
            );
        }
        // Browser next: the live probe runs before every read (RPC path)
        // or every telemetry tick (relay path), so a tracked verdict is
        // fresh and wins over the structural flag. This is what
        // distinguishes reachable-but-standby (degraded) from unreachable
        // (disconnected) and unconfigured (disconnected, never probed).
        if namespace == "browser"
            && let Some(tracked) = self.health.get(namespace)
        {
            return (tracked.state, tracked.observed_at_ms, tracked.reason);
        }
        if !available {
            return (
                CapabilityState::Disconnected,
                if namespace == "desktop"
                    || (namespace == "browser" && self.browser_provider.is_some())
                {
                    self.boot_observed_at_ms
                } else {
                    now_millis()
                },
                Some(
                    unavailable_reason
                        .unwrap_or("provider is not available")
                        .to_owned(),
                ),
            );
        }
        if let Some(tracked) = self.health.get(namespace) {
            // Registered in-process providers are structurally observable now.
            // Never renew a failure or an external success without new evidence.
            let observed_at = if tracked.state == CapabilityState::Ready
                && !matches!(namespace, "browser" | "desktop")
            {
                now_millis()
            } else {
                tracked.observed_at_ms
            };
            return (tracked.state, observed_at, tracked.reason);
        }
        if matches!(namespace, "browser" | "desktop") {
            return (
                CapabilityState::Recovering,
                now_millis(),
                Some(format!("{namespace} not yet verified")),
            );
        }
        (CapabilityState::Ready, now_millis(), None)
    }
}

#[async_trait]
impl CapabilityProvider for DeviceProvider {
    fn namespace(&self) -> &'static str {
        "device"
    }

    async fn execute(
        &self,
        invocation: &InvocationEnvelope,
    ) -> Result<ProviderResult, CapabilityError> {
        let operation = invocation
            .capability
            .strip_prefix("device.")
            .ok_or_else(|| invalid_arguments("capability must use the device namespace"))?;

        let data = match operation {
            "status" => self.status(),
            "capabilities" => {
                self.refresh_browser_probe().await;
                self.capabilities_for(
                    invocation.principal_id.as_deref(),
                    invocation.device_id.as_deref(),
                )
            }
            _ => {
                return Err(CapabilityError {
                    code: ErrorCode::CapabilityUnavailable,
                    message: format!("device operation is unavailable: {operation}"),
                    recovery_hint: None,
                    details: json!({ "operation": operation }),
                });
            }
        };

        Ok(ProviderResult {
            data,
            delta: None,
            verification: VerificationStatus::NotApplicable,
        })
    }
}

struct UnavailableProvider {
    namespace: &'static str,
    reason: Option<String>,
    recovery_hint: Option<String>,
}

impl UnavailableProvider {
    const fn new(namespace: &'static str) -> Self {
        Self {
            namespace,
            reason: None,
            recovery_hint: None,
        }
    }

    const fn with_reason(
        namespace: &'static str,
        reason: Option<String>,
        recovery_hint: Option<String>,
    ) -> Self {
        Self {
            namespace,
            reason,
            recovery_hint,
        }
    }
}

#[async_trait]
impl CapabilityProvider for UnavailableProvider {
    fn namespace(&self) -> &'static str {
        self.namespace
    }

    async fn execute(
        &self,
        invocation: &InvocationEnvelope,
    ) -> Result<ProviderResult, CapabilityError> {
        let recovery_hint = self.recovery_hint.clone().or_else(|| match self.namespace {
            "browser" => Some(
                "Ensure the Tetherplane browser bridge or extension host is running on this device."
                    .to_owned(),
            ),
            "desktop" => Some(
                "Desktop UIA operations require an active interactive desktop session with the desktop provider active."
                    .to_owned(),
            ),
            _ => None,
        });
        let message = self.reason.as_deref().map_or_else(
            || format!("{} provider is not installed", self.namespace),
            |reason| format!("{} provider is unavailable: {reason}", self.namespace),
        );
        Err(CapabilityError {
            code: ErrorCode::CapabilityUnavailable,
            message,
            recovery_hint,
            details: json!({
                "namespace": self.namespace,
                "capability": invocation.capability,
                "available": false,
                "unavailable_reason": self.reason,
            }),
        })
    }
}

fn collect_prefixed_ops(list: &Value, namespace: &str, out: &mut Vec<String>) {
    if let Some(arr) = list.as_array() {
        for op in arr.iter().filter_map(Value::as_str) {
            out.push(format!("{namespace}.{op}"));
        }
    }
}

fn invalid_arguments(message: &str) -> CapabilityError {
    invalid_arguments_with_details(message, serde_json::json!({}))
}

fn invalid_arguments_with_details(message: &str, details: Value) -> CapabilityError {
    CapabilityError {
        code: ErrorCode::InvalidArguments,
        message: message.to_owned(),
        recovery_hint: None,
        details,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::PathBuf;
    use tether_core::{
        Actor, ActorKind, InvocationEnvelope, ResponseMode, ResultStatus, SynchronizedDevicePolicy,
        Timing, ToolFamily, VerificationStatus,
    };
    use uuid::Uuid;

    struct TempStateDir(PathBuf);

    impl TempStateDir {
        fn create() -> Self {
            let dir = std::env::temp_dir().join(format!("tether-runtime-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempStateDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn owner_device_status_invocation(device_id: &str) -> InvocationEnvelope {
        platform_echo_invocation(device_id)
    }

    #[tokio::test]
    async fn stale_or_conflicting_policy_revisions_are_rejected_and_cannot_restore_revoked_access()
    {
        let state = TempStateDir::create();
        let runtime = AgentRuntime::new(vec![state.0.clone()], None, Some(&state.0), None).unwrap();

        let rev1_universal =
            SynchronizedDevicePolicy::universal_for_owner("Leno", "account-a", "human:account-a");
        runtime
            .apply_synchronized_policy(rev1_universal.clone())
            .expect("initial rev 1 policy applies");
        assert_eq!(runtime.applied_policy_revision(), 1);

        let mut rev2_revoked = rev1_universal.clone();
        rev2_revoked.revision = 2;
        rev2_revoked
            .owner_policy
            .allowed_families
            .remove(&ToolFamily::Process);
        rev2_revoked
            .owner_policy
            .denied_families
            .insert(ToolFamily::Process);
        rev2_revoked.owner_policy.universal_permissions = false;
        runtime
            .apply_synchronized_policy(rev2_revoked.clone())
            .expect("rev 2 revocation applies");
        assert_eq!(runtime.applied_policy_revision(), 2);

        // Stale rev 1 universal policy MUST be rejected and must NOT restore process family access
        let stale_err = runtime
            .apply_synchronized_policy(rev1_universal.clone())
            .expect_err("stale revision 1 policy_sync must be rejected");
        assert!(
            stale_err.message.to_ascii_lowercase().contains("revision"),
            "expected revision error, got: {}",
            stale_err.message
        );
        assert_eq!(runtime.applied_policy_revision(), 2);

        // Conflicting same-revision (rev 2 with restored universal permissions) MUST also be rejected
        let mut conflicting_rev2 = rev1_universal;
        conflicting_rev2.revision = 2;
        assert!(
            runtime.apply_synchronized_policy(conflicting_rev2).is_err(),
            "conflicting policy at current revision 2 must be rejected"
        );
        assert_eq!(runtime.applied_policy_revision(), 2);

        // Identical rev 2 push should be idempotent
        runtime
            .apply_synchronized_policy(rev2_revoked)
            .expect("idempotent identical rev 2 re-delivery should succeed");

        // Invoking revoked process family remains denied
        let result = runtime
            .execute_with_context(
                owner_device_status_invocation("Leno"),
                &EvidenceContext::unspecified(),
            )
            .await;
        assert_eq!(result.status, ResultStatus::Error);
        assert_eq!(
            result.error.unwrap().code,
            tether_core::ErrorCode::PermissionDenied
        );

        // Restarting from state_dir preserves rev 2 and continues rejecting rev 1
        let restarted =
            AgentRuntime::new(vec![state.0.clone()], None, Some(&state.0), None).unwrap();
        assert_eq!(restarted.applied_policy_revision(), 2);
        let zero_rev = {
            let mut p = SynchronizedDevicePolicy::universal_for_owner(
                "Leno",
                "account-a",
                "human:account-a",
            );
            p.revision = 0;
            p
        };
        assert!(restarted.apply_synchronized_policy(zero_rev).is_err());
    }

    #[tokio::test]
    async fn device_capabilities_reflect_live_browser_standby_and_recovery() {
        use std::sync::Arc;
        use std::time::Duration;
        use tether_browser_provider::{BrowserBridgeConfig, BrowserProvider};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = reservation.local_addr().unwrap();
        drop(reservation);

        let browser = Arc::new(
            BrowserProvider::new_reconnectable(BrowserBridgeConfig {
                address: address.to_string(),
                token: None,
                timeout_ms: 250,
            })
            .unwrap(),
        );
        let state = TempStateDir::create();
        let runtime =
            AgentRuntime::new(vec![state.0.clone()], None, Some(&state.0), Some(browser)).unwrap();

        let standby_caps = runtime.device_capabilities(None, Some("Leno"));
        let standby_browser_family = &standby_caps["tool_families"]["browser"];
        assert_eq!(standby_browser_family["available"], false);
        assert_eq!(standby_browser_family["available_operations"], json!([]));

        let listener = TcpListener::bind(address).await.unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let req: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let resp = json!({
                "request_id": req["request_id"],
                "status": "success",
                "data": {
                    "available": true,
                    "mode": "background_only",
                    "capabilities": { "backend": "extension", "connected": true, "status": "ready", "operations": ["status", "pages"] }
                },
                "verification": "not_applicable"
            });
            write
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();
        });

        let changed = tokio::time::timeout(
            Duration::from_secs(2),
            runtime.refresh_browser_availability(),
        )
        .await
        .unwrap();
        assert!(changed);
        server.await.unwrap();

        let live_caps = runtime.device_capabilities(None, Some("Leno"));
        let live_browser_family = &live_caps["tool_families"]["browser"];
        assert_eq!(live_browser_family["available"], true);
        let ops = live_browser_family["available_operations"]
            .as_array()
            .expect("available_operations array");
        assert!(ops.contains(&json!("browser.status")));
        assert!(ops.contains(&json!("browser.pages")));
        assert_eq!(
            ops.len(),
            2,
            "a ready bridge must not imply every RPC operation"
        );
    }

    fn platform_echo_invocation(device_id: &str) -> InvocationEnvelope {
        #[cfg(windows)]
        let arguments = json!({ "program": "cmd.exe", "args": ["/C", "echo ok"] });
        #[cfg(not(windows))]
        let arguments = json!({ "program": "/bin/sh", "args": ["-c", "echo ok"] });

        InvocationEnvelope {
            protocol_version: "1.0".into(),
            request_id: Uuid::new_v4(),
            device_id: Some(device_id.into()),
            principal_id: Some("human:account-a".into()),
            job_id: None,
            capability: "process.run".into(),
            arguments,
            actor: Actor {
                id: "owner".into(),
                kind: ActorKind::Human,
            },
            session_id: None,
            response_mode: ResponseMode::Compact,
            idempotency_key: None,
            preconditions: vec![],
            expectations: vec![],
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn unavailable_desktop_provider_does_not_block_runtime_capabilities_or_policy_sync() {
        use std::sync::Arc;
        use std::time::Duration;
        use tether_browser_provider::{BrowserBridgeConfig, BrowserProvider};
        use tether_core::{CapabilityError, ErrorCode};
        use tokio::net::TcpListener;

        let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = reservation.local_addr().unwrap();
        drop(reservation);

        let browser = Arc::new(
            BrowserProvider::new_reconnectable(BrowserBridgeConfig {
                address: address.to_string(),
                token: None,
                timeout_ms: 250,
            })
            .unwrap(),
        );
        let state = TempStateDir::create();

        // Simulate headless / unavailable Windows UI Automation failure without aborting runtime startup.
        let runtime = AgentRuntime::new_with_desktop_init(
            vec![state.0.clone()],
            None,
            Some(&state.0),
            Some(browser),
            Some("Leno"),
            |_ownership| {
                Err(CapabilityError {
                    code: ErrorCode::ProviderFailure,
                    message: "Windows UI Automation provider error: Unspecified error".into(),
                    recovery_hint: None,
                    details: json!({}),
                })
            },
        )
        .expect("runtime must still initialize when desktop UI Automation is unavailable");

        // 1. Device status still works
        let status = runtime.device_status();
        assert_eq!(status["policy_mode"], "background_only");

        // 2. Desktop provider & tool_family report exact unavailable state with empty ops and preserved reason
        let expected_reason = "Windows UI Automation provider error: Unspecified error";
        assert_desktop_unavailable_telemetry(
            &runtime.device_capabilities(Some("human:account-a"), Some("Leno")),
            expected_reason,
        );

        // 3. Policy sync applies universal policy (rev 1) and enforces monotonic revisions
        let rev1_universal =
            SynchronizedDevicePolicy::universal_for_owner("Leno", "account-a", "human:account-a");
        runtime
            .apply_synchronized_policy(rev1_universal.clone())
            .expect("rev 1 universal policy should apply without desktop");
        assert_eq!(runtime.applied_policy_revision(), 1);

        // 4. Process execution works under universal permissions
        let proc_ok = runtime
            .execute_with_context(
                platform_echo_invocation("Leno"),
                &EvidenceContext::unspecified(),
            )
            .await;
        assert_eq!(proc_ok.status, ResultStatus::Success);

        // 5. Invoking desktop when allowed by policy returns capability_unavailable preserving the UIA failure
        let mut desktop_invoke = platform_echo_invocation("Leno");
        desktop_invoke.capability = "desktop.snapshot".into();
        desktop_invoke.arguments = json!({});
        let desktop_unavail = runtime
            .execute_with_context(desktop_invoke.clone(), &EvidenceContext::unspecified())
            .await;
        assert_eq!(desktop_unavail.status, ResultStatus::Error);
        let unavail_err = desktop_unavail.error.unwrap();
        assert_eq!(unavail_err.code, ErrorCode::CapabilityUnavailable);
        assert!(
            unavail_err.message.contains(expected_reason),
            "unexpected unavailable message: {}",
            unavail_err.message
        );

        // 6. Browser standby -> live availability recovery still operates without desktop
        let server = spawn_browser_ready_probe_server(TcpListener::bind(address).await.unwrap());
        let changed = tokio::time::timeout(
            Duration::from_secs(2),
            runtime.refresh_browser_availability(),
        )
        .await
        .unwrap();
        assert!(changed);
        server.await.unwrap();
        let live_caps = runtime.device_capabilities(Some("human:account-a"), Some("Leno"));
        assert_eq!(live_caps["tool_families"]["browser"]["available"], true);
        assert_eq!(live_caps["tool_families"]["desktop"]["available"], false);

        // 7. Revoking desktop & process via rev 2 enforces permission_denied even on unavailable desktop
        let rev2_revoked = revoked_policy_revision(
            &rev1_universal,
            2,
            &[ToolFamily::Process, ToolFamily::Desktop],
        );
        runtime
            .apply_synchronized_policy(rev2_revoked)
            .expect("rev 2 should apply");
        assert!(runtime.apply_synchronized_policy(rev1_universal).is_err());

        let denied_desktop = runtime
            .execute_with_context(desktop_invoke, &EvidenceContext::unspecified())
            .await;
        assert_eq!(denied_desktop.status, ResultStatus::Error);
        assert_eq!(
            denied_desktop.error.unwrap().code,
            ErrorCode::PermissionDenied
        );

        let denied_proc = runtime
            .execute_with_context(
                platform_echo_invocation("Leno"),
                &EvidenceContext::unspecified(),
            )
            .await;
        assert_eq!(denied_proc.status, ResultStatus::Error);
        assert_eq!(denied_proc.error.unwrap().code, ErrorCode::PermissionDenied);
    }

    fn revoked_policy_revision(
        base: &SynchronizedDevicePolicy,
        revision: u64,
        revoked: &[ToolFamily],
    ) -> SynchronizedDevicePolicy {
        let mut next = base.clone();
        next.revision = revision;
        next.owner_policy.universal_permissions = false;
        for family in revoked {
            next.owner_policy.allowed_families.remove(family);
            next.owner_policy.denied_families.insert(*family);
        }
        next
    }

    fn assert_desktop_unavailable_telemetry(caps: &serde_json::Value, expected_reason: &str) {
        let desktop_provider = caps["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["namespace"] == "desktop")
            .expect("desktop provider entry");
        assert_eq!(desktop_provider["available"], false);
        assert_eq!(desktop_provider["unavailable_reason"], expected_reason);
        assert_eq!(desktop_provider["available_operations"], json!([]));
        assert_eq!(desktop_provider["granted_operations"], json!([]));
        assert_eq!(desktop_provider["denied_operations"], json!([]));
        assert_eq!(desktop_provider["operations"], json!([]));

        let desktop_family = &caps["tool_families"]["desktop"];
        assert_eq!(desktop_family["available"], false);
        assert_eq!(desktop_family["unavailable_reason"], expected_reason);
        assert_eq!(desktop_family["available_operations"], json!([]));
        assert_eq!(desktop_family["granted_operations"], json!([]));
    }

    fn spawn_browser_ready_probe_server(
        listener: tokio::net::TcpListener,
    ) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let req: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let resp = json!({
                "request_id": req["request_id"],
                "status": "success",
                "data": {
                    "available": true,
                    "mode": "background_only",
                    "capabilities": { "backend": "extension", "connected": true, "status": "ready" }
                },
                "verification": "not_applicable"
            });
            write
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();
        })
    }

    #[tokio::test]
    async fn available_desktop_provider_reports_canonical_desktop_operations() {
        use std::sync::Arc;
        use tether_core::CapabilityError;
        use tether_desktop_provider::{
            DesktopAction, DesktopActionOutcome, DesktopBackend, DesktopNode, DesktopProvider,
        };

        struct StubDesktopBackend;

        impl DesktopBackend for StubDesktopBackend {
            fn snapshot(&self) -> Result<Vec<DesktopNode>, CapabilityError> {
                Ok(Vec::new())
            }

            fn target(&self, reference: &str) -> Result<DesktopNode, CapabilityError> {
                Err(CapabilityError {
                    code: tether_core::ErrorCode::StaleReference,
                    message: format!("missing stub desktop target: {reference}"),
                    recovery_hint: None,
                    details: json!({}),
                })
            }

            fn perform(
                &self,
                _action: DesktopAction,
            ) -> Result<DesktopActionOutcome, CapabilityError> {
                Err(CapabilityError {
                    code: tether_core::ErrorCode::CapabilityUnavailable,
                    message: "stub desktop backend action unsupported".into(),
                    recovery_hint: None,
                    details: json!({}),
                })
            }
        }

        let state = TempStateDir::create();
        let runtime = AgentRuntime::new_with_desktop_init(
            vec![state.0.clone()],
            None,
            Some(&state.0),
            None,
            Some("Leno"),
            |ownership| {
                Ok(Arc::new(DesktopProvider::new(
                    Arc::new(StubDesktopBackend),
                    Arc::clone(ownership),
                )))
            },
        )
        .expect("runtime with available desktop backend initializes cleanly");

        let caps = runtime.device_capabilities(Some("human:account-a"), Some("Leno"));
        let desktop_provider = caps["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["namespace"] == "desktop")
            .unwrap();
        assert_eq!(desktop_provider["available"], true);
        assert_eq!(
            desktop_provider["unavailable_reason"],
            serde_json::Value::Null
        );
        let ops = desktop_provider["available_operations"].as_array().unwrap();
        assert!(ops.contains(&json!("snapshot")));
        assert!(ops.contains(&json!("act")));

        let desktop_family = &caps["tool_families"]["desktop"];
        assert_eq!(desktop_family["available"], true);
        assert_eq!(
            desktop_family["unavailable_reason"],
            serde_json::Value::Null
        );
        assert!(
            desktop_family["available_operations"]
                .as_array()
                .unwrap()
                .contains(&json!("desktop.snapshot"))
        );

        let mut desktop_invoke = platform_echo_invocation("Leno");
        desktop_invoke.capability = "desktop.snapshot".into();
        desktop_invoke.arguments = json!({});
        let snap = runtime
            .execute_with_context(desktop_invoke, &EvidenceContext::unspecified())
            .await;
        assert_eq!(snap.status, ResultStatus::Success);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn real_windows_uia_default_runtime_reports_available_desktop_in_interactive_session() {
        let state = TempStateDir::create();
        let runtime = AgentRuntime::new_with_device(
            vec![state.0.clone()],
            None,
            Some(&state.0),
            None,
            Some("Leno"),
        )
        .expect("default Windows AgentRuntime initializes cleanly");

        let caps = runtime.device_capabilities(Some("human:account-a"), Some("Leno"));
        let desktop_provider = caps["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["namespace"] == "desktop")
            .unwrap();
        assert_eq!(
            desktop_provider["available"], true,
            "interactive Windows host should expose real UIA desktop provider; reason={:?}",
            desktop_provider["unavailable_reason"]
        );
        assert_eq!(
            desktop_provider["unavailable_reason"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn corrupt_or_untrusted_persisted_policy_fails_closed_at_runtime_startup() {
        let corrupt_state = TempStateDir::create();
        let policy_dir = corrupt_state.0.join("policy");
        fs::create_dir_all(&policy_dir).unwrap();
        fs::write(
            policy_dir.join("synchronized-policy.json"),
            "{not-valid-json",
        )
        .unwrap();

        let Err(err) = AgentRuntime::new_with_device(
            vec![corrupt_state.0.clone()],
            None,
            Some(&corrupt_state.0),
            None,
            Some("Leno"),
        ) else {
            panic!("corrupt synchronized-policy.json must fail closed");
        };
        assert!(
            err.message.to_lowercase().contains("corrupt")
                || err.message.to_lowercase().contains("policy"),
            "unexpected error: {}",
            err.message
        );

        let mismatch_state = TempStateDir::create();
        let mismatch_dir = mismatch_state.0.join("policy");
        fs::create_dir_all(&mismatch_dir).unwrap();
        let wrong_device_policy = SynchronizedDevicePolicy::universal_for_owner(
            "OtherDevice",
            "account-a",
            "human:account-a",
        );
        fs::write(
            mismatch_dir.join("synchronized-policy.json"),
            serde_json::to_vec(&wrong_device_policy).unwrap(),
        )
        .unwrap();

        assert!(
            AgentRuntime::new_with_device(
                vec![mismatch_state.0.clone()],
                None,
                Some(&mismatch_state.0),
                None,
                Some("Leno"),
            )
            .is_err(),
            "persisted policy for a different device must fail closed"
        );
    }

    #[tokio::test]
    async fn persisted_policy_hydrates_on_restart_and_stays_enforced() {
        use tether_core::{PrincipalAuthentication, PrincipalProfile};

        let state = TempStateDir::create();
        // Launch-bound owner identity: a synchronized policy cannot
        // attribute calls without one (fail closed by design).
        let owner_profile = || PrincipalProfile {
            principal_id: "human:account-a".to_owned(),
            authentication: PrincipalAuthentication::LocalProcessBinding,
            allowed_devices: BTreeSet::from(["Leno".to_owned()]),
            allowed_capabilities: BTreeSet::from([
                "device.status".to_owned(),
                "process.run".to_owned(),
            ]),
            allowed_directories: vec![state.0.clone()],
        };
        let rev1 =
            SynchronizedDevicePolicy::universal_for_owner("Leno", "account-a", "human:account-a");
        let mut rev2 = rev1.clone();
        rev2.revision = 2;
        rev2.owner_policy
            .denied_families
            .insert(ToolFamily::Process);

        {
            let runtime = AgentRuntime::new(
                vec![state.0.clone()],
                Some(owner_profile()),
                Some(&state.0),
                None,
            )
            .unwrap();
            runtime
                .apply_synchronized_policy(rev2.clone())
                .expect("rev2 applies");
            assert_eq!(runtime.applied_policy_revision(), 2);
            assert!(
                state
                    .0
                    .join("policy")
                    .join("synchronized-policy.json")
                    .exists(),
                "applied policy must persist before this test restarts"
            );
        }

        // Restart with the same state dir: rev2 hydrates and enforces
        // without any re-push from the relay.
        let restarted = AgentRuntime::new(
            vec![state.0.clone()],
            Some(owner_profile()),
            Some(&state.0),
            None,
        )
        .unwrap();
        assert_eq!(restarted.applied_policy_revision(), 2);
        let denied = restarted
            .execute_with_context(
                evidence_test_invocation("process.run", json!({}), None),
                &EvidenceContext::unspecified(),
            )
            .await;
        assert_eq!(denied.status, ResultStatus::Error);
        assert_eq!(
            denied.error.as_ref().expect("denial error").code,
            ErrorCode::PermissionDenied,
            "hydrated rev2 must deny the revoked process family"
        );
        let allowed = restarted
            .execute_with_context(
                evidence_test_invocation("device.status", json!({}), None),
                &EvidenceContext::unspecified(),
            )
            .await;
        assert_eq!(allowed.status, ResultStatus::Success);
    }

    // Unix-only: depends on POSIX directory permission bits. The
    // Windows equivalent (ACL/readonly) is covered by the Surface gate's
    // persistence regression tests.
    #[cfg(unix)]
    #[test]
    fn failed_policy_persistence_keeps_previous_effective_authority() {
        use std::os::unix::fs::PermissionsExt as _;

        let state = TempStateDir::create();
        let runtime = AgentRuntime::new(vec![state.0.clone()], None, Some(&state.0), None).unwrap();
        let rev1 =
            SynchronizedDevicePolicy::universal_for_owner("Leno", "account-a", "human:account-a");
        runtime
            .apply_synchronized_policy(rev1.clone())
            .expect("rev1 applies");
        assert_eq!(runtime.applied_policy_revision(), 1);

        // Make the policy directory unwritable: persistence uses
        // temp-file + atomic rename, so a read-only directory fails the
        // temp-file creation deterministically. The rev2 apply must fail
        // and effective authority must stay rev1 (fail closed, no
        // in-memory-only widening or narrowing).
        let policy_dir = state.0.join("policy");
        fs::set_permissions(&policy_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let mut rev2 = rev1.clone();
        rev2.revision = 2;
        rev2.owner_policy
            .denied_families
            .insert(ToolFamily::Process);
        let failed = runtime.apply_synchronized_policy(rev2);
        fs::set_permissions(&policy_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            failed.is_err(),
            "unwritable policy store must fail the apply"
        );
        assert_eq!(
            runtime.applied_policy_revision(),
            1,
            "failed persistence must not change effective authority"
        );
    }

    #[tokio::test]
    async fn interrupted_sync_converges_from_persisted_state_on_restart() {
        // Crash between persist and in-memory apply: the on-disk rev2 is
        // newer than anything the process applied. A restart must
        // converge forward to the persisted revision, never stall on the
        // older in-memory state (which died with the process).
        use tether_core::{PrincipalAuthentication, PrincipalProfile};

        let state = TempStateDir::create();
        let owner_profile = PrincipalProfile {
            principal_id: "human:account-a".to_owned(),
            authentication: PrincipalAuthentication::LocalProcessBinding,
            allowed_devices: BTreeSet::from(["Leno".to_owned()]),
            allowed_capabilities: BTreeSet::from(["process.run".to_owned()]),
            allowed_directories: vec![state.0.clone()],
        };
        let rev1 =
            SynchronizedDevicePolicy::universal_for_owner("Leno", "account-a", "human:account-a");
        let mut rev2 = rev1.clone();
        rev2.revision = 2;
        rev2.owner_policy
            .denied_families
            .insert(ToolFamily::Process);
        let policy_dir = state.0.join("policy");
        fs::create_dir_all(&policy_dir).unwrap();
        fs::write(
            policy_dir.join("synchronized-policy.json"),
            serde_json::to_vec(&rev2).unwrap(),
        )
        .unwrap();

        let restarted = AgentRuntime::new(
            vec![state.0.clone()],
            Some(owner_profile),
            Some(&state.0),
            None,
        )
        .unwrap();
        assert_eq!(restarted.applied_policy_revision(), 2);
        let denied = restarted
            .execute_with_context(
                evidence_test_invocation("process.run", json!({}), None),
                &EvidenceContext::unspecified(),
            )
            .await;
        assert_eq!(
            denied.error.as_ref().expect("denial error").code,
            ErrorCode::PermissionDenied,
            "converged rev2 must deny the revoked process family"
        );
    }

    #[test]
    fn synchronized_policy_rejects_non_owner_prefixes_and_operator_owner_collisions() {
        let state = TempStateDir::create();
        let runtime = AgentRuntime::new_with_device(
            vec![state.0.clone()],
            None,
            Some(&state.0),
            None,
            Some("Leno"),
        )
        .unwrap();

        let non_owner_prefix =
            SynchronizedDevicePolicy::universal_for_owner("Leno", "account-a", "service:ci");
        assert!(runtime.apply_synchronized_policy(non_owner_prefix).is_err());

        let mut collision =
            SynchronizedDevicePolicy::universal_for_owner("Leno", "account-a", "human:account-a");
        collision.operator_policies.insert(
            "human:account-a".to_owned(),
            tether_core::PrincipalPermissionSet {
                principal_id: "human:account-a".to_owned(),
                role: tether_core::PrincipalRole::Operator,
                profile_id: "lockdown".to_owned(),
                universal_permissions: false,
                allowed_families: std::collections::BTreeSet::new(),
                denied_families: ToolFamily::all_set(),
                allowed_capabilities: std::collections::BTreeSet::new(),
                denied_capabilities: std::collections::BTreeSet::new(),
                allowed_roots: vec![],
                denied_roots: vec![],
                filesystem_rules: vec![],
                filesystem_mode: tether_core::FilesystemMode::Unrestricted,
                allow_destructive: false,
            },
        );
        assert!(runtime.apply_synchronized_policy(collision).is_err());

        let mut escalated =
            SynchronizedDevicePolicy::universal_for_owner("Leno", "account-a", "human:account-a");
        escalated.operator_policies.insert(
            "operator:evil".to_owned(),
            tether_core::PrincipalPermissionSet {
                principal_id: "operator:evil".to_owned(),
                role: tether_core::PrincipalRole::Owner,
                profile_id: "universal".to_owned(),
                universal_permissions: true,
                allowed_families: ToolFamily::all_set(),
                denied_families: std::collections::BTreeSet::new(),
                allowed_capabilities: std::collections::BTreeSet::new(),
                denied_capabilities: std::collections::BTreeSet::new(),
                allowed_roots: vec![],
                denied_roots: vec![],
                filesystem_rules: vec![],
                filesystem_mode: tether_core::FilesystemMode::Unrestricted,
                allow_destructive: true,
            },
        );
        assert!(runtime.apply_synchronized_policy(escalated).is_err());
    }

    #[test]
    fn transient_windows_rename_retries_before_succeeding_and_does_not_retry_fatal_errors() {
        let mut attempts = 0usize;
        let result = super::rename_with_transient_retry(&[1, 1, 1], || {
            attempts += 1;
            if attempts < 3 {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "simulated Windows sharing/lock error",
                ))
            } else {
                Ok(())
            }
        });
        assert!(
            result.is_ok(),
            "transient PermissionDenied should retry and succeed"
        );
        assert_eq!(attempts, 3);

        let mut fatal_attempts = 0usize;
        let fatal = super::rename_with_transient_retry(&[1, 1, 1], || {
            fatal_attempts += 1;
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "missing file is not transient",
            ))
        });
        assert!(fatal.is_err());
        assert_eq!(fatal_attempts, 1);

        let mut raw_attempts = 0usize;
        let raw_result = super::rename_with_transient_retry(&[1, 1, 1], || {
            raw_attempts += 1;
            if raw_attempts < 3 {
                Err(std::io::Error::from_raw_os_error(32))
            } else {
                Ok(())
            }
        });
        #[cfg(windows)]
        {
            assert!(
                raw_result.is_ok(),
                "Windows ERROR_SHARING_VIOLATION (32) should retry and succeed"
            );
            assert_eq!(raw_attempts, 3);
        }
        #[cfg(not(windows))]
        {
            assert!(
                raw_result.is_err(),
                "POSIX EPIPE (32) must not be treated as a transient Windows lock"
            );
            assert_eq!(raw_attempts, 1);
        }
    }

    fn success_envelope(_capability: &str) -> ResultEnvelope {
        ResultEnvelope {
            protocol_version: "1.0".into(),
            request_id: uuid::Uuid::new_v4(),
            status: ResultStatus::Success,
            data: Some(json!({})),
            delta: None,
            error: None,
            verification: VerificationStatus::Verified,
            continuation: None,
            policy: None,
            timing: Timing { duration_ms: 1 },
        }
    }

    fn error_envelope(_capability: &str, code: ErrorCode, message: &str) -> ResultEnvelope {
        ResultEnvelope {
            protocol_version: "1.0".into(),
            request_id: uuid::Uuid::new_v4(),
            status: ResultStatus::Error,
            data: None,
            delta: None,
            error: Some(CapabilityError {
                code,
                message: message.to_owned(),
                recovery_hint: None,
                details: json!({}),
            }),
            verification: VerificationStatus::Failed,
            continuation: None,
            policy: None,
            timing: Timing { duration_ms: 1 },
        }
    }

    #[test]
    fn fresh_tracker_has_no_recorded_state() {
        let tracker = CapabilityHealthTracker::new();
        assert!(tracker.get("browser").is_none());
        assert!(tracker.get("desktop").is_none());
    }

    #[test]
    fn success_marks_ready_and_heals_anything() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_outcome(
            "browser.pages",
            &error_envelope("browser.pages", ErrorCode::Disconnected, "down"),
        );
        tracker.record_outcome(
            "browser.pages",
            &error_envelope("browser.pages", ErrorCode::Disconnected, "down"),
        );
        assert_eq!(
            tracker.get("browser").expect("tracked").state,
            CapabilityState::Disconnected
        );
        tracker.record_outcome("browser.pages", &success_envelope("browser.pages"));
        let health = tracker.get("browser").expect("tracked");
        assert_eq!(health.state, CapabilityState::Ready);
        assert!(health.reason.is_none());
    }

    #[test]
    fn single_hard_failure_regresses_to_recovering_not_disconnected() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_outcome("browser.pages", &success_envelope("browser.pages"));
        tracker.record_outcome(
            "browser.pages",
            &error_envelope("browser.pages", ErrorCode::Disconnected, "bridge gone"),
        );
        let health = tracker.get("browser").expect("tracked");
        assert_eq!(health.state, CapabilityState::Recovering);
        assert!(health.reason.as_deref().unwrap_or("").contains("browser"));
    }

    #[test]
    fn repeated_hard_failure_confirms_disconnected() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_outcome("browser.pages", &success_envelope("browser.pages"));
        for _ in 0..2 {
            tracker.record_outcome(
                "browser.pages",
                &error_envelope("browser.pages", ErrorCode::Disconnected, "bridge gone"),
            );
        }
        assert_eq!(
            tracker.get("browser").expect("tracked").state,
            CapabilityState::Disconnected
        );
    }

    #[test]
    fn hard_failure_on_never_verified_namespace_condemns_directly() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_outcome(
            "desktop.snapshot",
            &error_envelope("desktop.snapshot", ErrorCode::Disconnected, "no session"),
        );
        assert_eq!(
            tracker.get("desktop").expect("tracked").state,
            CapabilityState::Disconnected
        );
    }

    #[test]
    fn soft_failures_mark_degraded_and_success_heals() {
        for code in [
            ErrorCode::Timeout,
            ErrorCode::CapabilityUnavailable,
            ErrorCode::ProviderFailure,
        ] {
            let tracker = CapabilityHealthTracker::new();
            tracker.record_outcome("browser.pages", &success_envelope("browser.pages"));
            tracker.record_outcome(
                "browser.pages",
                &error_envelope("browser.pages", code.clone(), "sub-service down"),
            );
            assert_eq!(
                tracker.get("browser").expect("tracked").state,
                CapabilityState::Degraded,
                "code {code:?} must degrade"
            );
            tracker.record_outcome("browser.pages", &success_envelope("browser.pages"));
            assert_eq!(
                tracker.get("browser").expect("tracked").state,
                CapabilityState::Ready
            );
        }
    }

    #[test]
    fn soft_failure_does_not_heal_disconnected() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_outcome(
            "browser.pages",
            &error_envelope("browser.pages", ErrorCode::Disconnected, "down"),
        );
        assert_eq!(
            tracker.get("browser").expect("tracked").state,
            CapabilityState::Disconnected
        );
        tracker.record_outcome(
            "browser.pages",
            &error_envelope("browser.pages", ErrorCode::Timeout, "slow"),
        );
        assert_eq!(
            tracker.get("browser").expect("tracked").state,
            CapabilityState::Disconnected
        );
    }

    #[test]
    fn caller_and_policy_errors_do_not_touch_health() {
        for code in [
            ErrorCode::InvalidArguments,
            ErrorCode::PermissionDenied,
            ErrorCode::ApprovalRequired,
            ErrorCode::StaleReference,
            ErrorCode::ResourceConflict,
            ErrorCode::PreconditionFailed,
            ErrorCode::ActionUnverified,
        ] {
            let tracker = CapabilityHealthTracker::new();
            tracker.record_outcome(
                "browser.pages",
                &error_envelope("browser.pages", code.clone(), "caller problem"),
            );
            assert!(
                tracker.get("browser").is_none(),
                "code {code:?} must not create health state"
            );
        }
    }

    #[test]
    fn batch_and_unknown_namespaces_are_never_tracked() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_outcome(
            "batch.execute",
            &error_envelope("batch.execute", ErrorCode::Disconnected, "leaf failed"),
        );
        assert!(tracker.get("batch").is_none());
        tracker.record_outcome(
            "browsre.pages",
            &error_envelope("browsre.pages", ErrorCode::Disconnected, "typo"),
        );
        assert!(tracker.get("browsre").is_none());
        tracker.record_outcome("not-a-capability", &success_envelope("not-a-capability"));
        assert!(tracker.get("not-a-capability").is_none());
    }

    #[test]
    fn confirmed_probe_hard_failure_condemns_directly() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_outcome("browser.pages", &success_envelope("browser.pages"));
        tracker.record_probe(
            "browser",
            ProbeSignal::HardFail {
                code: ErrorCode::Disconnected,
            },
        );
        assert_eq!(
            tracker.get("browser").expect("tracked").state,
            CapabilityState::Disconnected
        );
    }

    #[test]
    fn probe_success_heals_and_probe_degraded_reports() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_outcome(
            "browser.pages",
            &error_envelope("browser.pages", ErrorCode::Disconnected, "down"),
        );
        tracker.record_probe("browser", ProbeSignal::Ready);
        assert_eq!(
            tracker.get("browser").expect("tracked").state,
            CapabilityState::Ready
        );
        tracker.record_probe(
            "browser",
            ProbeSignal::Degraded {
                reason: "bridge reports unavailable",
            },
        );
        let health = tracker.get("browser").expect("tracked");
        assert_eq!(health.state, CapabilityState::Degraded);
        assert!(
            health
                .reason
                .as_deref()
                .unwrap_or("")
                .contains("unavailable")
        );
        // A healthy probe heals probe-observed degradation.
        tracker.record_probe("browser", ProbeSignal::Ready);
        assert_eq!(
            tracker.get("browser").expect("tracked").state,
            CapabilityState::Ready
        );
    }

    #[test]
    fn healthy_probe_does_not_conceal_outcome_observed_degradation() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_outcome("browser.pages", &success_envelope("browser.pages"));
        tracker.record_outcome(
            "browser.snapshot",
            &error_envelope(
                "browser.snapshot",
                ErrorCode::CapabilityUnavailable,
                "checkpoint down",
            ),
        );
        assert_eq!(
            tracker.get("browser").expect("tracked").state,
            CapabilityState::Degraded
        );
        // Status probe is healthy, but the sub-service failure stands
        // until a real execution succeeds.
        tracker.record_probe("browser", ProbeSignal::Ready);
        assert_eq!(
            tracker.get("browser").expect("tracked").state,
            CapabilityState::Degraded
        );
        tracker.record_outcome("browser.pages", &success_envelope("browser.pages"));
        assert_eq!(
            tracker.get("browser").expect("tracked").state,
            CapabilityState::Ready
        );
    }

    #[test]
    fn health_reasons_never_echo_provider_messages() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_outcome(
            "filesystem.read",
            &error_envelope(
                "filesystem.read",
                ErrorCode::Disconnected,
                "SECRET-MARKER-please-do-not-repeat /etc/shadow",
            ),
        );
        tracker.record_outcome(
            "filesystem.read",
            &error_envelope(
                "filesystem.read",
                ErrorCode::Disconnected,
                "SECRET-MARKER-please-do-not-repeat /etc/shadow",
            ),
        );
        let health = tracker.get("filesystem").expect("tracked");
        assert_eq!(health.state, CapabilityState::Disconnected);
        let reason = health.reason.unwrap_or_default();
        assert!(!reason.contains("SECRET-MARKER"), "reason leaked: {reason}");
        assert!(reason.contains("filesystem"));
    }

    fn test_policy(allowed: Option<BTreeSet<String>>) -> Arc<LocalPolicyBroker> {
        use tether_core::{PrincipalAuthentication, PrincipalProfile};
        let mut config = LocalPolicyConfig::new(vec![std::path::PathBuf::from("/tmp")]);
        if let Some(allowed) = allowed {
            config = config.with_principal(PrincipalProfile {
                principal_id: "model:test".to_owned(),
                authentication: PrincipalAuthentication::LocalProcessBinding,
                allowed_devices: BTreeSet::new(),
                allowed_capabilities: allowed,
                allowed_directories: Vec::new(),
            });
        }
        Arc::new(LocalPolicyBroker::new(config))
    }

    fn test_provider(allowed: Option<BTreeSet<String>>) -> DeviceProvider {
        DeviceProvider::new(
            test_policy(allowed),
            false,
            false,
            None,
            DesktopCapabilityState {
                operations: None,
                unavailable_reason: Some("desktop provider is unavailable".to_owned()),
            },
            Arc::new(CapabilityHealthTracker::new()),
        )
    }

    #[test]
    fn fully_excluded_namespace_reports_unauthorized() {
        let allowed: BTreeSet<String> = ["device.status".to_owned()].into_iter().collect();
        let provider = test_provider(Some(allowed));
        let entry = provider.provider_entry(
            "process",
            true,
            None,
            &["run", "read", "terminate"],
            None,
            None,
        );
        assert_eq!(entry["state"].as_str(), Some("unauthorized"));
        assert!(
            entry["reason"]
                .as_str()
                .unwrap_or("")
                .contains("not granted")
        );
        assert_eq!(
            entry["operations"],
            json!(Vec::<String>::new()),
            "unauthorized namespaces advertise no operations"
        );
    }

    #[test]
    fn partial_grant_stays_ready_with_filtered_operations() {
        let allowed: BTreeSet<String> = ["filesystem.read".to_owned(), "device.status".to_owned()]
            .into_iter()
            .collect();
        let provider = test_provider(Some(allowed));
        let entry =
            provider.provider_entry("filesystem", true, None, &["read", "write"], None, None);
        assert_eq!(entry["state"].as_str(), Some("ready"));
        assert_eq!(entry["operations"], json!(["read"]));
    }

    #[test]
    fn unconfigured_namespaces_report_disconnected() {
        let provider = test_provider(None);
        let job = provider.provider_entry(
            "job",
            false,
            Some("job provider is not configured"),
            &[],
            None,
            None,
        );
        assert_eq!(job["state"].as_str(), Some("disconnected"));
        let desktop = provider.desktop_provider_entry(None, None);
        assert_eq!(desktop["state"].as_str(), Some("disconnected"));
        assert!(
            desktop["reason"]
                .as_str()
                .unwrap_or("")
                .contains("unavailable")
        );
        let browser = provider.dynamic_provider_entry(
            "browser",
            false,
            Some("browser bridge is not configured"),
            &[],
            None,
            None,
        );
        assert_eq!(browser["state"].as_str(), Some("disconnected"));
    }

    #[test]
    fn present_desktop_defaults_to_recovering_until_verified() {
        let provider = DeviceProvider::new(
            test_policy(None),
            false,
            false,
            None,
            DesktopCapabilityState {
                operations: Some(vec!["snapshot".to_owned()]),
                unavailable_reason: None,
            },
            Arc::new(CapabilityHealthTracker::new()),
        );
        let entry = provider.desktop_provider_entry(None, None);
        assert_eq!(entry["state"].as_str(), Some("recovering"));
        assert_eq!(entry["operations"], json!(["snapshot"]));
    }

    // Regression: freshness is the time of an observation, not a state transition.
    fn readiness_freshness_age(tracker: &CapabilityHealthTracker, namespace: &str) {
        tracker
            .states
            .lock()
            .unwrap()
            .get_mut(namespace)
            .unwrap()
            .observed_at_ms = 1;
    }

    #[test]
    fn readiness_freshness_registered_provider_is_observed_again() {
        let mut provider = test_provider(None);
        provider.boot_observed_at_ms = 1;
        let entry = provider.provider_entry("filesystem", true, None, &["read"], None, None);
        assert_eq!(entry["state"], json!("ready"));
        assert!(entry["observed_at"].as_u64().unwrap() > 1);
    }

    #[test]
    fn readiness_freshness_same_probe_renews_evidence() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_probe("browser", ProbeSignal::Ready);
        readiness_freshness_age(&tracker, "browser");
        tracker.record_probe("browser", ProbeSignal::Ready);
        assert!(tracker.get("browser").unwrap().observed_at_ms > 1);
    }

    #[test]
    fn readiness_freshness_same_success_renews_evidence() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_outcome("filesystem.read", &success_envelope("filesystem.read"));
        readiness_freshness_age(&tracker, "filesystem");
        tracker.record_outcome("filesystem.read", &success_envelope("filesystem.read"));
        assert!(tracker.get("filesystem").unwrap().observed_at_ms > 1);
    }

    #[test]
    fn readiness_freshness_negative_outcome_is_not_retimestamped() {
        let provider = test_provider(None);
        provider.health.record_outcome(
            "filesystem.read",
            &error_envelope("filesystem.read", ErrorCode::Timeout, "fixture failure"),
        );
        readiness_freshness_age(&provider.health, "filesystem");
        let entry = provider.provider_entry("filesystem", true, None, &["read"], None, None);
        assert_eq!(entry["state"], json!("degraded"));
        assert_eq!(entry["observed_at"], json!(1));
    }

    #[test]
    fn readiness_freshness_external_success_without_new_probe_stays_historical() {
        let provider = test_provider(None);
        provider.health.record_probe("browser", ProbeSignal::Ready);
        readiness_freshness_age(&provider.health, "browser");
        let entry = provider.dynamic_provider_entry(
            "browser",
            true,
            None,
            &["pages".to_owned()],
            None,
            None,
        );
        assert_eq!(entry["state"], json!("ready"));
        assert_eq!(entry["observed_at"], json!(1));
    }

    #[test]
    fn observed_at_advances_on_every_signal() {
        let tracker = CapabilityHealthTracker::new();
        tracker.record_outcome("browser.pages", &success_envelope("browser.pages"));
        let first = tracker.get("browser").expect("tracked").observed_at_ms;
        assert!(first > 0);
        std::thread::sleep(std::time::Duration::from_millis(2));
        tracker.record_outcome(
            "browser.pages",
            &error_envelope("browser.pages", ErrorCode::Timeout, "slow"),
        );
        let second = tracker.get("browser").expect("tracked").observed_at_ms;
        assert!(second >= first);
    }

    fn evidence_test_invocation(
        capability: &str,
        arguments: Value,
        key: Option<&str>,
    ) -> InvocationEnvelope {
        use tether_core::{Actor, ActorKind, ResponseMode};

        InvocationEnvelope {
            protocol_version: "1.0".into(),
            request_id: uuid::Uuid::new_v4(),
            device_id: Some("Leno".into()),
            principal_id: None,
            job_id: None,
            capability: capability.into(),
            arguments,
            actor: Actor {
                id: "evidence-runtime-test".into(),
                kind: ActorKind::AiClient,
            },
            session_id: None,
            response_mode: ResponseMode::Compact,
            idempotency_key: key.map(str::to_owned),
            preconditions: vec![],
            expectations: vec![],
        }
    }

    fn evidence_test_runtime() -> (AgentRuntime, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "tetherplane-evidence-runtime-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().as_simple()
        ));
        let sandbox = root.join("sandbox");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&sandbox).unwrap();
        let runtime =
            AgentRuntime::new(vec![sandbox.clone()], None, Some(&state_dir), None).unwrap();
        (runtime, state_dir, sandbox)
    }

    fn evidence_records(state_dir: &Path) -> Vec<Value> {
        let raw =
            std::fs::read_to_string(state_dir.join("evidence").join("evidence.jsonl")).unwrap();
        raw.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn runtime_emits_evidence_post_policy_for_success_and_denial() {
        let (runtime, state_dir, sandbox) = evidence_test_runtime();

        let success = runtime
            .execute_with_context(
                evidence_test_invocation("device.status", json!({}), None),
                &EvidenceContext::unspecified(),
            )
            .await;
        assert_eq!(success.status, ResultStatus::Success);

        let outside = std::env::temp_dir().join(format!(
            "tetherplane-evidence-outside-{}",
            uuid::Uuid::new_v4().as_simple()
        ));
        let denied = runtime
            .execute_with_context(
                evidence_test_invocation(
                    "filesystem.append",
                    json!({ "path": outside, "content": "no\n" }),
                    Some("runtime-deny-1"),
                ),
                &EvidenceContext::unspecified(),
            )
            .await;
        assert_eq!(denied.status, ResultStatus::Error);
        assert_eq!(
            denied.error.as_ref().expect("denial error").code,
            ErrorCode::PermissionDenied
        );

        let records = evidence_records(&state_dir);
        assert_eq!(records.len(), 2);
        let status_record = records
            .iter()
            .find(|record| record["execution"]["capability"] == "device.status")
            .expect("success evidence");
        assert_eq!(status_record["outcome"]["status"], "success");
        assert_eq!(status_record["outcome"]["policy_decision"], "allow");
        assert_eq!(status_record["authorization"]["scope"], "launch-ceiling");
        assert!(status_record["outcome"]["duration_ms"].is_number());

        let denied_record = records
            .iter()
            .find(|record| record["execution"]["capability"] == "filesystem.append")
            .expect("denial evidence");
        assert_eq!(denied_record["outcome"]["status"], "error");
        assert_eq!(denied_record["outcome"]["error_code"], "permission_denied");
        assert_eq!(denied_record["outcome"]["policy_decision"], "deny");
        assert_eq!(denied_record["authorization"]["decision"], "deny");

        std::fs::remove_dir_all(state_dir.parent().unwrap()).unwrap();
        let _ = sandbox;
    }

    #[tokio::test]
    async fn runtime_evidence_marks_replay_conflict_and_uncertain() {
        let (runtime, state_dir, sandbox) = evidence_test_runtime();
        let target = sandbox.join("replay.txt");

        let first_id = {
            let mut invocation = evidence_test_invocation(
                "filesystem.append",
                json!({ "path": target, "content": "once\n" }),
                Some("runtime-replay-1"),
            );
            let request_id = invocation.request_id;
            let result = runtime
                .execute_with_context(invocation.clone(), &EvidenceContext::unspecified())
                .await;
            assert_eq!(result.status, ResultStatus::Success);

            invocation.request_id = uuid::Uuid::new_v4();
            let replayed = runtime
                .execute_with_context(invocation, &EvidenceContext::unspecified())
                .await;
            assert_eq!(replayed.status, ResultStatus::Success);
            request_id
        };
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "once\n");

        let mut mutated = evidence_test_invocation(
            "filesystem.append",
            json!({ "path": target, "content": "mutated\n" }),
            Some("runtime-replay-1"),
        );
        mutated.request_id = uuid::Uuid::new_v4();
        let conflict = runtime
            .execute_with_context(mutated, &EvidenceContext::unspecified())
            .await;
        assert_eq!(conflict.status, ResultStatus::Error);

        // An uncertain outcome: reserve without completing, then submit
        // the same key. The runtime must report action_unverified and
        // evidence it as uncertain — never replay or re-execute.
        let mut uncertain_invocation = evidence_test_invocation(
            "filesystem.append",
            json!({ "path": target, "content": "uncertain\n" }),
            Some("runtime-pending-1"),
        );
        uncertain_invocation.request_id = uuid::Uuid::new_v4();
        runtime
            .idempotency_store
            .as_ref()
            .expect("state dir store")
            .lock()
            .await
            .reserve(&uncertain_invocation, false)
            .unwrap();
        let uncertain = runtime
            .execute_with_context(uncertain_invocation, &EvidenceContext::unspecified())
            .await;
        assert_eq!(uncertain.status, ResultStatus::Error);
        assert_eq!(
            uncertain.error.as_ref().expect("uncertain error").code,
            ErrorCode::ActionUnverified
        );

        let records = evidence_records(&state_dir);
        let handling = |request_id: &uuid::Uuid| {
            records
                .iter()
                .find(|record| record["execution"]["request_id"] == request_id.to_string())
                .unwrap_or_else(|| panic!("evidence for {request_id}"))["outcome"]
                .clone()
        };
        assert_eq!(handling(&first_id)["duplicate_handling"], "none");
        let replayed_outcome = records
            .iter()
            .filter(|record| record["outcome"]["duplicate_handling"] == "replayed")
            .count();
        assert_eq!(replayed_outcome, 1);
        let conflict_outcome = records
            .iter()
            .filter(|record| record["outcome"]["duplicate_handling"] == "conflict")
            .count();
        assert_eq!(conflict_outcome, 1);
        let uncertain_record = records
            .iter()
            .find(|record| record["outcome"]["uncertain"] == true)
            .expect("uncertain evidence");
        assert_eq!(
            uncertain_record["outcome"]["error_code"],
            "action_unverified"
        );
        assert_eq!(
            uncertain_record["outcome"]["duplicate_handling"],
            "uncertain"
        );

        std::fs::remove_dir_all(state_dir.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn cached_mutation_result_is_never_returned_before_current_authorization() {
        use tether_core::{PrincipalAuthentication, PrincipalProfile};

        let root = std::env::temp_dir().join(format!(
            "tetherplane-authz-cache-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().as_simple()
        ));
        let sandbox = root.join("sandbox");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&sandbox).unwrap();
        let target = sandbox.join("grant-then-revoke.txt");

        let profile_with = |capabilities: &[&str]| PrincipalProfile {
            principal_id: "model:revocation-prover".to_owned(),
            authentication: PrincipalAuthentication::LocalProcessBinding,
            allowed_devices: BTreeSet::from(["Leno".to_owned()]),
            allowed_capabilities: capabilities.iter().map(ToString::to_string).collect(),
            allowed_directories: vec![sandbox.clone()],
        };

        // Granted at first: the mutation executes and its result is cached
        // under the explicit key.
        let granted = AgentRuntime::new(
            vec![sandbox.clone()],
            Some(profile_with(&["filesystem.append", "filesystem.read"])),
            Some(&state_dir),
            None,
        )
        .unwrap();
        let arguments = json!({ "path": target, "content": "once\n" });
        let first = granted
            .execute_with_context(
                evidence_test_invocation(
                    "filesystem.append",
                    arguments.clone(),
                    Some("revocation-key-1"),
                ),
                &EvidenceContext::unspecified(),
            )
            .await;
        assert_eq!(first.status, ResultStatus::Success);

        // The grant is revoked (a runtime whose launch ceiling no longer
        // includes the mutation). Retrying the identical keyed request
        // must be denied by current policy — never served the cached
        // success from when the grant existed.
        let revoked = AgentRuntime::new(
            vec![sandbox.clone()],
            Some(profile_with(&["filesystem.read"])),
            Some(&state_dir),
            None,
        )
        .unwrap();
        let retry = revoked
            .execute_with_context(
                evidence_test_invocation("filesystem.append", arguments, Some("revocation-key-1")),
                &EvidenceContext::unspecified(),
            )
            .await;
        assert_eq!(retry.status, ResultStatus::Error);
        assert_eq!(
            retry.error.as_ref().expect("denial error").code,
            ErrorCode::PermissionDenied,
            "revoked grant must deny before the idempotency cache is consulted"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "once\n");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn runtime_evidence_honors_supplied_generation_and_supersedes() {
        use crate::audit::EvidenceContext;

        let (runtime, state_dir, _sandbox) = evidence_test_runtime();
        let first_context = EvidenceContext {
            transport: Some("relay-ws".to_owned()),
            generation: Some("runtime-gen-a".to_owned()),
            route_id: Some("route-a".to_owned()),
        };
        let first = runtime
            .execute_with_context(
                evidence_test_invocation("device.status", json!({}), None),
                &first_context,
            )
            .await;
        assert_eq!(first.status, ResultStatus::Success);

        let second_context = EvidenceContext {
            transport: Some("relay-ws".to_owned()),
            generation: Some("runtime-gen-b".to_owned()),
            route_id: Some("route-b".to_owned()),
        };
        let second = runtime
            .execute_with_context(
                evidence_test_invocation("device.status", json!({}), None),
                &second_context,
            )
            .await;
        assert_eq!(second.status, ResultStatus::Success);

        let records = evidence_records(&state_dir);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["connection"]["generation"], "runtime-gen-a");
        assert_eq!(records[1]["connection"]["generation"], "runtime-gen-b");
        let generations =
            std::fs::read_to_string(state_dir.join("evidence").join("generations.json")).unwrap();
        let generations: Value = serde_json::from_str(&generations).unwrap();
        assert_eq!(generations["current_generation"], "runtime-gen-b");
        assert!(
            generations["superseded"]
                .as_array()
                .unwrap()
                .contains(&Value::String("runtime-gen-a".to_owned()))
        );

        std::fs::remove_dir_all(state_dir.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn operator_identity_is_rejected_on_legacy_profile_runtime() {
        use tether_core::{PrincipalAuthentication, PrincipalProfile, PrincipalRole};
        let state = TempStateDir::create();
        let sandbox = state.0.join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let file = sandbox.join("a.txt");
        fs::write(&file, "a").unwrap();
        let profile = PrincipalProfile {
            principal_id: "human:owner".into(),
            authentication: PrincipalAuthentication::LocalProcessBinding,
            allowed_devices: BTreeSet::from(["Leno".to_owned()]),
            allowed_capabilities: BTreeSet::from([
                "device.status".to_owned(),
                "filesystem.read".to_owned(),
            ]),
            allowed_directories: vec![sandbox.clone()],
        };
        let runtime =
            AgentRuntime::new(vec![sandbox.clone()], Some(profile), Some(&state.0), None).unwrap();
        let mut policy =
            SynchronizedDevicePolicy::universal_for_owner("Leno", "account-a", "human:account-a");
        policy.operator_policies.insert(
            "operator:alice".to_owned(),
            tether_core::PrincipalPermissionSet {
                principal_id: "operator:alice".to_owned(),
                role: PrincipalRole::Operator,
                profile_id: "custom".to_owned(),
                universal_permissions: false,
                allowed_families: BTreeSet::from([ToolFamily::Device]),
                denied_families: BTreeSet::new(),
                allowed_capabilities: BTreeSet::new(),
                denied_capabilities: BTreeSet::new(),
                allowed_roots: vec![],
                denied_roots: vec![],
                filesystem_rules: vec![],
                filesystem_mode: tether_core::FilesystemMode::Unrestricted,
                allow_destructive: false,
            },
        );
        runtime.apply_synchronized_policy(policy).unwrap();

        let mut operator_inv = evidence_test_invocation("device.status", json!({}), None);
        operator_inv.principal_id = Some("operator:alice".into());
        let denied = runtime
            .execute_with_context(operator_inv, &EvidenceContext::unspecified())
            .await;
        assert_eq!(denied.status, ResultStatus::Error);
        let err = denied.error.unwrap();
        assert_eq!(err.code, ErrorCode::PermissionDenied);
        assert_eq!(
            err.details["denial_kind"],
            json!("operator_on_legacy_runtime")
        );

        // The bound owner identity itself keeps working.
        let mut owner_inv = evidence_test_invocation("device.status", json!({}), None);
        owner_inv.principal_id = Some("human:owner".into());
        let allowed = runtime
            .execute_with_context(owner_inv, &EvidenceContext::unspecified())
            .await;
        assert_eq!(allowed.status, ResultStatus::Success);
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "One fixture checks all mutually exclusive principal cases against the same ceiling"
    )]
    async fn relay_bound_rejects_mismatched_missing_spoofed_and_preserves_operator_isolation() {
        use tether_core::{PrincipalAuthentication, PrincipalProfile, PrincipalRole};
        let state = TempStateDir::create();
        let sandbox = state.0.join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let profile = PrincipalProfile {
            principal_id: "human:fixture-owner".into(),
            authentication: PrincipalAuthentication::LocalProcessBinding,
            allowed_devices: BTreeSet::from(["fixture-device".into()]),
            allowed_capabilities: BTreeSet::from([
                "device.status".into(),
                "filesystem.read".into(),
            ]),
            allowed_directories: vec![sandbox.clone()],
        };
        let rt = AgentRuntime::new_with_device(
            vec![sandbox.clone()],
            Some(profile),
            Some(&state.0),
            None,
            Some("fixture-device"),
        )
        .unwrap();
        let mut policy = SynchronizedDevicePolicy::universal_for_owner(
            "fixture-device",
            "demo-account",
            "human:fixture-owner",
        );
        policy.operator_policies.insert(
            "operator:fixture-limited".into(),
            tether_core::PrincipalPermissionSet {
                principal_id: "operator:fixture-limited".into(),
                role: PrincipalRole::Operator,
                profile_id: "scoped".into(),
                universal_permissions: false,
                allowed_families: BTreeSet::from([ToolFamily::Device]),
                denied_families: BTreeSet::new(),
                allowed_capabilities: BTreeSet::new(),
                denied_capabilities: BTreeSet::new(),
                allowed_roots: vec![],
                denied_roots: vec![],
                filesystem_rules: vec![],
                filesystem_mode: tether_core::FilesystemMode::Unrestricted,
                allow_destructive: false,
            },
        );
        rt.apply_synchronized_policy(policy).unwrap();
        // 1 owner succeeds
        let mut owner = evidence_test_invocation("device.status", json!({}), None);
        owner.device_id = Some("fixture-device".into());
        owner.principal_id = Some("human:fixture-owner".into());
        let r_owner = rt
            .execute_with_context(owner, &EvidenceContext::unspecified())
            .await;
        assert_eq!(
            r_owner.status,
            ResultStatus::Success,
            "owner failed: {:?}",
            r_owner.error
        );
        // 2 operator denied (operator_on_legacy_runtime, never dispatched)
        let mut op = evidence_test_invocation("device.status", json!({}), None);
        op.device_id = Some("fixture-device".into());
        op.principal_id = Some("operator:fixture-limited".into());
        let r = rt
            .execute_with_context(op, &EvidenceContext::unspecified())
            .await;
        assert_eq!(r.status, ResultStatus::Error);
        assert_eq!(r.timing.duration_ms, 0);
        // 3 mismatched human denied principal_mismatch
        let mut mis = evidence_test_invocation("device.status", json!({}), None);
        mis.device_id = Some("fixture-device".into());
        mis.principal_id = Some("human:other".into());
        let r = rt
            .execute_with_context(mis, &EvidenceContext::unspecified())
            .await;
        assert_eq!(r.status, ResultStatus::Error);
        assert_eq!(
            r.error.unwrap().details["denial_kind"],
            json!("principal_mismatch")
        );
        // 4 missing denied
        let mut miss = evidence_test_invocation("device.status", json!({}), None);
        miss.device_id = Some("fixture-device".into());
        miss.principal_id = None;
        let r = rt
            .execute_with_context(miss, &EvidenceContext::unspecified())
            .await;
        assert_eq!(
            r.error.unwrap().details["denial_kind"],
            json!("missing_principal")
        );
        // 5 spoofed owner (attacker claiming owner but bound enforces) -> mismatch
        let mut spoof = evidence_test_invocation("device.status", json!({}), None);
        spoof.device_id = Some("fixture-device".into());
        spoof.principal_id = Some("human:attacker".into());
        assert_eq!(
            rt.execute_with_context(spoof, &EvidenceContext::unspecified())
                .await
                .status,
            ResultStatus::Error
        );
        // 6 emergency lockdown denies even owner
        let mut locked = rt.policy.synchronized_policy().unwrap();
        locked.revision += 1;
        locked.emergency_lockdown = true;
        rt.apply_synchronized_policy(locked).unwrap();
        let mut after = evidence_test_invocation("device.status", json!({}), None);
        after.device_id = Some("fixture-device".into());
        after.principal_id = Some("human:fixture-owner".into());
        assert_eq!(
            rt.execute_with_context(after, &EvidenceContext::unspecified())
                .await
                .status,
            ResultStatus::Error
        );
        let _ = std::fs::remove_dir_all(state.0.parent().unwrap());
    }

    #[test]
    fn device_capabilities_report_filesystem_boundary_and_ceiling() {
        let state = TempStateDir::create();
        let granted = state.0.join("granted");
        fs::create_dir_all(&granted).unwrap();
        let file = granted.join("a.txt");
        fs::write(&file, "a").unwrap();
        let runtime = AgentRuntime::new(vec![state.0.clone()], None, Some(&state.0), None).unwrap();
        let mut policy =
            SynchronizedDevicePolicy::universal_for_owner("Leno", "account-a", "human:account-a");
        policy.owner_policy.filesystem_rules = vec![tether_core::FilesystemRootRule {
            path: granted.clone(),
            access: tether_core::FilesystemAccess::ReadOnly,
        }];
        policy.owner_policy.allowed_roots = vec![granted.clone()];
        runtime.apply_synchronized_policy(policy).unwrap();

        let caps = runtime.device_capabilities(Some("human:account-a"), Some("Leno"));
        let fs_summary = &caps["filesystem"];
        assert_eq!(fs_summary["supports_filesystem_rules"], json!(true));
        assert_eq!(fs_summary["process_filesystem_isolation"], json!(false));
        assert_eq!(
            fs_summary["effective_roots"],
            json!([granted.to_string_lossy()])
        );
        assert_eq!(
            fs_summary["read_only_roots"],
            json!([granted.to_string_lossy()])
        );
        assert_eq!(
            fs_summary["launch_roots"],
            json!([state.0.to_string_lossy()])
        );
    }
}
