//! Filesystem Access Manager enforcement tests (mandatory matrix 1-15).
//! Linux run in Codespaces: proves Rust policy logic only; Windows-specific
//! canonicalization (case, junctions, 8.3, ADS) is covered by the separate
//! executable Windows acceptance plan, not by these tests.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tempfile::TempDir;
use tether_core::{
    Actor, ActorKind, CapabilityError, CapabilityProvider, CapabilityRouter, ErrorCode,
    FilesystemAccess, FilesystemMode, FilesystemRootRule, InvocationEnvelope, LocalPolicyBroker,
    LocalPolicyConfig, PolicyBroker, PolicyDecision, PrincipalAuthentication,
    PrincipalPermissionSet, PrincipalProfile, PrincipalRole, ProviderResult, ResponseMode,
    ResultStatus, SynchronizedDevicePolicy, ToolFamily, VerificationStatus, authorize_path,
};
use uuid::Uuid;

fn invocation(
    principal_id: Option<&str>,
    device_id: Option<&str>,
    capability: &str,
    arguments: Value,
) -> InvocationEnvelope {
    InvocationEnvelope {
        protocol_version: "1.0".into(),
        request_id: Uuid::new_v4(),
        device_id: device_id.map(str::to_owned),
        principal_id: principal_id.map(str::to_owned),
        job_id: None,
        capability: capability.into(),
        arguments,
        actor: Actor {
            id: "fs-test".into(),
            kind: ActorKind::AiClient,
        },
        session_id: None,
        response_mode: ResponseMode::Compact,
        idempotency_key: None,
        preconditions: vec![],
        expectations: vec![],
    }
}

fn rule(path: &Path, access: FilesystemAccess) -> FilesystemRootRule {
    FilesystemRootRule {
        path: path.to_path_buf(),
        access,
    }
}

/// Owner policy whose filesystem access is governed by `rules`.
/// Rules imply restricted mode; an empty set is explicitly unrestricted.
fn owner_policy_with_rules(rules: Vec<FilesystemRootRule>) -> PrincipalPermissionSet {
    let mode = if rules.is_empty() {
        FilesystemMode::Unrestricted
    } else {
        FilesystemMode::Restricted
    };
    PrincipalPermissionSet {
        principal_id: "human:owner".into(),
        role: PrincipalRole::Owner,
        profile_id: "custom".into(),
        universal_permissions: true,
        allowed_families: ToolFamily::all_set(),
        denied_families: BTreeSet::new(),
        allowed_capabilities: BTreeSet::new(),
        denied_capabilities: BTreeSet::new(),
        allowed_roots: rules
            .iter()
            .filter(|r| r.access != FilesystemAccess::Denied)
            .map(|r| r.path.clone())
            .collect(),
        denied_roots: rules
            .iter()
            .filter(|r| r.access == FilesystemAccess::Denied)
            .map(|r| r.path.clone())
            .collect(),
        filesystem_rules: rules,
        filesystem_mode: mode,
        allow_destructive: true,
    }
}

fn sync_policy(revision: u64, owner: PrincipalPermissionSet) -> SynchronizedDevicePolicy {
    SynchronizedDevicePolicy {
        device_id: "Leno".into(),
        owner_account_id: "account-owner".into(),
        owner_principal_id: "human:owner".into(),
        revision,
        updated_at_ms: 0,
        updated_by: "human:owner".into(),
        reason: "fs test".into(),
        emergency_lockdown: false,
        owner_policy: owner,
        operator_policies: BTreeMap::new(),
    }
}

fn broker(launch_root: &Path, policy: SynchronizedDevicePolicy) -> LocalPolicyBroker {
    let broker = LocalPolicyBroker::new(LocalPolicyConfig::new(vec![launch_root.to_path_buf()]));
    broker.set_synchronized_policy(Some(policy));
    broker
}

struct EchoFs;

#[async_trait]
impl CapabilityProvider for EchoFs {
    fn namespace(&self) -> &'static str {
        "filesystem"
    }
    async fn execute(&self, inv: &InvocationEnvelope) -> Result<ProviderResult, CapabilityError> {
        Ok(ProviderResult {
            data: json!({ "capability": inv.capability }),
            delta: None,
            verification: VerificationStatus::Verified,
        })
    }
}

