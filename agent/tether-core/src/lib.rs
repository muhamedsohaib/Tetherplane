#![forbid(unsafe_code)]

mod batch;
mod budget;
mod envelope;
mod error;
mod handles;
mod ownership;
mod policy;
mod principal;
mod provider;
mod router;

pub use budget::{BudgetedItems, BudgetedText, ContinuationCursor, ResponseBudget};
pub use envelope::{
    Actor, ActorKind, InvocationEnvelope, ResponseMode, ResultEnvelope, ResultStatus, Timing,
    VerificationStatus,
};
pub use error::{CapabilityError, CapabilityState, ErrorCode};
pub use handles::HandleRegistry;
pub use ownership::{ResourceKey, ResourceOrigin, TrustedOwnershipRegistry};
pub use policy::{
    ApprovalScope, LocalPolicyBroker, LocalPolicyConfig, PolicyBroker, PolicyDecision,
    SideEffectClass, authorize_path, available_drives,
};
pub use principal::{
    CapabilityDenialKind, FilesystemAccess, FilesystemDenialKind, FilesystemMode, FilesystemNeed,
    FilesystemRootRule, PrincipalAuthentication, PrincipalPermissionSet, PrincipalProfile,
    PrincipalRole, RESERVED_NON_OWNER_PRINCIPAL_PREFIXES, SynchronizedDevicePolicy, ToolFamily,
    filesystem_path_key, has_non_owner_principal_prefix, path_is_under, tool_family_for_capability,
};
pub use provider::{CapabilityProvider, ProviderResult};
pub use router::CapabilityRouter;

pub const CRATE_NAME: &str = "tether-core";
