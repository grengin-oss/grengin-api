# Temporary dependency-advisory backlog

First recorded: 2026-11-26. Last reviewed: 2026-12-23. Expires: 2027-01-22. Owner: backend maintainers.

The current lockfile has 3 RustSec findings (one vulnerability, two
unmaintained crates), down from 48 on 2026-11-26 after the dependency upgrades below.
The chrono and rsa entries moved to their latest patch versions on 2026-11-30;
the advisories themselves are unchanged (chrono is unmaintained; rsa is fixed only in
0.10, which our dependents do not accept yet).
They are tracked exactly in [.github/advisory-baseline.json](../.github/advisory-baseline.json).
The review below says why each finding was accepted. It is not a finding dismissal or a
security sign-off: the findings still need remediation before a secure-release claim.

CI reports this backlog without blocking unrelated fixes for at most 30 days.
It blocks any finding not in the snapshot, including the same advisory against
a different package version or source. Scanner errors, malformed/incomplete
reports, and an expired baseline fail closed. License enforcement is unchanged.
Reports are retained as the `advisory-report` CI artifact for seven days.

## Review of 2026-12-23

Reviewed against `feat/v1.0.4` at `171716d` and the locked dependency sources. A maintainer
accepted the remaining risk until the expiry date. No finding was added.

| Finding | Kind | Reachable in Grengin? |
|---|---|---|
| rsa 0.9.10, RUSTSEC-2023-0071 | Vulnerability: timing can reveal an RSA private key | No. Only `openidconnect` uses it, to verify ID tokens with the provider's public key. Outside tests, no RSA private key is loaded. |
| ttf-parser 0.25.1, RUSTSEC-2026-0192 | Unmaintained, no known flaw listed | No. `lopdf` calls it only when adding a font to a PDF. Grengin only extracts text, in a child process. |
| chrono 0.4.45, RUSTSEC-2026-0543 | Unmaintained, no known flaw listed | In use throughout, also by sea-orm and sqlx. Usage and analytics dates outside 1970-2999 are refused, so they can't overflow. |

Review again before the expiry date if:

- Grengin starts to sign with an RSA private key through `openidconnect`, for example
  `private_key_jwt` client authentication;
- Grengin starts to write PDFs with `lopdf`;
- a new advisory is published for any of the three. CI blocks on that by itself.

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
- [ ] Replace unmaintained chrono when sea-orm and sqlx allow it.
- [ ] ttf-parser comes through pdf-extract 0.12 and lopdf 0.42. lopdf 0.48 no longer depends
  on it; upgrade when pdf-extract accepts that version.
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