fn owner_read(broker: &LocalPolicyBroker, path: &Path) -> PolicyDecision {
    broker.evaluate(&invocation(
        Some("human:owner"),
        Some("Leno"),
        "filesystem.read",
        json!({ "path": path }),
    ))
}

// 1. Directory grants.
#[test]
fn directory_grant_allows_inside_and_denies_sibling() {
    let temp = TempDir::new().unwrap();
    let granted = temp.path().join("granted");
    let sibling = temp.path().join("sibling");
    fs::create_dir_all(&granted).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    let inside = granted.join("a.txt");
    let outside = sibling.join("b.txt");
    fs::write(&inside, "a").unwrap();
    fs::write(&outside, "b").unwrap();

    let b = broker(
        temp.path(),
        sync_policy(
            2,
            owner_policy_with_rules(vec![rule(&granted, FilesystemAccess::ReadWrite)]),
        ),
    );
    assert_eq!(owner_read(&b, &inside), PolicyDecision::Allow);
    assert!(matches!(
        owner_read(&b, &outside),
        PolicyDecision::Deny { .. }
    ));
}

// 2. Read-only enforcement: reads pass, every write shape is denied outright.
#[test]
fn read_only_root_allows_reads_and_denies_all_write_shapes() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("docs");
    fs::create_dir_all(&root).unwrap();
    let file = root.join("a.txt");
    fs::write(&file, "a").unwrap();
    let b = broker(
        temp.path(),
        sync_policy(
            2,
            owner_policy_with_rules(vec![rule(&root, FilesystemAccess::ReadOnly)]),
        ),
    );

    assert_eq!(owner_read(&b, &file), PolicyDecision::Allow);
    for (cap, args) in [
        ("filesystem.write", json!({ "path": file, "content": "x" })),
        ("filesystem.append", json!({ "path": file, "content": "x" })),
        ("filesystem.mkdir", json!({ "path": root.join("new") })),
        (
            "filesystem.patch",
            json!({ "path": file, "old": "a", "new": "b" }),
        ),
        (
            "filesystem.move",
            json!({ "source": file, "destination": root.join("moved.txt") }),
        ),
    ] {
        let decision = b.evaluate(&invocation(Some("human:owner"), Some("Leno"), cap, args));
        assert!(
            matches!(decision, PolicyDecision::Deny { .. }),
            "{cap} on a read-only root must be Deny, got {decision:?}"
        );
    }
}

// 3. Write authorization under a read/write grant.
#[test]
fn read_write_grant_authorizes_writes() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("work");
    fs::create_dir_all(&root).unwrap();
    let file = root.join("a.txt");
    fs::write(&file, "a").unwrap();
    let b = broker(
        temp.path(),
        sync_policy(
            2,
            owner_policy_with_rules(vec![rule(&root, FilesystemAccess::ReadWrite)]),
        ),
    );
    let decision = b.evaluate(&invocation(
        Some("human:owner"),
        Some("Leno"),
        "filesystem.write",
        json!({ "path": file, "content": "x" }),
    ));
    assert_eq!(decision, PolicyDecision::Allow);
}

// 4. Explicit exclusions override inherited grants.
#[test]
fn explicit_deny_overrides_broader_grant() {
    let temp = TempDir::new().unwrap();
    let data = temp.path().join("data");
    let secrets = data.join("secrets");
    fs::create_dir_all(&secrets).unwrap();
    let public = data.join("public.txt");
    let secret = secrets.join("key.txt");
    fs::write(&public, "p").unwrap();
    fs::write(&secret, "s").unwrap();
    let b = broker(
        temp.path(),
        sync_policy(
            2,
            owner_policy_with_rules(vec![
                rule(&data, FilesystemAccess::ReadWrite),
                rule(&secrets, FilesystemAccess::Denied),
            ]),
        ),
    );
    assert_eq!(owner_read(&b, &public), PolicyDecision::Allow);
    let denied = owner_read(&b, &secret);
    match &denied {
        PolicyDecision::Deny { reason } => {
            assert!(reason.contains("denied"), "unexpected reason: {reason}");
        }
        other => panic!("expected Deny for excluded directory, got {other:?}"),
    }
    // Deny also wins when the grant is more specific than the exclusion.
    let b2 = broker(
        temp.path(),
        sync_policy(
            3,
            owner_policy_with_rules(vec![
                rule(&secrets, FilesystemAccess::ReadWrite),
                rule(&data, FilesystemAccess::Denied),
            ]),
        ),
    );
    assert!(matches!(
        owner_read(&b2, &secret),
        PolicyDecision::Deny { .. }
    ));
}

