# Swagger UI 5.17.14 (vendored)

Unmodified files from the Swagger UI 5.17.14 release, embedded into the API
binary to serve the branded docs page at `/swagger-ui/` without network access.
Branding lives in `../swagger-overrides/` (our `index.html`, CSS, logo, icon).

- Upstream: https://github.com/swagger-api/swagger-ui, tag `v5.17.14`,
  archive https://github.com/swagger-api/swagger-ui/archive/refs/tags/v5.17.14.zip
  (files from `dist/`, `LICENSE` and `NOTICE` from the repository root).
- License: Apache-2.0 (`LICENSE`, `NOTICE` in this directory).
- Verified identical (2026-11-30) to the copy bundled in
  `utoipa-swagger-ui-vendored` 0.1.2 that grengin-api 0.9.14 served before.

To upgrade: replace the files from the new release's `dist/`, update the
version and hashes below, and check `/swagger-ui/` renders.

SHA-256:
    40170f0ee859d17f92131ba707329a88a070e4f66874d11365e9a77d232f6117  swagger-ui.css
    c2e4a9ef08144839ff47c14202063ecfe4e59e70a4e7154a26bd50d880c88ba1  swagger-ui-bundle.js
    33b7a6f5afcac4902fdf93281be2d2e12db15f241d384606e6e6d17745b7f86f  swagger-ui-standalone-preset.js
    cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30  LICENSE
    0d20d1adef18aee3f40dd258172155521ce702ac445cb5f7b7d60ed32dad2fb2  NOTICE
