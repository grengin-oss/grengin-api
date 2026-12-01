#!/usr/bin/env bash
# Offline smoke test of the embedded API docs: /swagger-ui and /openapi.json.
# Starts the built backend against a disposable PostgreSQL with no metadata host
# reachable and checks every served file against the files in the repository.
#   cargo build --locked && bash tests/docs/run.sh
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
bin=${GRENGIN_BACKEND_BINARY:-${CARGO_TARGET_DIR:-$root/target}/debug/grengin-api}
[[ -x $bin ]] || { printf 'Build the backend first: cargo build --locked\n' >&2; exit 1; }
for command in docker curl openssl sha256sum python3; do command -v "$command" >/dev/null; done
name="grengin-docs-smoke-$$"
password=$(openssl rand -hex 16)
scratch=$(mktemp -d)
pid=''
cleanup() {
  if [[ -n $pid ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
  docker rm -f "$name" >/dev/null 2>&1 || true
  rm -rf -- "$scratch"
}
trap cleanup EXIT
docker run -d --rm --name "$name" -e POSTGRES_USER=local -e POSTGRES_PASSWORD="$password" \
  -e POSTGRES_DB=docs -p 127.0.0.1::5432 pgvector/pgvector:pg16 >/dev/null
ready=false
for _ in $(seq 1 60); do
  if docker exec "$name" pg_isready -h 127.0.0.1 -U local -d docs >/dev/null 2>&1; then ready=true; break; fi
  sleep 1
done
[[ $ready == true ]] || { printf 'Disposable PostgreSQL did not become ready.\n' >&2; exit 1; }
db_port=$(docker port "$name" 5432/tcp | sed 's/.*://')
api_port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
api="http://127.0.0.1:$api_port"
DATABASE_URL="postgres://local:$password@127.0.0.1:$db_port/docs" APP_KEY=$(openssl rand -base64 32) \
  JWT_SECRET=$(openssl rand -hex 32) HOST=127.0.0.1 PORT=$api_port REDIRECT_URL=http://localhost:5173 \
  GRENGIN_METADATA_BASE_URL=http://127.0.0.1:9/ RAG_ENABLED=false FILE_STORAGE_ROOT="$scratch/files" \
  "$bin" >"$scratch/api.log" 2>&1 &
pid=$!
up=false
for _ in $(seq 1 120); do
  if curl -sf -o /dev/null "$api/"; then up=true; break; fi
  sleep 0.5
done
[[ $up == true ]] || { tail -20 "$scratch/api.log" >&2; printf 'Backend did not start.\n' >&2; exit 1; }
failures=0
check() {
  if [[ $2 == "$3" ]]; then printf 'PASS %s\n' "$1"; else printf 'FAIL %s: got %q, want %q\n' "$1" "$2" "$3"; failures=$((failures + 1)); fi
}
digest() { sha256sum | cut -c1-64; }
check '/swagger-ui redirects to /swagger-ui/' \
  "$(curl -s -o /dev/null -w '%{http_code} %{redirect_url}' "$api/swagger-ui")" "303 $api/swagger-ui/"
check '/swagger-ui/ serves the branded page' \
  "$(curl -s -w ' %{http_code} %{content_type}' "$api/swagger-ui/" -o "$scratch/index.html")" ' 200 text/html'
check 'page bytes' "$(digest < "$scratch/index.html")" "$(digest < "$root/swagger-overrides/index.html")"
for file in swagger-ui.css swagger-ui-bundle.js swagger-ui-standalone-preset.js; do
  check "$file bytes" "$(curl -s "$api/swagger-ui/$file" | digest)" "$(digest < "$root/swagger-ui-dist/$file")"
done
for file in custom.css grengin-icon.ico grengin-logo.svg; do
  check "$file bytes" "$(curl -s "$api/swagger-ui/$file" | digest)" "$(digest < "$root/swagger-overrides/$file")"
done
check 'script content type' \
  "$(curl -s -o /dev/null -w '%{content_type}' "$api/swagger-ui/swagger-ui-bundle.js")" 'text/javascript'
check 'unknown file is 404' "$(curl -s -o /dev/null -w '%{http_code}' "$api/swagger-ui/missing.js")" '404'
check 'path traversal is 404' \
  "$(curl -s -o /dev/null -w '%{http_code}' --path-as-is "$api/swagger-ui/../Cargo.toml")" '404'
check '/openapi.json is JSON' \
  "$(curl -s -w ' %{http_code} %{content_type}' "$api/openapi.json" -o "$scratch/openapi.json")" ' 200 application/json'
check 'OpenAPI document has paths' \
  "$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(bool(d.get("paths")) and d["openapi"].startswith("3."))' "$scratch/openapi.json")" 'True'
(( failures == 0 )) || { printf '%d docs check(s) failed.\n' "$failures" >&2; exit 1; }
printf 'API docs checks passed offline.\n'
