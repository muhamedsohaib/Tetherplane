use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolFamily {
    Device,
    Files,
    Process,
    Browser,
    Desktop,
    Batch,
}

impl ToolFamily {
    pub const ALL: [Self; 6] = [
        Self::Device,
        Self::Files,
        Self::Process,
        Self::Browser,
        Self::Desktop,
        Self::Batch,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Files => "files",
            Self::Process => "process",
            Self::Browser => "browser",
            Self::Desktop => "desktop",
            Self::Batch => "batch",
        }
    }

    #[must_use]
    pub fn all_set() -> BTreeSet<Self> {
        BTreeSet::from(Self::ALL)
    }
}

#[must_use]
pub fn tool_family_for_capability(capability: &str) -> Option<ToolFamily> {
    let namespace = capability.split_once('.').map_or(capability, |(ns, _)| ns);
    match namespace {
        "device" | "job" | "audit" => Some(ToolFamily::Device),
        "filesystem" | "search" | "files" => Some(ToolFamily::Files),
        "process" => Some(ToolFamily::Process),
        "browser" => Some(ToolFamily::Browser),
        "desktop" => Some(ToolFamily::Desktop),
        "batch" => Some(ToolFamily::Batch),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalRole {
    Owner,
    #[default]
    Operator,
}

impl PrincipalRole {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Operator => "operator",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalAuthentication {
    LocalProcessBinding,
    OwnerPairedUniversal,
    RelaySynchronized,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PrincipalProfile {
    pub principal_id: String,
    pub authentication: PrincipalAuthentication,
    #[serde(default)]
    pub allowed_devices: BTreeSet<String>,
    #[serde(default)]
    pub allowed_capabilities: BTreeSet<String>,
    #[serde(default, alias = "allowed_roots")]
    pub allowed_directories: Vec<PathBuf>,
}

fn default_profile_id() -> String {
    "universal".to_owned()
}

fn default_revision() -> u64 {
    1
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CapabilityDenialKind {
    ExplicitDeny,
    FamilyRevoked,
    OperationNotGranted,
}

impl CapabilityDenialKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitDeny => "explicit_deny",
            Self::FamilyRevoked => "family_revoked",
            Self::OperationNotGranted => "operation_not_granted",
        }
    }
}

/// Access level granted for one filesystem root.
///
/// Serialized with the relay's TypeScript model; unknown values must fail
/// closed at the relay validation layer rather than default to a grant.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FilesystemAccess {
    ReadOnly,
    ReadWrite,
    Denied,
}

impl FilesystemAccess {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::ReadWrite => "read_write",
            Self::Denied => "denied",
        }
    }
}

/// Whether directory rules restrict access at all. `Restricted` with an
/// empty grant set means every filesystem path is denied; revoking the
/// last grant therefore never widens access. Only an explicit
/// owner action switches back to `Unrestricted`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FilesystemMode {
    #[default]
    Unrestricted,
    Restricted,
}

impl FilesystemMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unrestricted => "unrestricted",
            Self::Restricted => "restricted",
        }
    }
}

/// One directory-level grant. `path` is interpreted on the target device;
/// the agent canonicalizes it before any prefix comparison.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FilesystemRootRule {
    pub path: PathBuf,
    pub access: FilesystemAccess,
}

/// Whether an operation only reads or also mutates the filesystem.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilesystemNeed {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilesystemDenialKind {
    ExplicitlyDenied,
    ReadOnly,
    OutsideAllowedRoots,
}

impl FilesystemDenialKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitlyDenied => "filesystem_explicitly_denied",
            Self::ReadOnly => "filesystem_read_only",
            Self::OutsideAllowedRoots => "path_outside_allowed_roots",
        }
    }
}

/// Component-aware prefix test. On Windows the comparison is
/// case-insensitive (NTFS semantics); elsewhere it is exact.
#[must_use]
pub fn path_is_under(path: &Path, root: &Path) -> bool {
    let mut path_components = path.components();
    for root_component in root.components() {
        let Some(component) = path_components.next() else {
            return false;
        };
        if !components_equal(&component, &root_component) {
            return false;
        }
    }
    true
}

