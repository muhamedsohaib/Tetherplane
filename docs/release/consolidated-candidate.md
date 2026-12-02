# Consolidated release candidate (review only)

This branch integrates the owner-authorization boundary, authenticated relay recovery, directory-policy reporting, browser pairing, owner portal, and Windows installer/updater improvements.

This is **not** a production release. Public unsigned Windows publication remains blocked. No deployment, identity migration, credential change, or fleet restart is implied by this branch.

## Evidence and remaining gates

- Regression, isolated authenticated readiness, and reduced-payload update/rollback qualification were performed on a private Windows test environment before this publication snapshot. Results must be reproduced against this exact tree in CI.
- Full-package artifact verification was completed; full-package update and rollback execution, independent clean-machine acceptance, and signing remain release gates.
- Directory grants remain bounded by the local launch/profile ceiling. A dashboard grant outside that ceiling is reported as requiring local expansion, not silently elevated.
- Private device configurations, hostnames, operational runbooks, screenshots, raw evidence, and obsolete machine-specific qualification scripts are intentionally not included. They are retained separately; no private commit history is published.
- Browser access still requires a connected bridge and explicit tab grants. Desktop operations remain permission and session dependent.
- Production release/tag, protected merge, and live auth or permission changes require separate approval.

## Update authorization and signing

Fresh installs do not create update signing keys or a default trusted issuer. Updates fail closed until the owner provisions a public key. On a separate trusted signing computer, outside managed-agent authority:

1. Run scripts/new-update-signing-key.ps1 with -OutputDirectory pointing to a fresh protected directory. Never transfer private-key.xml to a managed device.
2. Transfer only public-key.json through an authenticated channel and run the installed launch/provision-update-trust.ps1 with -InstallPrefix and -PublicKeyPath.
3. Generate each signed authorization on the signing computer with scripts/new-update-authorization.ps1; the authorization binds the account, device, current and target manifests, version, scope, unique ID, and expiry.
4. A legacy update-trust-private.log is a release blocker. Do not reuse that key. Require an owner-approved secure removal and replacement of trust before enabling updates. This does not authorize a production rotation.

The filesystem RPC ceiling is not an OS sandbox. External signing key custody requires an independent security boundary, not merely a separate path on the same managed Windows account.
