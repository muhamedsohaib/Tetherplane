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