fn components_equal(left: &Component<'_>, right: &Component<'_>) -> bool {
    #[cfg(windows)]
    {
        left.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Stable map key for one rule path; Windows paths compare case-insensitively.
#[must_use]
pub fn filesystem_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        raw.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        // Relay and agent may disagree on case for Windows-style paths the
        // owner typed; the device enforces with true OS semantics, so the
        // key is only for de-duplication, never for authorization.
        if raw.len() >= 2 && raw.as_bytes()[1] == b':' {
            raw.to_lowercase()
        } else {
            raw
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PrincipalPermissionSet {
    pub principal_id: String,
    #[serde(default)]
    pub role: PrincipalRole,
    #[serde(default = "default_profile_id")]
    pub profile_id: String,
    #[serde(default)]
    pub universal_permissions: bool,
    #[serde(default)]
    pub allowed_families: BTreeSet<ToolFamily>,
    #[serde(default)]
    pub denied_families: BTreeSet<ToolFamily>,
    #[serde(default)]
    pub allowed_capabilities: BTreeSet<String>,
    #[serde(default)]
    pub denied_capabilities: BTreeSet<String>,
    #[serde(default)]
    pub allowed_roots: Vec<PathBuf>,
    /// Explicitly excluded roots. Any denied ancestor blocks access even
    /// when a broader (or more specific) grant would otherwise allow it.
    #[serde(default)]
    pub denied_roots: Vec<PathBuf>,
    /// Directory-level rules with read-only / read-write / denied levels.
    /// When empty, `allowed_roots`/`denied_roots` carry the legacy meaning;
    /// when all three are empty the set is unrestricted within the
    /// device's launch-time ceiling.
    #[serde(default)]
    pub filesystem_rules: Vec<FilesystemRootRule>,
    /// Explicit unrestricted vs restricted mode. Defaults to unrestricted
    /// for pre-feature policies; any stored grant also implies restricted
    /// (see `filesystem_is_restricted`).
    #[serde(default)]
    pub filesystem_mode: FilesystemMode,
    #[serde(default)]
    pub allow_destructive: bool,
}

impl PrincipalPermissionSet {
    #[must_use]
    pub fn universal_owner(principal_id: impl Into<String>) -> Self {
        Self {
            principal_id: principal_id.into(),
            role: PrincipalRole::Owner,
            profile_id: "universal".to_owned(),
            universal_permissions: true,
            allowed_families: ToolFamily::all_set(),
            denied_families: BTreeSet::new(),
            allowed_capabilities: BTreeSet::new(),
            denied_capabilities: BTreeSet::new(),
            allowed_roots: Vec::new(),
            denied_roots: Vec::new(),
            filesystem_rules: Vec::new(),
            filesystem_mode: FilesystemMode::Unrestricted,
            allow_destructive: true,
        }
    }

    /// Merged directory rules: explicit `filesystem_rules` win per path,
    /// legacy `allowed_roots` become read/write grants and legacy
    /// `denied_roots` become denied rules.
    #[must_use]
    pub fn filesystem_grants(&self) -> Vec<FilesystemRootRule> {
        let mut by_key: BTreeMap<String, FilesystemRootRule> = BTreeMap::new();
        for root in &self.allowed_roots {
            by_key.insert(
                filesystem_path_key(root),
                FilesystemRootRule {
                    path: root.clone(),
                    access: FilesystemAccess::ReadWrite,
                },
            );
        }
        for root in &self.denied_roots {
            by_key.insert(
                filesystem_path_key(root),
                FilesystemRootRule {
                    path: root.clone(),
                    access: FilesystemAccess::Denied,
                },
            );
        }
        for rule in &self.filesystem_rules {
            by_key.insert(filesystem_path_key(&rule.path), rule.clone());
        }
        by_key.into_values().collect()
    }

    /// True when directory rules restrict access: explicit restricted
    /// mode (even with zero grants — an empty allowlist denies all) or
    /// any stored grant. Otherwise the legacy universal meaning applies:
    /// unrestricted within the launch ceiling.
    #[must_use]
    pub fn filesystem_is_restricted(&self) -> bool {
        self.filesystem_mode == FilesystemMode::Restricted || !self.filesystem_grants().is_empty()
    }

    /// Evaluates one already-canonicalized candidate path against this
    /// set's directory rules. Denied ancestors always win; otherwise the
    /// longest matching grant governs read-only vs read-write.
    ///
    /// # Errors
    ///
    /// Returns the denial kind when the path is explicitly denied, under a
    /// read-only grant but write access is needed, or outside every grant
    /// while the set is restricted.
    pub fn evaluate_filesystem_path(
        &self,
        canonical_path: &Path,
        canonical_rules: &[FilesystemRootRule],
        need: FilesystemNeed,
    ) -> Result<(), FilesystemDenialKind> {
        for rule in canonical_rules {
            if rule.access == FilesystemAccess::Denied && path_is_under(canonical_path, &rule.path)
            {
                return Err(FilesystemDenialKind::ExplicitlyDenied);
            }
        }
        // In restricted mode an empty (or deny-only) allowlist denies
        // everything; revoking the last grant must not widen access.
        // Only unrestricted mode treats deny-only rules as exclusions.
        if !self.filesystem_is_restricted() {
            return Ok(());
        }
        if !canonical_rules
            .iter()
            .any(|rule| rule.access != FilesystemAccess::Denied)
        {
            return Err(FilesystemDenialKind::OutsideAllowedRoots);
        }
        let mut best: Option<&FilesystemRootRule> = None;
        for rule in canonical_rules {
            if rule.access == FilesystemAccess::Denied {
                continue;
            }
            if path_is_under(canonical_path, &rule.path)
                && best.is_none_or(|current| {
                    rule.path.components().count() > current.path.components().count()
                })
            {
                best = Some(rule);
            }
        }
        let Some(grant) = best else {
            return Err(FilesystemDenialKind::OutsideAllowedRoots);
        };
        if need == FilesystemNeed::Write && grant.access == FilesystemAccess::ReadOnly {
            return Err(FilesystemDenialKind::ReadOnly);
        }
        Ok(())
    }

    /// Evaluates whether `capability` is granted for this principal permission set.
    ///
    /// # Errors
    ///
    /// Returns [`CapabilityDenialKind`] when the capability or its tool family is
    /// explicitly denied, revoked, or not granted.
    pub fn evaluate_capability(&self, capability: &str) -> Result<(), CapabilityDenialKind> {
        if self.denied_capabilities.contains(capability) {
            return Err(CapabilityDenialKind::ExplicitDeny);
        }

        let family = tool_family_for_capability(capability);
        if let Some(family) = family
            && self.denied_families.contains(&family)
        {
            return Err(CapabilityDenialKind::ExplicitDeny);
        }

        if self.allowed_capabilities.contains(capability) {
            return Ok(());
        }

        if let Some(family) = family
            && self.allowed_families.contains(&family)
        {
            return Ok(());
        }

        if self.universal_permissions {
            return Ok(());
        }

        if self.role == PrincipalRole::Owner
            && let Some(family) = family
            && !self.allowed_families.contains(&family)
        {
            return Err(CapabilityDenialKind::FamilyRevoked);
        }

        Err(CapabilityDenialKind::OperationNotGranted)
    }
}

pub const RESERVED_NON_OWNER_PRINCIPAL_PREFIXES: [&str; 6] = [
    "operator:",
    "external:",
    "guest:",
    "unpaired:",
    "service:",
    "client:",
];

#[must_use]
pub fn has_non_owner_principal_prefix(principal_id: &str) -> bool {
    let lower = principal_id.trim().to_ascii_lowercase();
    RESERVED_NON_OWNER_PRINCIPAL_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SynchronizedDevicePolicy {
    pub device_id: String,
    pub owner_account_id: String,
    pub owner_principal_id: String,
    #[serde(default = "default_revision")]
    pub revision: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default)]
    pub updated_by: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub emergency_lockdown: bool,
    pub owner_policy: PrincipalPermissionSet,
    #[serde(default)]
    pub operator_policies: BTreeMap<String, PrincipalPermissionSet>,
}

impl SynchronizedDevicePolicy {
    #[must_use]
    pub fn universal_for_owner(
        device_id: impl Into<String>,
        owner_account_id: impl Into<String>,
        owner_principal_id: impl Into<String>,
    ) -> Self {
        let device_id = device_id.into();
        let owner_account_id = owner_account_id.into();
        let owner_principal_id = owner_principal_id.into();
        Self {
            device_id,
            owner_account_id,
            owner_principal_id: owner_principal_id.clone(),
            revision: 1,
            updated_at_ms: 0,
            updated_by: owner_principal_id.clone(),
            reason: "Universal default permissions assigned to owner-paired device".to_owned(),
            emergency_lockdown: false,
            owner_policy: PrincipalPermissionSet::universal_owner(owner_principal_id),
            operator_policies: BTreeMap::new(),
        }
    }

    /// Validates structural and principal-role invariants for synchronized policies.
    ///
    /// # Errors
    ///
    /// Returns an error description if revision is 0, owner identity fields use a
    /// reserved non-owner prefix or mismatch, or operator entries collide with owner
    /// identities or attempt role escalation.
    pub fn validate_invariants(&self) -> Result<(), String> {
        if self.revision == 0 {
            return Err("synchronized policy revision must be >= 1".to_owned());
        }
        if self.device_id.trim().is_empty() {
            return Err("synchronized policy device_id must not be empty".to_owned());
        }
        if self.owner_account_id.trim().is_empty() || self.owner_principal_id.trim().is_empty() {
            return Err(
                "synchronized policy owner_account_id and owner_principal_id must not be empty"
                    .to_owned(),
            );
        }
        if has_non_owner_principal_prefix(&self.owner_principal_id) {
            return Err(format!(
                "owner_principal_id '{}' uses a reserved non-owner prefix",
                self.owner_principal_id
            ));
        }
        if self.owner_policy.role != PrincipalRole::Owner {
            return Err("owner_policy role must be 'owner'".to_owned());
        }
        if self.owner_policy.principal_id != self.owner_principal_id {
            return Err(format!(
                "owner_policy.principal_id '{}' must match owner_principal_id '{}'",
                self.owner_policy.principal_id, self.owner_principal_id
            ));
        }

        let canonical_owner = format!("human:{}", self.owner_account_id);
        for (key, op_policy) in &self.operator_policies {
            if key == &self.owner_principal_id || key == &canonical_owner {
                return Err(format!(
                    "operator policy principal '{key}' cannot collide with owner identity"
                ));
            }
            if op_policy.role != PrincipalRole::Operator {
                return Err(format!("operator policy '{key}' must have role 'operator'"));
            }
            if &op_policy.principal_id != key {
                return Err(format!(
                    "operator policy key '{key}' does not match principal_id '{}'",
                    op_policy.principal_id
                ));
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn resolve_principal(&self, principal_id: Option<&str>) -> Option<&PrincipalPermissionSet> {
        let principal_id = principal_id?;
        let canonical_owner = format!("human:{}", self.owner_account_id);
        if let Some(op_policy) = self.operator_policies.get(principal_id) {
            if principal_id == self.owner_principal_id
                || principal_id == canonical_owner
                || op_policy.role != PrincipalRole::Operator
                || op_policy.principal_id != principal_id
            {
                return None;
            }
            return Some(op_policy);
        }

        if has_non_owner_principal_prefix(principal_id)
            || has_non_owner_principal_prefix(&self.owner_principal_id)
            || has_non_owner_principal_prefix(&self.owner_policy.principal_id)
            || self.owner_policy.role != PrincipalRole::Owner
            || self.owner_policy.principal_id != self.owner_principal_id
        {
            return None;
        }

        if principal_id == self.owner_principal_id || principal_id == canonical_owner {
            return Some(&self.owner_policy);
        }

        None
    }
}
