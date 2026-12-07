# Microsoft Store readiness — qualification, not certification

Reviewed 2026-12-06 against the consolidated candidate and Microsoft Learn.

## Current package
`scripts/package-windows.ps1` produces the existing Win32 runtime directory with the native agent, Node.js adapters, lifecycle PowerShell scripts, manifest and checksums. The repository does not currently define an AppxManifest.xml, MSIX package pipeline or signed standalone EXE/MSI installer. A ZIP/runtime directory is not a Store submission format. Do not advertise Store readiness merely from a package smoke pass.

## Distribution options
- MSIX/AppX Store submission: Microsoft provides package signing after certification. No CA-trusted certificate purchase is required for this route. Local signing and distribution outside the Store are separate concerns.
- Traditional EXE/MSI Store submission: a standalone silent offline installer at an immutable HTTPS URL, with the required trusted Authenticode signatures.
- Existing GitHub release protection remains fail-closed. Do not remove the unsigned-publication guard or use a tag to bypass it.

References:
- https://learn.microsoft.com/en-us/windows/apps/publish/faq/get-started-with-the-microsoft-store
- https://learn.microsoft.com/en-us/windows/apps/publish/store-readiness-checklist
- https://learn.microsoft.com/en-us/windows/apps/publish/publish-your-app/msi/app-package-requirements
- https://learn.microsoft.com/en-us/windows/msix/desktop/desktop-to-uwp-prepare
- https://learn.microsoft.com/en-us/windows/msix/desktop/desktop-to-uwp-behind-the-scenes

## MSIX feasibility gates
The Microsoft Store provides a potential no-cost signing route, not automatic compatibility for this product. Qualify the following on a clean disposable test machine before committing to an MSIX conversion:
1. Existing install-prefix writes, update journal, config and lock files must use an appropriate writable state location; package contents are immutable. Preserve private state ACLs and the explicit owner-authorized update boundary.
2. Test user-approved startup/stop/recovery, logon and sleep/wake. Do not silently create another production scheduled task or modify the current fleet.
3. Confirm full-trust process execution, UIA coexistence, filesystem ceiling, loopback bridge, browser extension/native-host discovery, and exact authenticated identity with both Windows and relay enforcement intact. Test denial paths and absence of implicit access.
4. Supply all required runtime dependencies on a clean machine, including a supported Node.js runtime. No downloading executable payloads from an installer submitted as an offline EXE/MSI.
5. Confirm the selected packaging format and any restricted capabilities with Microsoft's certification process. Do not presume an approved developer account implies approval of these app behaviors.

## Pending publisher identity
Read the exact Identity/Name, Identity/Publisher and PublisherDisplayName from the product identity page in Partner Center after the support case is resolved. Retain the existing reservation and package identity when possible. Use the confirmed values verbatim in the selected package; do not guess the distinguished name, manufacture a certificate subject, register another account, or put private account identifiers in the public repository.

## Independent qualification gates
Run exact-commit CI on Windows and Linux, package/install/uninstall smoke, full-payload upgrade and rollback in an isolated environment, then the operator-observed and separately authenticated remote-plane gates documented in `docs/live-acceptance.md`. An existing-device or CI smoke pass is not new-device certification. Record artifact SHA-256, source commit, install/update/uninstall outcomes, signature verification and observed recovery time before any approved public release. No release or Store submission is authorized by this checklist.
