# Temporary dependency-advisory backlog

Recorded: 2026-11-26. Expires: 2026-12-26. Owner: backend maintainers.

The current lockfile has 3 RustSec findings (one vulnerability, two
unmaintained crates), down from 48 on 2026-11-26 after the dependency upgrades below.
The chrono and rsa entries moved to their latest patch versions on 2026-11-30;
the advisories themselves are unchanged (chrono is unmaintained; rsa is fixed only in
0.10, which our dependents do not accept yet).
They are tracked exactly in [.github/advisory-baseline.json](../.github/advisory-baseline.json).
This snapshot is not a reachability assessment, a finding dismissal, or a
security sign-off. The findings still need remediation before a secure-release claim.

CI reports this backlog without blocking unrelated fixes for at most 30 days.
It blocks any finding not in the snapshot, including the same advisory against
a different package version or source. Scanner errors, malformed/incomplete
reports, and an expired baseline fail closed. License enforcement is unchanged.
Reports are retained as the `advisory-report` CI artifact for seven days.

## Remediation tracking

- [x] Upgrade network-facing dependencies first: rmcp, h2, rustls,
  rustls-webpki, webpki-roots, openssl, bytes and url (2026-11-30).
- [x] Upgrade calamine (pulls zip 9.4); zip 8.6 findings are gone (2026-11-30).
- [x] Removed zip 3.0.0 (six findings) by dropping utoipa-swagger-ui; Swagger UI
  is embedded from swagger-ui-dist/ (2026-11-30).
- [x] Upgrade time, tokio and anyhow, and the yanked chacha20/spin (2026-11-30).
- [x] crypto-bigint: openidconnect 4.1 moves to crypto-bigint 0.7, and jsonwebtoken
  now uses aws-lc-rs instead of its RustCrypto backend (2026-11-30).
- [ ] rsa 0.9 (RUSTSEC-2023-0071) comes through openidconnect 4.1, which still requires
  rsa 0.9; the fix is in rsa >= 0.10. Upgrade when openidconnect accepts it.
- [x] pin-utils and proc-macro-error2 left the tree with semver-compatible updates
  (2026-11-30).
- [ ] Replace unmaintained chrono and ttf-parser (pdf-extract) when upstream
  alternatives allow.
- [x] curve25519-dalek 4.1.3 (RUSTSEC-2026-0620): gone with ed25519-dalek 3 /
  curve25519-dalek 5.1 via openidconnect 4.1 and jsonwebtoken on aws-lc-rs (2026-11-30).
- [ ] Rerun the full workspace and database regressions, prune resolved entries,
  and remove the temporary baseline when the backlog is cleared.

Run `python3 scripts/check-advisory-baseline.py` from a checkout with
`cargo-deny 0.20.2` installed. It writes the full scanner output to
`target/advisory-report.jsonl`. No findings are added to the baseline automatically.
Any baseline edit requires review of the exact new advisory/package/version/source;
do not roll its expiry forward just to make CI green. If remediation is incomplete
on the deadline, CI blocks until maintainers explicitly review the remaining risk.
