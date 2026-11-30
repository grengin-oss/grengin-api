# Temporary dependency-advisory backlog

Recorded: 2026-11-26. Expires: 2026-12-26. Owner: backend maintainers.

The current lockfile has 5 RustSec findings (three vulnerabilities, two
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
- [ ] crypto-bigint 0.5 and rsa 0.9 come through openidconnect 4.0 and jsonwebtoken's
  RustCrypto backend. Fixed releases exist (rsa >= 0.10, crypto-bigint >= 0.7.6);
  the blocker is that those dependents still require the affected major versions.
- [x] pin-utils and proc-macro-error2 left the tree with semver-compatible updates
  (2026-11-30).
- [ ] Replace unmaintained chrono and ttf-parser (pdf-extract) when upstream
  alternatives allow.
- [ ] curve25519-dalek 4.1.3 (RUSTSEC-2026-0620, added 2026-11-30): affects only
  the AVX-512 backend, which 4.x enables solely with the nightly
  `curve25519_dalek_backend="unstable_avx512"` cfg. Release builds use stable Rust
  without it (serial/AVX2 backends, unaffected). Fixed in 5.1, but ed25519-dalek 2
  (via openidconnect 4.0 and jsonwebtoken) still requires 4.x.
- [ ] Rerun the full workspace and database regressions, prune resolved entries,
  and remove the temporary baseline when the backlog is cleared.

Run `python3 scripts/check-advisory-baseline.py` from a checkout with
`cargo-deny 0.20.2` installed. It writes the full scanner output to
`target/advisory-report.jsonl`. No findings are added to the baseline automatically.
Any baseline edit requires review of the exact new advisory/package/version/source;
do not roll its expiry forward just to make CI green. If remediation is incomplete
on the deadline, CI blocks until maintainers explicitly review the remaining risk.
