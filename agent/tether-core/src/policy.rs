use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde_json::{Value, json};

use crate::{
    CapabilityError, ErrorCode, InvocationEnvelope, PrincipalPermissionSet, PrincipalProfile,
    ResourceOrigin,
    principal::{
        CapabilityDenialKind, FilesystemDenialKind, FilesystemNeed, FilesystemRootRule,
        SynchronizedDevicePolicy, path_is_under, tool_family_for_capability,
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SideEffectClass {
    ReadOnly,
    LocalReversible,
    LocalDestructive,
    ExternalMutation,
    ExternalCommunication,
    Financial,
    CredentialSensitive,
    PrivilegedSystem,
    ForegroundDisruptive,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalScope {
    pub capability: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PolicyDecision {
    Allow,
    Deny {
        reason: String,
    },
    RequireApproval {
        reason: String,
        approval_scope: ApprovalScope,
    },
}

pub trait PolicyBroker: Send + Sync {
    fn evaluate(&self, invocation: &InvocationEnvelope) -> PolicyDecision;

    fn denial_error(&self, _invocation: &InvocationEnvelope, reason: String) -> CapabilityError {
        CapabilityError {
            code: ErrorCode::PermissionDenied,
            message: reason,
            recovery_hint: None,
            details: json!({}),
        }
    }
}

#[derive(Clone, Debug)]
pub struct LocalPolicyConfig {
    pub allowed_directories: Vec<PathBuf>,
    pub background_only: bool,
    pub operation_classes: HashMap<String, SideEffectClass>,
    pub principal: Option<PrincipalProfile>,
}

impl LocalPolicyConfig {
    #[must_use]
    pub fn new(allowed_directories: Vec<PathBuf>) -> Self {
        let mut operation_classes = HashMap::new();
        operation_classes.insert(
            "filesystem.delete".into(),
            SideEffectClass::LocalDestructive,
        );
        operation_classes.insert(
            "process.terminate".into(),
            SideEffectClass::LocalDestructive,
        );

        Self {
            allowed_directories,
            background_only: true,
            operation_classes,
            principal: None,
        }
    }

    #[must_use]
    pub fn with_principal(mut self, principal: PrincipalProfile) -> Self {
        self.principal = Some(principal);
        self
    }
}

#[derive(Clone, Debug)]
struct StructuredDenial {
    reason: String,
    denial_kind: &'static str,
    recovery_hint: &'static str,
    policy_revision: Option<u64>,
    role: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub struct LocalPolicyBroker {
    config: LocalPolicyConfig,
    synchronized_policy: Arc<RwLock<Option<SynchronizedDevicePolicy>>>,
}

impl LocalPolicyBroker {
    #[must_use]
    pub fn new(config: LocalPolicyConfig) -> Self {
        Self {
            config,
            synchronized_policy: Arc::new(RwLock::new(None)),
        }
    }

    pub fn set_synchronized_policy(&self, policy: Option<SynchronizedDevicePolicy>) {
        if let Ok(mut guard) = self.synchronized_policy.write() {
            *guard = policy;
        }
    }

    #[must_use]
    pub fn synchronized_policy(&self) -> Option<SynchronizedDevicePolicy> {
        self.synchronized_policy
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    #[must_use]
    pub fn has_launch_principal(&self) -> bool {
        self.config.principal.is_some()
    }

    #[must_use]
    pub fn is_capability_granted(
        &self,
        principal_id: Option<&str>,
        device_id: Option<&str>,
        capability: &str,
    ) -> bool {
        if let Some(principal) = self.config.principal.as_ref() {
            if let Some(req_device) = device_id
                && !principal.allowed_devices.is_empty()
                && !principal.allowed_devices.contains(req_device)
            {
                return false;
            }
            if !principal.allowed_capabilities.contains(capability) {
                return false;
            }
        }

        if let Some(sync_policy) = self.synchronized_policy() {
            if sync_policy.emergency_lockdown {
                return false;
            }
            if self.config.principal.is_some() {
                return sync_policy
                    .owner_policy
                    .evaluate_capability(capability)
                    .is_ok();
            }
            let effective_principal =
                principal_id.or(Some(sync_policy.owner_principal_id.as_str()));
            let Some(pset) = sync_policy.resolve_principal(effective_principal) else {
                return false;
            };
            return pset.evaluate_capability(capability).is_ok();
        }

        true
    }

    #[must_use]
    pub fn effective_permissions_summary(&self, principal_id: Option<&str>) -> Value {
        if let Some(sync_policy) = self.synchronized_policy() {
            let resolved = sync_policy
                .resolve_principal(principal_id.or(Some(sync_policy.owner_principal_id.as_str())));
            if let Some(pset) = resolved {
                return json!({
                    "principal_id": pset.principal_id,
                    "role": pset.role.as_str(),
                    "profile_id": pset.profile_id,
                    "universal_default": pset.universal_permissions,
                    "emergency_lockdown": sync_policy.emergency_lockdown,
                    "policy_revision": sync_policy.revision,
                    "policy_source": "synchronized",
                });
            }
            return json!({
                "principal_id": principal_id,
                "role": "unpaired",
                "profile_id": "none",
                "universal_default": false,
                "emergency_lockdown": sync_policy.emergency_lockdown,
                "policy_revision": sync_policy.revision,
                "policy_source": "synchronized",
            });
        }

        if let Some(principal) = self.config.principal.as_ref() {
            return json!({
                "principal_id": principal.principal_id,
                "role": "operator",
                "profile_id": "principal_profile",
                "universal_default": false,
                "emergency_lockdown": false,
                "policy_revision": 0,
                "policy_source": "principal_profile",
            });
        }

        json!({
            "principal_id": principal_id,
            "role": "owner",
            "profile_id": "universal",
            "universal_default": true,
            "emergency_lockdown": false,
            "policy_revision": 0,
            "policy_source": "local_default",
        })
    }

    /// Launch-time authorization ceiling (`--allow` roots). Synchronized
    /// dashboard grants can only narrow this set; they never widen it.
    #[must_use]
    pub fn launch_roots(&self) -> Vec<PathBuf> {
        self.config.allowed_directories.clone()
    }

    /// Full policy decision for one candidate path, used by providers to
    /// enforce nested descendants (list entries, search matches, moved
    /// directory contents) with exactly the same synchronized + principal
    /// + ceiling intersection as top-level requests. Only an outright
    ///   `Allow` counts; approval-required never authorizes descendants.
    #[must_use]
    pub fn filesystem_candidate_allowed(
        &self,
        principal_id: Option<&str>,
        device_id: Option<&str>,
        path: &Path,
        write: bool,
    ) -> bool {
        let invocation = InvocationEnvelope {
            protocol_version: "1.0".into(),
            request_id: uuid::Uuid::new_v4(),
            device_id: device_id.map(str::to_owned),
            principal_id: principal_id.map(str::to_owned),
            job_id: None,
            capability: if write {
                "filesystem.write".into()
            } else {
                "filesystem.read".into()
            },
            arguments: json!({ "path": path }),
            actor: crate::Actor {
                id: "filesystem-provider".into(),
                kind: crate::ActorKind::AiClient,
            },
            session_id: None,
            response_mode: crate::ResponseMode::Compact,
            idempotency_key: None,
            preconditions: vec![],
            expectations: vec![],
        };
        self.evaluate(&invocation) == PolicyDecision::Allow
    }

    /// Device-reported filesystem boundary for the dashboard. Distinguishes
    /// what the owner requested (synchronized rules) from what is actually
    /// effective on this device (requested ∩ launch ceiling, minus denied
    /// roots). Paths granted outside the ceiling are reported under
    /// `requires_local_expansion`: they stay ineffective until the owner
    /// approves a broader launch ceiling locally on the device.
    #[must_use]
    pub fn filesystem_boundary_summary(&self, principal_id: Option<&str>) -> Value {
        let (rules, revision, source, restricted) = if let Some(sync) = self.synchronized_policy() {
            let pset = if self.config.principal.is_some() {
                Some(&sync.owner_policy)
            } else {
                sync.resolve_principal(principal_id.or(Some(sync.owner_principal_id.as_str())))
            };
            match pset {
                Some(pset) => (
                    pset.filesystem_grants(),
                    sync.revision,
                    "synchronized",
                    pset.filesystem_is_restricted(),
                ),
                None => (Vec::new(), sync.revision, "synchronized", true),
            }
        } else if let Some(principal) = self.config.principal.as_ref() {
            (
                principal
                    .allowed_directories
                    .iter()
                    .map(|path| FilesystemRootRule {
                        path: path.clone(),
                        access: crate::FilesystemAccess::ReadWrite,
                    })
                    .collect(),
                0,
                "principal_profile",
                false,
            )
        } else {
            (Vec::new(), 0, "local_default", false)
        };

        let canonical_launch: Vec<PathBuf> = self
            .config
            .allowed_directories
            .iter()
            .filter_map(|root| canonicalize_rule_root(root))
            .collect();
        let canonical_principal: Vec<PathBuf> =
            self.config
                .principal
                .as_ref()
                .map_or_else(Vec::new, |profile| {
                    profile
                        .allowed_directories
                        .iter()
                        .filter_map(|root| canonicalize_rule_root(root))
                        .collect()
                });
        let has_principal_roots = self
            .config
            .principal
            .as_ref()
            .is_some_and(|profile| !profile.allowed_directories.is_empty());
        let (requested, effective_roots, read_only_roots, denied_roots, requires_local_expansion) =
            summarize_rules(
                &rules,
                &canonical_launch,
                &canonical_principal,
                has_principal_roots,
            );

        json!({
            "supports_filesystem_rules": true,
            "policy_source": source,
            "policy_revision": revision,
            "launch_roots": self
                .config
                .allowed_directories
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            "available_drives": available_drives(),
            "requested_rules": requested,
            "filesystem_mode": if restricted { "restricted" } else { "unrestricted" },
            "unrestricted_within_ceiling": !restricted,
            "effective_roots": effective_roots,
            "read_only_roots": read_only_roots,
            "denied_roots": denied_roots,
            "requires_local_expansion": requires_local_expansion,
            // Directory rules scope filesystem/search RPCs only. Arbitrary
            // processes run as the same Windows user and are not contained
            // by this boundary; the dashboard must present it that way.
            "process_filesystem_isolation": false,
            "filesystem_isolation_scope": "filesystem_rpc_only",
        })
    }

    #[must_use]
    pub fn side_effect_class(&self, capability: &str) -> SideEffectClass {
        if let Some(class) = self.config.operation_classes.get(capability) {
            return *class;
        }

        classify_capability(capability)
    }

    /// Legacy launch-time principal path. Synchronized capability and
    /// filesystem rules bind exactly as for profile-less agents; the
    /// principal's own local roots and the launch ceiling are checked
    /// separately afterwards and can only narrow access further.
    fn evaluate_legacy_principal_sync(
        sync: &SynchronizedDevicePolicy,
        invocation: &InvocationEnvelope,
    ) -> Result<bool, StructuredDenial> {
        if let Err(denial_kind) = sync
            .owner_policy
            .evaluate_capability(&invocation.capability)
        {
            return Err(StructuredDenial {
                reason: format!(
                    "capability {} is denied by synchronized device policy (revision {})",
                    invocation.capability, sync.revision
                ),
                denial_kind: denial_kind.as_str(),
                recovery_hint: "Re-enable this tool family or operation in the Tetherplane Control Portal.",
                policy_revision: Some(sync.revision),
                role: Some(sync.owner_policy.role.as_str()),
            });
        }
        if let Some(denial) = check_sync_filesystem(
            invocation,
            &sync.owner_policy,
            sync.revision,
            Some(sync.owner_policy.role.as_str()),
        ) {
            return Err(denial);
        }
        Ok(false)
    }

    fn evaluate_synchronized_policy(
        &self,
        sync: &SynchronizedDevicePolicy,
        invocation: &InvocationEnvelope,
    ) -> Result<bool, StructuredDenial> {
        if sync.emergency_lockdown {
            return Err(StructuredDenial {
                reason: format!(
                    "emergency access revocation is active on device {}",
                    sync.device_id
                ),
                denial_kind: "emergency_lockdown",
                recovery_hint: "Disable emergency lockdown in the Tetherplane Control Portal to restore device access.",
                policy_revision: Some(sync.revision),
                role: None,
            });
        }

        if self.config.principal.is_some() {
            return Self::evaluate_legacy_principal_sync(sync, invocation);
        }

        let Some(pset) = sync.resolve_principal(invocation.principal_id.as_deref()) else {
            return Err(StructuredDenial {
                reason: format!(
                    "identity {} is not paired or authorized for device {}",
                    invocation
                        .principal_id
                        .as_deref()
                        .unwrap_or("<unauthenticated>"),
                    sync.device_id
                ),
                denial_kind: "unpaired_or_unauthorized_identity",
                recovery_hint: "Authenticate with the paired owner account or add an operator grant in the Tetherplane Control Portal.",
                policy_revision: Some(sync.revision),
                role: None,
            });
        };

        if let Some(device_id) = invocation.device_id.as_deref()
            && device_id != sync.device_id
        {
            return Err(StructuredDenial {
                reason: format!(
                    "principal {} is not authorized for device {device_id}",
                    pset.principal_id
                ),
                denial_kind: "device_not_authorized",
                recovery_hint: "Target the paired device ID or authorize the target device in the Tetherplane Control Portal.",
                policy_revision: Some(sync.revision),
                role: Some(pset.role.as_str()),
            });
        }

        if let Err(denial_kind) = pset.evaluate_capability(&invocation.capability) {
            let hint = match denial_kind {
                CapabilityDenialKind::ExplicitDeny => {
                    "Remove the explicit deny rule for this tool family or operation in the Tetherplane Control Portal."
                }
                CapabilityDenialKind::FamilyRevoked => {
                    "Toggle the tool family back on for this device in the Tetherplane Control Portal."
                }
                CapabilityDenialKind::OperationNotGranted => {
                    "Grant this operation or tool family to the active identity in the Tetherplane Control Portal."
                }
            };
            return Err(StructuredDenial {
                reason: format!(
                    "principal {} ({}) is denied capability {} on device {} ({})",
                    pset.principal_id,
                    pset.role.as_str(),
                    invocation.capability,
                    sync.device_id,
                    denial_kind.as_str()
                ),
                denial_kind: denial_kind.as_str(),
                recovery_hint: hint,
                policy_revision: Some(sync.revision),
                role: Some(pset.role.as_str()),
            });
        }

        if let Some(denial) =
            check_sync_filesystem(invocation, pset, sync.revision, Some(pset.role.as_str()))
        {
            return Err(denial);
        }

        Ok(pset.allow_destructive || pset.universal_permissions)
    }

    fn evaluate_structured(
        &self,
        invocation: &InvocationEnvelope,
    ) -> Result<bool, StructuredDenial> {
        let sync_policy = self.synchronized_policy();
        let allow_destructive = if let Some(ref sync) = sync_policy {
            self.evaluate_synchronized_policy(sync, invocation)?
        } else {
            false
        };

        if let Some(denial) = self.principal_denial(invocation) {
            return Err(denial);
        }

        if !self.config.allowed_directories.is_empty()
            && let Some(path_err) =
                check_paths_in_roots(invocation, &self.config.allowed_directories)
        {
            return Err(StructuredDenial {
                reason: path_err,
                denial_kind: "path_outside_allowed_roots",
                recovery_hint: "Ensure the target path is inside the device's configured allowed directories without parent traversal.",
                policy_revision: sync_policy.as_ref().map(|p| p.revision),
                role: None,
            });
        }

        if invocation.capability == "process.terminate"
            && ResourceOrigin::from_arguments(&invocation.arguments)
                .is_some_and(ResourceOrigin::is_human_origin)
        {
            return Err(StructuredDenial {
                reason: "human-origin processes cannot be terminated by default".into(),
                denial_kind: "human_resource_protected",
                recovery_hint: "Only AI-started background processes may be terminated through Tetherplane.",
                policy_revision: sync_policy.as_ref().map(|p| p.revision),
                role: None,
            });
        }

        Ok(allow_destructive)
    }

    fn principal_denial(&self, invocation: &InvocationEnvelope) -> Option<StructuredDenial> {
        let principal = self.config.principal.as_ref()?;

        if invocation.principal_id.as_deref() != Some(principal.principal_id.as_str()) {
            return Some(StructuredDenial {
                reason: "request principal does not match the authenticated principal".into(),
                denial_kind: "unpaired_or_unauthorized_identity",
                recovery_hint: "Authenticate as the bound principal configured for this runtime.",
                policy_revision: None,
                role: Some("operator"),
            });
        }

        if let Some(device_id) = invocation.device_id.as_deref()
            && !principal.allowed_devices.contains(device_id)
        {
            return Some(StructuredDenial {
                reason: format!(
                    "principal {} is not authorized for device {device_id}",
                    principal.principal_id
                ),
                denial_kind: "device_not_authorized",
                recovery_hint: "Add the target device to allowed_devices in the principal profile or Control Portal.",
                policy_revision: None,
                role: Some("operator"),
            });
        }

        if !principal
            .allowed_capabilities
            .contains(&invocation.capability)
        {
            return Some(StructuredDenial {
                reason: format!(
                    "principal {} is not authorized for capability {}",
                    principal.principal_id, invocation.capability
                ),
                denial_kind: "operation_not_granted",
                recovery_hint: "Grant this capability in the principal profile or Tetherplane Control Portal.",
                policy_revision: None,
                role: Some("operator"),
            });
        }

        if let Some(path_err) = check_paths_in_roots(invocation, &principal.allowed_directories) {
            return Some(StructuredDenial {
                reason: path_err,
                denial_kind: "path_outside_allowed_roots",
                recovery_hint: "Choose a path within the principal's allowed directories.",
                policy_revision: None,
                role: Some("operator"),
            });
        }

        None
    }
}

impl PolicyBroker for LocalPolicyBroker {
    fn evaluate(&self, invocation: &InvocationEnvelope) -> PolicyDecision {
        let allow_destructive = match self.evaluate_structured(invocation) {
            Ok(allow_destructive) => allow_destructive,
            Err(denial) => {
                return PolicyDecision::Deny {
                    reason: denial.reason,
                };
            }
        };

        if invocation.capability == "filesystem.move"
            && invocation
                .arguments
                .get("replace")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            && !allow_destructive
        {
            return PolicyDecision::RequireApproval {
                reason: "filesystem.move with replacement requires explicit approval".into(),
                approval_scope: ApprovalScope {
                    capability: invocation.capability.clone(),
                },
            };
        }

        match self.side_effect_class(&invocation.capability) {
            SideEffectClass::ReadOnly
            | SideEffectClass::LocalReversible
            | SideEffectClass::ForegroundDisruptive => PolicyDecision::Allow,
            SideEffectClass::LocalDestructive
            | SideEffectClass::ExternalMutation
            | SideEffectClass::ExternalCommunication
            | SideEffectClass::Financial
            | SideEffectClass::CredentialSensitive
            | SideEffectClass::PrivilegedSystem => {
                if allow_destructive {
                    PolicyDecision::Allow
                } else {
                    PolicyDecision::RequireApproval {
                        reason: format!(
                            "{} requires explicit approval under local policy",
                            invocation.capability
                        ),
                        approval_scope: ApprovalScope {
                            capability: invocation.capability.clone(),
                        },
                    }
                }
            }
        }
    }

    fn denial_error(&self, invocation: &InvocationEnvelope, reason: String) -> CapabilityError {
        let tool_family = tool_family_for_capability(&invocation.capability)
            .map(super::principal::ToolFamily::as_str);
        if let Err(structured) = self.evaluate_structured(invocation) {
            return CapabilityError {
                code: ErrorCode::PermissionDenied,
                message: structured.reason,
                recovery_hint: Some(structured.recovery_hint.to_owned()),
                details: json!({
                    "denial_kind": structured.denial_kind,
                    "capability": invocation.capability,
                    "tool_family": tool_family,
                    "principal_id": invocation.principal_id,
                    "device_id": invocation.device_id,
                    "policy_revision": structured.policy_revision,
                    "role": structured.role,
                }),
            };
        }

        CapabilityError {
            code: ErrorCode::PermissionDenied,
            message: reason,
            recovery_hint: Some(
                "Review device permissions in the Tetherplane Control Portal.".to_owned(),
            ),
            details: json!({
                "denial_kind": "policy_denied",
                "capability": invocation.capability,
                "tool_family": tool_family,
                "principal_id": invocation.principal_id,
                "device_id": invocation.device_id,
            }),
        }
    }
}

fn check_paths_in_roots(
    invocation: &InvocationEnvelope,
    allowed_directories: &[PathBuf],
) -> Option<String> {
    if invocation.capability.starts_with("filesystem.")
        && let Err(error) = authorize_filesystem_arguments(invocation, allowed_directories)
    {
        return Some(error.message);
    }

    if invocation.capability == "search.start"
        && let Some(root) = invocation
            .arguments
            .get("root")
            .and_then(serde_json::Value::as_str)
        && let Err(error) = authorize_path(Path::new(root), allowed_directories)
    {
        return Some(error.message);
    }

    if invocation.capability == "browser.upload"
        && let Err(error) = authorize_browser_upload(invocation, allowed_directories)
    {
        return Some(error.message);
    }

    None
}

#[allow(clippy::type_complexity)]
fn summarize_rules(
    rules: &[FilesystemRootRule],
    canonical_launch: &[PathBuf],
    canonical_principal: &[PathBuf],
    has_principal_roots: bool,
) -> (
    Vec<Value>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
    Vec<String>,
) {
    let canonical_denied: Vec<PathBuf> = rules
        .iter()
        .filter(|rule| rule.access == crate::FilesystemAccess::Denied)
        .filter_map(|rule| canonicalize_rule_root(&rule.path))
        .collect();
    let mut requested = Vec::new();
    let mut effective = Vec::new();
    let mut read_only = Vec::new();
    let mut denied = Vec::new();
    let mut expansion = Vec::new();
    for rule in rules {
        requested.push(json!({
            "path": rule.path.to_string_lossy(),
            "access": rule.access.as_str(),
        }));
        let shown = rule.path.to_string_lossy().into_owned();
        if rule.access == crate::FilesystemAccess::Denied {
            denied.push(shown);
        } else if rule_is_effective(
            rule,
            canonical_launch,
            &canonical_denied,
            canonical_principal,
            has_principal_roots,
        ) {
            effective.push(shown.clone());
            if rule.access == crate::FilesystemAccess::ReadOnly {
                read_only.push(shown);
            }
        } else {
            expansion.push(shown);
        }
    }
    (requested, effective, read_only, denied, expansion)
}

/// True effective intersection for one grant (FAM-06): launch ceiling,
/// deny ancestry and legacy principal directories must all permit it.
fn rule_is_effective(
    rule: &FilesystemRootRule,
    canonical_launch: &[PathBuf],
    canonical_denied: &[PathBuf],
    canonical_principal: &[PathBuf],
    has_principal_roots: bool,
) -> bool {
    canonicalize_rule_root(&rule.path)
        .as_ref()
        .is_some_and(|canonical| {
            canonical_launch
                .iter()
                .any(|root| path_is_under(canonical, root))
                && !canonical_denied
                    .iter()
                    .any(|denied| path_is_under(canonical, denied))
                && (!has_principal_roots
                    || canonical_principal
                        .iter()
                        .any(|root| path_is_under(canonical, root)))
        })
}

/// Every filesystem-bearing argument of an invocation with the access it
/// needs. Multi-path operations list each path so one outside entry denies
/// the whole invocation; `filesystem.move` needs write on both ends because
/// the source is deleted and the destination created.
fn filesystem_targets(invocation: &InvocationEnvelope) -> Vec<(String, FilesystemNeed)> {
    fn collect(
        targets: &mut Vec<(String, FilesystemNeed)>,
        raw: Option<&str>,
        need: FilesystemNeed,
    ) {
        if let Some(raw) = raw {
            targets.push((raw.to_owned(), need));
        }
    }
    let mut targets: Vec<(String, FilesystemNeed)> = Vec::new();
    match invocation.capability.as_str() {
        "filesystem.read" | "filesystem.list" | "filesystem.info" => {
            collect(
                &mut targets,
                invocation.arguments.get("path").and_then(Value::as_str),
                FilesystemNeed::Read,
            );
        }
        "filesystem.read_many" => {
            let listed: Vec<String> = match invocation.arguments.get("paths") {
                Some(Value::Array(paths)) => paths
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                _ => Vec::new(),
            };
            for path in listed {
                targets.push((path, FilesystemNeed::Read));
            }
            collect(
                &mut targets,
                invocation.arguments.get("path").and_then(Value::as_str),
                FilesystemNeed::Read,
            );
        }
        "filesystem.write" | "filesystem.append" | "filesystem.mkdir" | "filesystem.patch" => {
            collect(
                &mut targets,
                invocation.arguments.get("path").and_then(Value::as_str),
                FilesystemNeed::Write,
            );
        }
        "filesystem.move" => {
            collect(
                &mut targets,
                invocation.arguments.get("source").and_then(Value::as_str),
                FilesystemNeed::Write,
            );
            collect(
                &mut targets,
                invocation
                    .arguments
                    .get("destination")
                    .and_then(Value::as_str),
                FilesystemNeed::Write,
            );
        }
        "search.start" => {
            collect(
                &mut targets,
                invocation.arguments.get("root").and_then(Value::as_str),
                FilesystemNeed::Read,
            );
        }
        "browser.upload" => {
            collect(
                &mut targets,
                invocation
                    .arguments
                    .get("file_path")
                    .and_then(Value::as_str),
                FilesystemNeed::Read,
            );
        }
        _ => {}
    }
    targets
}

/// Enforces synchronized directory rules for one invocation. Returns a
/// structured denial on the first offending path (fail closed on any
/// canonicalization error, matching `authorize_path`).
fn check_sync_filesystem(
    invocation: &InvocationEnvelope,
    pset: &PrincipalPermissionSet,
    revision: u64,
    role: Option<&'static str>,
) -> Option<StructuredDenial> {
    let targets = filesystem_targets(invocation);
    if targets.is_empty() {
        return None;
    }
    // A configured rule that cannot be canonicalized must never be
    // silently dropped: losing a grant or a denial would widen access.
    // Fail closed for every filesystem target until it is fixed.
    let mut canonical_rules: Vec<FilesystemRootRule> = Vec::new();
    for rule in pset.filesystem_grants() {
        match canonicalize_rule_root(&rule.path) {
            Some(path) => canonical_rules.push(FilesystemRootRule {
                path,
                access: rule.access,
            }),
            None => {
                return Some(StructuredDenial {
                    reason: format!(
                        "configured filesystem rule {} cannot be resolved on this device; access is denied until the rule is corrected (revision {revision})",
                        rule.path.display()
                    ),
                    denial_kind: "filesystem_rule_unresolvable",
                    recovery_hint: "Correct or remove the unresolvable filesystem rule in the Tetherplane Control Portal.",
                    policy_revision: Some(revision),
                    role,
                });
            }
        }
    }
    for (raw, need) in &targets {
        let path = Path::new(raw);
        let canonical = match canonicalize_candidate(path) {
            Ok(canonical) => canonical,
            Err(error) => {
                return Some(StructuredDenial {
                    reason: error.message,
                    denial_kind: "path_outside_allowed_roots",
                    recovery_hint: "Use a path within the identity's permitted filesystem roots.",
                    policy_revision: Some(revision),
                    role,
                });
            }
        };
        if let Err(kind) = pset.evaluate_filesystem_path(&canonical, &canonical_rules, *need) {
            let (reason, hint) = match kind {
                FilesystemDenialKind::ExplicitlyDenied => (
                    format!(
                        "path {} is explicitly denied by synchronized filesystem policy (revision {revision})",
                        path.display()
                    ),
                    "Remove the explicit deny rule for this directory in the Tetherplane Control Portal, or choose a different directory.",
                ),
                FilesystemDenialKind::ReadOnly => (
                    format!(
                        "path {} is read-only under synchronized filesystem policy (revision {revision}); write access is denied",
                        path.display()
                    ),
                    "Grant read & write access to this directory in the Tetherplane Control Portal to allow changes.",
                ),
                FilesystemDenialKind::OutsideAllowedRoots => (
                    format!(
                        "path {} is outside the synchronized filesystem roots (revision {revision})",
                        path.display()
                    ),
                    "Grant this directory in the Filesystem Permissions section of the Tetherplane Control Portal.",
                ),
            };
            return Some(StructuredDenial {
                reason,
                denial_kind: kind.as_str(),
                recovery_hint: hint,
                policy_revision: Some(revision),
                role,
            });
        }
    }
    None
}

/// Canonical form of a configured rule root. Existing roots are fully
/// canonicalized (links resolved); missing roots resolve through their
/// nearest existing ancestor so grants for folders created later still
/// compare correctly. Unresolvable roots yield `None` and are ignored,
/// which fails closed because no path can match them.
fn canonicalize_rule_root(root: &Path) -> Option<PathBuf> {
    if let Err(_error) = validate_raw_path(root) {
        return None;
    }
    let absolute = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(root)
    };
    resolve_candidate(&absolute).ok()
}

/// Canonical form of a requested candidate path, with hostile raw forms
/// (traversal, alternate data streams, device namespaces) rejected first.
fn canonicalize_candidate(path: &Path) -> Result<PathBuf, CapabilityError> {
    validate_raw_path(path)?;
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(permission_denied(
            path,
            "parent traversal is not authorized",
        ));
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| provider_failure("resolve current directory", &error))?
            .join(path)
    };
    resolve_candidate(&absolute)
}

/// Rejects path spellings that canonical prefix checks cannot govern:
/// NTFS alternate data streams (`name:stream`) and Windows device
/// namespaces (`\\.\`, `\\?\`, `\\Device\`). UNC share roots remain
/// allowed and are governed by the normal canonical prefix checks.
fn validate_raw_path(path: &Path) -> Result<(), CapabilityError> {
    let raw = path.to_string_lossy();
    let upper = raw.to_uppercase();
    if upper.starts_with("\\\\.\\")
        || upper.starts_with("\\\\?\\")
        || upper.starts_with("\\\\DEVICE\\")
        || upper.starts_with("\\DEVICE\\")
        || upper.starts_with("GLOBALROOT")
    {
        return Err(permission_denied(
            path,
            "windows device namespace paths are not authorized",
        ));
    }
    for component in path.components() {
        if let Component::Normal(name) = component
            && name.to_string_lossy().contains(':')
        {
            return Err(permission_denied(
                path,
                "alternate data streams are not authorized",
            ));
        }
        #[cfg(windows)]
        if let Component::Prefix(prefix) = component {
            use std::path::Prefix;
            if matches!(
                prefix.kind(),
                Prefix::DeviceNS(_)
                    | Prefix::Verbatim(_)
                    | Prefix::VerbatimDisk(_)
                    | Prefix::VerbatimUNC(_, _)
            ) {
                return Err(permission_denied(
                    path,
                    "windows device namespace paths are not authorized",
                ));
            }
        }
    }
    Ok(())
}

/// Drives the dashboard can offer as one-tap grants. Windows enumerates
/// present drive letters; other platforms expose the filesystem root.
#[must_use]
pub fn available_drives() -> Vec<String> {
    #[cfg(windows)]
    {
        let mut drives = Vec::new();
        for letter in b'A'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            if Path::new(&root).exists() {
                drives.push(root);
            }
        }
        drives
    }
    #[cfg(not(windows))]
    {
        vec!["/".to_owned()]
    }
}

fn authorize_filesystem_arguments(
    invocation: &InvocationEnvelope,
    allowed_directories: &[PathBuf],
) -> Result<(), CapabilityError> {
    for key in ["path", "source", "destination"] {
        if let Some(path) = invocation
            .arguments
            .get(key)
            .and_then(serde_json::Value::as_str)
        {
            authorize_path(Path::new(path), allowed_directories)?;
        }
    }

    if let Some(paths) = invocation
        .arguments
        .get("paths")
        .and_then(serde_json::Value::as_array)
    {
        for path in paths.iter().filter_map(serde_json::Value::as_str) {
            authorize_path(Path::new(path), allowed_directories)?;
        }
    }

    Ok(())
}

fn authorize_browser_upload(
    invocation: &InvocationEnvelope,
    allowed_directories: &[PathBuf],
) -> Result<(), CapabilityError> {
    if let Some(path) = invocation
        .arguments
        .get("file_path")
        .and_then(serde_json::Value::as_str)
    {
        authorize_path(Path::new(path), allowed_directories)?;
    }
    Ok(())
}

fn classify_capability(capability: &str) -> SideEffectClass {
    if capability.starts_with("desktop.physical_") {
        return SideEffectClass::ForegroundDisruptive;
    }

    if matches!(
        capability,
        "filesystem.read" | "filesystem.info" | "filesystem.list" | "device.status"
    ) {
        return SideEffectClass::ReadOnly;
    }

    SideEffectClass::LocalReversible
}

/// Resolves a candidate path and verifies it remains inside an allowed directory.
///
/// # Errors
///
/// Returns `permission_denied` when the candidate escapes the allowed roots and
/// `provider_failure` when canonicalization cannot be completed safely.
pub fn authorize_path(
    path: &Path,
    allowed_directories: &[PathBuf],
) -> Result<PathBuf, CapabilityError> {
    let resolved = canonicalize_candidate(path)?;

    for allowed in allowed_directories {
        let Ok(root) = fs::canonicalize(allowed) else {
            continue;
        };
        if resolved.starts_with(&root) {
            return Ok(resolved);
        }
    }

    Err(permission_denied(
        path,
        "path resolves outside configured allowed directories",
    ))
}

fn resolve_candidate(path: &Path) -> Result<PathBuf, CapabilityError> {
    if path.exists() {
        return fs::canonicalize(path)
            .map_err(|error| provider_failure("canonicalize existing path", &error));
    }

    let mut ancestor = path.to_path_buf();
    let mut suffix: Vec<OsString> = Vec::new();

    while !ancestor.exists() {
        let Some(name) = ancestor.file_name().map(OsString::from) else {
            return Err(permission_denied(
                path,
                "path has no existing canonical parent",
            ));
        };
        suffix.push(name);
        if !ancestor.pop() {
            return Err(permission_denied(
                path,
                "path has no existing canonical parent",
            ));
        }
    }

    let mut resolved = fs::canonicalize(&ancestor)
        .map_err(|error| provider_failure("canonicalize parent path", &error))?;
    for component in suffix.into_iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

fn permission_denied(path: &Path, reason: &str) -> CapabilityError {
    CapabilityError {
        code: ErrorCode::PermissionDenied,
        message: reason.into(),
        recovery_hint: None,
        details: json!({ "path": path.to_string_lossy() }),
    }
}

fn provider_failure(context: &str, error: &std::io::Error) -> CapabilityError {
    CapabilityError {
        code: ErrorCode::ProviderFailure,
        message: format!("{context}: {error}"),
        recovery_hint: None,
        details: json!({}),
    }
}