// 5. Access outside permitted roots and outside the launch ceiling.
#[test]
fn outside_sync_roots_and_outside_launch_ceiling_are_denied() {
    let temp = TempDir::new().unwrap();
    let granted = temp.path().join("granted");
    fs::create_dir_all(&granted).unwrap();
    let inside = granted.join("a.txt");
    fs::write(&inside, "a").unwrap();
    let b = broker(
        temp.path(),
        sync_policy(
            2,
            owner_policy_with_rules(vec![rule(&granted, FilesystemAccess::ReadWrite)]),
        ),
    );
    let outside_sync = temp.path().join("other.txt");
    fs::write(&outside_sync, "o").unwrap();
    assert!(matches!(
        owner_read(&b, &outside_sync),
        PolicyDecision::Deny { .. }
    ));

    // Even with unrestricted synchronized policy, the launch ceiling binds.
    let launch = temp.path().join("launch");
    fs::create_dir_all(&launch).unwrap();
    let ceiling_file = launch.join("ok.txt");
    fs::write(&ceiling_file, "ok").unwrap();
    let unrestricted = broker(&launch, sync_policy(2, owner_policy_with_rules(vec![])));
    assert_eq!(
        owner_read(&unrestricted, &ceiling_file),
        PolicyDecision::Allow
    );
    assert!(matches!(
        owner_read(&unrestricted, &inside),
        PolicyDecision::Deny { .. }
    ));
}

#[cfg(unix)]
fn create_dir_link(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}
#[cfg(windows)]
fn create_dir_link(target: &Path, link: &Path) {
    if std::os::windows::fs::symlink_dir(target, link).is_ok() {
        return;
    }
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status()
        .unwrap();
    assert!(status.success());
}

// 6. Path traversal and link-based escapes, plus ADS / device namespaces.
#[test]
fn traversal_symlink_ads_and_device_paths_cannot_escape() {
    let temp = TempDir::new().unwrap();
    let allowed = temp.path().join("allowed");
    let outside = temp.path().join("outside");
    fs::create_dir_all(&allowed).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "secret").unwrap();

    let escaped = allowed.join("..").join("secret.txt");
    assert_eq!(
        authorize_path(&escaped, std::slice::from_ref(&allowed))
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    let link = allowed.join("escape");
    create_dir_link(&outside, &link);
    assert_eq!(
        authorize_path(&link.join("secret.txt"), std::slice::from_ref(&allowed))
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    // Alternate data streams and Windows device namespaces are never authorized.
    for hostile in [
        "file.txt:hidden",
        "C:\\data\\file.txt:$DATA",
        "\\\\.\\C:\\data\\file.txt",
        "\\\\?\\C:\\data\\file.txt",
    ] {
        assert_eq!(
            authorize_path(Path::new(hostile), std::slice::from_ref(&allowed))
                .unwrap_err()
                .code,
            ErrorCode::PermissionDenied,
            "{hostile} must be denied"
        );
    }
}

// 7. Multi-path operations and batch authorization.
#[tokio::test]
async fn multi_path_move_and_batch_children_are_each_authorized() {
    let temp = TempDir::new().unwrap();
    let granted = temp.path().join("granted");
    fs::create_dir_all(&granted).unwrap();
    let inside = granted.join("a.txt");
    let inside2 = granted.join("b.txt");
    fs::write(&inside, "a").unwrap();
    fs::write(&inside2, "b").unwrap();
    let outside = temp.path().join("outside.txt");
    fs::write(&outside, "o").unwrap();
    let b = broker(
        temp.path(),
        sync_policy(
            2,
            owner_policy_with_rules(vec![rule(&granted, FilesystemAccess::ReadWrite)]),
        ),
    );

    let read_many = b.evaluate(&invocation(
        Some("human:owner"),
        Some("Leno"),
        "filesystem.read_many",
        json!({ "paths": [inside.clone(), outside.clone()] }),
    ));
    assert!(
        matches!(read_many, PolicyDecision::Deny { .. }),
        "one outside path poisons read_many"
    );

    let move_out = b.evaluate(&invocation(
        Some("human:owner"),
        Some("Leno"),
        "filesystem.move",
        json!({ "source": inside.clone(), "destination": outside }),
    ));
    assert!(matches!(move_out, PolicyDecision::Deny { .. }));

    // Search roots obey the same boundary.
    let search_out = b.evaluate(&invocation(
        Some("human:owner"),
        Some("Leno"),
        "search.start",
        json!({ "root": temp.path(), "scope": "filename", "query": "a" }),
    ));
    assert!(matches!(search_out, PolicyDecision::Deny { .. }));

    // Batch children are evaluated individually: the outside child fails,
    // the inside child succeeds; the batch itself is not a blanket grant.
    let policy = Arc::new(broker(
        temp.path(),
        sync_policy(
            2,
            owner_policy_with_rules(vec![rule(&granted, FilesystemAccess::ReadWrite)]),
        ),
    ));
    let mut router = CapabilityRouter::with_policy(policy as Arc<dyn PolicyBroker>);
    router.register(Arc::new(EchoFs)).unwrap();
    let result = router
        .execute(invocation(
            Some("human:owner"),
            Some("Leno"),
            "batch.execute",
            json!({
                "mode": "parallel",
                "operations": [
                    { "capability": "filesystem.read", "arguments": { "path": inside } },
                    { "capability": "filesystem.read", "arguments": { "path": outside } }
                ]
            }),
        ))
        .await;
    assert_eq!(result.status, ResultStatus::Success);
    let results = result.data.unwrap()["results"].as_array().unwrap().clone();
    assert_eq!(results[0]["status"], json!("success"));
    assert_eq!(results[1]["status"], json!("error"));
}

// 8 + 9. Permission changes and revocation take effect on a live broker
// without restart, and stale state cannot resurrect access.
#[test]
fn live_policy_change_and_revocation_apply_without_restart() {
    let temp = TempDir::new().unwrap();
    let granted = temp.path().join("granted");
    fs::create_dir_all(&granted).unwrap();
    let file = granted.join("a.txt");
    fs::write(&file, "a").unwrap();
    let b = broker(
        temp.path(),
        sync_policy(
            2,
            owner_policy_with_rules(vec![rule(&granted, FilesystemAccess::ReadWrite)]),
        ),
    );
    assert_eq!(owner_read(&b, &file), PolicyDecision::Allow);

    // Revoking revision: same root explicitly denied.
    b.set_synchronized_policy(Some(sync_policy(
        3,
        owner_policy_with_rules(vec![rule(&granted, FilesystemAccess::Denied)]),
    )));
    assert!(matches!(owner_read(&b, &file), PolicyDecision::Deny { .. }));

    // Emergency lockdown also revokes immediately.
    let mut locked = sync_policy(
        4,
        owner_policy_with_rules(vec![rule(&granted, FilesystemAccess::ReadWrite)]),
    );
    locked.emergency_lockdown = true;
    b.set_synchronized_policy(Some(locked));
    assert!(matches!(owner_read(&b, &file), PolicyDecision::Deny { .. }));
}

// 10. Restart behavior at the policy layer: persisted JSON round-trips and
// a fresh broker enforces identical filesystem rules.
#[test]
fn persisted_policy_round_trip_preserves_filesystem_enforcement() {
    let temp = TempDir::new().unwrap();
    let granted = temp.path().join("granted");
    let secrets = granted.join("secrets");
    fs::create_dir_all(&secrets).unwrap();
    let ok = granted.join("a.txt");
    let no = secrets.join("k.txt");
    fs::write(&ok, "a").unwrap();
    fs::write(&no, "k").unwrap();
    let policy = sync_policy(
        5,
        owner_policy_with_rules(vec![
            rule(&granted, FilesystemAccess::ReadWrite),
            rule(&secrets, FilesystemAccess::Denied),
        ]),
    );
    let json_text = serde_json::to_string(&policy).unwrap();
    let restored: SynchronizedDevicePolicy = serde_json::from_str(&json_text).unwrap();
    assert_eq!(
        restored, policy,
        "filesystem rules must survive serialization"
    );
    let b = broker(temp.path(), restored);
    assert_eq!(owner_read(&b, &ok), PolicyDecision::Allow);
    assert!(matches!(owner_read(&b, &no), PolicyDecision::Deny { .. }));
}

// 11. Legacy principal-profile compatibility: synchronized directory
// restrictions MUST apply even when a launch-time principal profile exists.
#[test]
fn legacy_principal_does_not_bypass_synchronized_filesystem_rules() {
    let temp = TempDir::new().unwrap();
    let granted = temp.path().join("granted");
    let sibling = temp.path().join("sibling");
    fs::create_dir_all(&granted).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    let inside = granted.join("a.txt");
    let outside = sibling.join("b.txt");
    fs::write(&inside, "a").unwrap();
    fs::write(&outside, "b").unwrap();

    // Legacy profile locally allows the whole temp tree.
    let profile = PrincipalProfile {
        principal_id: "human:owner".into(),
        authentication: PrincipalAuthentication::LocalProcessBinding,
        allowed_devices: BTreeSet::from(["Leno".to_owned()]),
        allowed_capabilities: BTreeSet::from(["filesystem.read".to_owned()]),
        allowed_directories: vec![temp.path().to_path_buf()],
    };
    let broker = LocalPolicyBroker::new(
        LocalPolicyConfig::new(vec![temp.path().to_path_buf()]).with_principal(profile),
    );
    broker.set_synchronized_policy(Some(sync_policy(
        2,
        owner_policy_with_rules(vec![rule(&granted, FilesystemAccess::ReadWrite)]),
    )));

    assert_eq!(owner_read(&broker, &inside), PolicyDecision::Allow);
    assert!(
        matches!(owner_read(&broker, &outside), PolicyDecision::Deny { .. }),
        "synchronized roots must bind legacy-principal devices"
    );

    // The principal's own narrower local roots still bind as well.
    let narrow = PrincipalProfile {
        principal_id: "human:owner".into(),
        authentication: PrincipalAuthentication::LocalProcessBinding,
        allowed_devices: BTreeSet::from(["Leno".to_owned()]),
        allowed_capabilities: BTreeSet::from(["filesystem.read".to_owned()]),
        allowed_directories: vec![granted.clone()],
    };
    let broker2 = LocalPolicyBroker::new(
        LocalPolicyConfig::new(vec![temp.path().to_path_buf()]).with_principal(narrow),
    );
    broker2.set_synchronized_policy(Some(sync_policy(2, owner_policy_with_rules(vec![]))));
    assert!(matches!(
        owner_read(&broker2, &outside),
        PolicyDecision::Deny { .. }
    ));
}

// 12. Unauthorized identities never inherit filesystem grants.
#[test]
fn unauthorized_identities_are_rejected_with_filesystem_rules() {
    let temp = TempDir::new().unwrap();
    let granted = temp.path().join("granted");
    fs::create_dir_all(&granted).unwrap();
    let file = granted.join("a.txt");
    fs::write(&file, "a").unwrap();
    let mut policy = sync_policy(
        2,
        owner_policy_with_rules(vec![rule(&granted, FilesystemAccess::ReadWrite)]),
    );
    policy.operator_policies.insert(
        "operator:alice".into(),
        PrincipalPermissionSet {
            principal_id: "operator:alice".into(),
            role: PrincipalRole::Operator,
            profile_id: "custom".into(),
            universal_permissions: false,
            allowed_families: BTreeSet::from([ToolFamily::Device]),
            denied_families: BTreeSet::new(),
            allowed_capabilities: BTreeSet::new(),
            denied_capabilities: BTreeSet::new(),
            allowed_roots: vec![],
            denied_roots: vec![],
            filesystem_rules: vec![],
            filesystem_mode: FilesystemMode::Unrestricted,
            allow_destructive: false,
        },
    );
    let b = broker(temp.path(), policy);
    for who in [None, Some("human:stranger"), Some("operator:alice")] {
        let decision = b.evaluate(&invocation(
            who,
            Some("Leno"),
            "filesystem.read",
            json!({ "path": file }),
        ));
        assert!(
            matches!(decision, PolicyDecision::Deny { .. }),
            "{who:?} must be denied"
        );
    }
}

// 13. Boundary summary distinguishes requested, permitted and effective.
#[test]
fn boundary_summary_reports_outside_ceiling_requests_separately() {
    let temp = TempDir::new().unwrap();
    let launch = temp.path().join("launch");
    let granted = launch.join("granted");
    fs::create_dir_all(&granted).unwrap();
    let beyond = temp.path().join("beyond");
    fs::create_dir_all(&beyond).unwrap();
    let b = broker(
        &launch,
        sync_policy(
            2,
            owner_policy_with_rules(vec![
                rule(&granted, FilesystemAccess::ReadWrite),
                rule(&beyond, FilesystemAccess::ReadWrite),
            ]),
        ),
    );
    let summary = b.filesystem_boundary_summary(Some("human:owner"));
    assert_eq!(summary["supports_filesystem_rules"], json!(true));
    assert_eq!(summary["process_filesystem_isolation"], json!(false));
    let effective = summary["effective_roots"].as_array().unwrap();
    assert_eq!(
        effective.len(),
        1,
        "only the in-ceiling grant is effective: {summary}"
    );
    assert_eq!(effective[0], json!(granted.to_string_lossy()));
    let needs = summary["requires_local_expansion"].as_array().unwrap();
    assert_eq!(needs.len(), 1);
    assert_eq!(needs[0], json!(beyond.to_string_lossy()));
}

// 14. Rollback shape: a higher-revision policy restoring earlier rules
// reinstates earlier enforcement (relay assigns the new revision).
#[test]
fn rollback_policy_with_new_revision_restores_prior_rules() {
    let temp = TempDir::new().unwrap();
    let granted = temp.path().join("granted");
    fs::create_dir_all(&granted).unwrap();
    let file = granted.join("a.txt");
    fs::write(&file, "a").unwrap();
    let b = broker(
        temp.path(),
        sync_policy(
            2,
            owner_policy_with_rules(vec![rule(&granted, FilesystemAccess::ReadWrite)]),
        ),
    );
    assert_eq!(owner_read(&b, &file), PolicyDecision::Allow);
    b.set_synchronized_policy(Some(sync_policy(
        3,
        owner_policy_with_rules(vec![rule(&granted, FilesystemAccess::Denied)]),
    )));
    assert!(matches!(owner_read(&b, &file), PolicyDecision::Deny { .. }));
    // Rollback restores rev-2 rules under a fresh revision number.
    b.set_synchronized_policy(Some(sync_policy(
        4,
        owner_policy_with_rules(vec![rule(&granted, FilesystemAccess::ReadWrite)]),
    )));
    assert_eq!(owner_read(&b, &file), PolicyDecision::Allow);
}

// 15. Preservation: universal owner without filesystem rules keeps prior
// behavior, human-process protection survives, and the process boundary is
// honestly reported as not filesystem-isolated.
#[test]
fn existing_behavior_is_preserved_without_filesystem_rules() {
    let temp = TempDir::new().unwrap();
    let file = temp.path().join("a.txt");
    fs::write(&file, "a").unwrap();
    let b = broker(temp.path(), sync_policy(2, owner_policy_with_rules(vec![])));
    assert_eq!(owner_read(&b, &file), PolicyDecision::Allow);

    let human_kill = b.evaluate(&invocation(
        Some("human:owner"),
        Some("Leno"),
        "process.terminate",
        json!({ "origin": "human" }),
    ));
    assert!(matches!(human_kill, PolicyDecision::Deny { .. }));

    // Process execution is NOT filesystem-isolated under this architecture:
    // a granted process capability stays allowed even for paths the
    // filesystem RPC layer would deny. The dashboard must say so.
    let proc = b.evaluate(&invocation(
        Some("human:owner"),
        Some("Leno"),
        "process.run",
        json!({ "program": "echo" }),
    ));
    assert_eq!(proc, PolicyDecision::Allow);
    let summary = b.filesystem_boundary_summary(Some("human:owner"));
    assert_eq!(summary["process_filesystem_isolation"], json!(false));
}

// Longest/most-specific grant governs read-only vs read-write choice,
// while any denied ancestor still wins (deny precedence is absolute).
#[test]
fn nested_read_only_inside_read_write_is_honored() {
    let temp = TempDir::new().unwrap();
    let data = temp.path().join("data");
    let archive = data.join("archive");
    fs::create_dir_all(&archive).unwrap();
    let live = data.join("live.txt");
    let old = archive.join("old.txt");
    fs::write(&live, "l").unwrap();
    fs::write(&old, "o").unwrap();
    let b = broker(
        temp.path(),
        sync_policy(
            2,
            owner_policy_with_rules(vec![
                rule(&data, FilesystemAccess::ReadWrite),
                rule(&archive, FilesystemAccess::ReadOnly),
            ]),
        ),
    );
    assert_eq!(owner_read(&b, &old), PolicyDecision::Allow);
    let write_old = b.evaluate(&invocation(
        Some("human:owner"),
        Some("Leno"),
        "filesystem.write",
        json!({ "path": old, "content": "x" }),
    ));
    assert!(matches!(write_old, PolicyDecision::Deny { .. }));
    let write_live = b.evaluate(&invocation(
        Some("human:owner"),
        Some("Leno"),
        "filesystem.write",
        json!({ "path": live, "content": "x" }),
    ));
    assert_eq!(write_live, PolicyDecision::Allow);
}

// Review FAM-01 (agent side): restricted mode with every grant removed
// denies all filesystem access; only explicit unrestricted mode reopens.
#[test]
fn restricted_empty_allowlist_denies_all_until_explicitly_unrestricted() {
    let temp = TempDir::new().unwrap();
    let file = temp.path().join("a.txt");
    fs::write(&file, "a").unwrap();
    let mut restricted_empty = owner_policy_with_rules(vec![]);
    restricted_empty.filesystem_mode = FilesystemMode::Restricted;
    let b = broker(temp.path(), sync_policy(6, restricted_empty));
    assert!(matches!(owner_read(&b, &file), PolicyDecision::Deny { .. }));
    let summary = b.filesystem_boundary_summary(Some("human:owner"));
    assert_eq!(summary["filesystem_mode"], json!("restricted"));
    assert_eq!(summary["unrestricted_within_ceiling"], json!(false));

    let open = broker(temp.path(), sync_policy(7, owner_policy_with_rules(vec![])));
    assert_eq!(owner_read(&open, &file), PolicyDecision::Allow);
}

// Review source-1: an unresolvable configured rule fails closed instead
// of being silently dropped (which would widen access).
#[test]
fn unresolvable_rule_fails_closed() {
    let temp = TempDir::new().unwrap();
    let granted = temp.path().join("granted");
    fs::create_dir_all(&granted).unwrap();
    let file = granted.join("a.txt");
    fs::write(&file, "a").unwrap();
    let b = broker(
        temp.path(),
        sync_policy(
            2,
            owner_policy_with_rules(vec![
                rule(&granted, FilesystemAccess::ReadWrite),
                rule(Path::new("bad.txt:stream"), FilesystemAccess::Denied),
            ]),
        ),
    );
    match owner_read(&b, &file) {
        PolicyDecision::Deny { reason } => {
            assert!(
                reason.contains("cannot be resolved"),
                "unexpected: {reason}"
            );
        }
        other => panic!("expected fail-closed Deny, got {other:?}"),
    }
}

// Review source-5: operator filesystem roots bind the operator only;
// the owner keeps independent access, and per-principal boundary
// summaries reflect the requesting identity.
#[test]
fn operator_filesystem_rules_are_identity_specific() {
    let temp = TempDir::new().unwrap();
    let shared = temp.path().join("shared");
    let owner_only = temp.path().join("owner-only");
    fs::create_dir_all(&shared).unwrap();
    fs::create_dir_all(&owner_only).unwrap();
    let shared_file = shared.join("s.txt");
    let owner_file = owner_only.join("o.txt");
    fs::write(&shared_file, "s").unwrap();
    fs::write(&owner_file, "o").unwrap();

    let mut policy = sync_policy(2, owner_policy_with_rules(vec![]));
    policy.operator_policies.insert(
        "operator:alice".into(),
        PrincipalPermissionSet {
            principal_id: "operator:alice".into(),
            role: PrincipalRole::Operator,
            profile_id: "custom".into(),
            universal_permissions: false,
            allowed_families: BTreeSet::from([ToolFamily::Files]),
            denied_families: BTreeSet::new(),
            allowed_capabilities: BTreeSet::new(),
            denied_capabilities: BTreeSet::new(),
            allowed_roots: vec![shared.clone()],
            denied_roots: vec![],
            filesystem_rules: vec![rule(&shared, FilesystemAccess::ReadOnly)],
            filesystem_mode: FilesystemMode::Restricted,
            allow_destructive: false,
        },
    );
    let b = broker(temp.path(), policy);

    let alice_read = b.evaluate(&invocation(
        Some("operator:alice"),
        Some("Leno"),
        "filesystem.read",
        json!({ "path": shared_file }),
    ));
    assert_eq!(alice_read, PolicyDecision::Allow);
    let alice_outside = b.evaluate(&invocation(
        Some("operator:alice"),
        Some("Leno"),
        "filesystem.read",
        json!({ "path": owner_file.clone() }),
    ));
    assert!(matches!(alice_outside, PolicyDecision::Deny { .. }));
    let alice_write = b.evaluate(&invocation(
        Some("operator:alice"),
        Some("Leno"),
        "filesystem.write",
        json!({ "path": shared_file, "content": "x" }),
    ));
    assert!(matches!(alice_write, PolicyDecision::Deny { .. }));
    // Owner (unrestricted within ceiling) is unaffected by operator rules.
    assert_eq!(owner_read(&b, &owner_file), PolicyDecision::Allow);

    let alice_summary = b.filesystem_boundary_summary(Some("operator:alice"));
    assert_eq!(
        alice_summary["effective_roots"],
        json!([shared.to_string_lossy()])
    );
    let owner_summary = b.filesystem_boundary_summary(Some("human:owner"));
    assert_eq!(owner_summary["unrestricted_within_ceiling"], json!(true));
}

// FAM-06: boundary summary must equal actual enforcement — launch ceiling,
// legacy principal directories and deny ancestry all intersect.
#[test]
fn boundary_summary_matches_actual_decisions_with_principal_and_denies() {
    let temp = TempDir::new().unwrap();
    let data = temp.path().join("data");
    let sub = data.join("sub");
    let secrets = data.join("secrets");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(&secrets).unwrap();
    let in_sub = sub.join("a.txt");
    let in_secrets = secrets.join("k.txt");
    fs::write(&in_sub, "a").unwrap();
    fs::write(&in_secrets, "k").unwrap();

    // Legacy profile locally allows only `sub`.
    let profile = PrincipalProfile {
        principal_id: "human:owner".into(),
        authentication: PrincipalAuthentication::LocalProcessBinding,
        allowed_devices: BTreeSet::from(["Leno".to_owned()]),
        allowed_capabilities: BTreeSet::from(["filesystem.read".to_owned()]),
        allowed_directories: vec![sub.clone()],
    };
    let broker = LocalPolicyBroker::new(
        LocalPolicyConfig::new(vec![temp.path().to_path_buf()]).with_principal(profile),
    );
    broker.set_synchronized_policy(Some(sync_policy(
        2,
        owner_policy_with_rules(vec![
            rule(&data, FilesystemAccess::ReadWrite),
            rule(&secrets, FilesystemAccess::Denied),
        ]),
    )));

    // Actual decisions: sub allowed, secrets denied (deny + principal).
    assert_eq!(owner_read(&broker, &in_sub), PolicyDecision::Allow);
    assert!(matches!(
        owner_read(&broker, &in_secrets),
        PolicyDecision::Deny { .. }
    ));

    // Summary must not claim `data` effective: only its intersection is.
    let summary = broker.filesystem_boundary_summary(Some("human:owner"));
    let effective = summary["effective_roots"].as_array().unwrap().clone();
    assert!(
        !effective.contains(&json!(data.to_string_lossy())),
        "whole grant must not be reported effective when locally narrowed: {summary}"
    );
    assert!(
        summary["requires_local_expansion"]
            .as_array()
            .unwrap()
            .contains(&json!(data.to_string_lossy())),
        "locally blocked grant must be flagged: {summary}"
    );
}
