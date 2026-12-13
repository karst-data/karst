#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

export KARST_TEST_DORIS_HOST="${KARST_TEST_DORIS_HOST:-127.0.0.1}"
export KARST_TEST_DORIS_PORT="${KARST_TEST_DORIS_PORT:-9030}"
export KARST_TEST_DORIS_HTTP_PORT="${KARST_TEST_DORIS_HTTP_PORT:-8030}"
export KARST_TEST_DORIS_USER="${KARST_TEST_DORIS_USER:-root}"
export KARST_TEST_DORIS_PASSWORD="${KARST_TEST_DORIS_PASSWORD:-}"
export KARST_TEST_DORIS_TLS="${KARST_TEST_DORIS_TLS:-disable}"
export KARST_TEST_DORIS_AUTH="${KARST_TEST_DORIS_AUTH:-auto}"

if [ -z "${KARST_TEST_PG_URL:-}" ]; then
  CA_CERT="$ROOT_DIR/integration/.certs/ca.crt"
  if [ -f "$CA_CERT" ]; then
    export KARST_TEST_PG_URL="postgresql://karst:karst@127.0.0.1:${KARST_PG_PORT:-5432}/karst?sslmode=verify-ca&sslrootcert=${CA_CERT}"
  else
    export KARST_TEST_PG_URL="postgresql://karst:karst@127.0.0.1:${KARST_PG_PORT:-5432}/karst?sslmode=require"
  fi
fi

export KARST_TEST_GRAVITINO_URL="${KARST_TEST_GRAVITINO_URL:-http://127.0.0.1:${KARST_GRAVITINO_PORT:-8090}}"
export KARST_TEST_ICEBERG_REST_URL="${KARST_TEST_ICEBERG_REST_URL:-http://127.0.0.1:${KARST_ICEBERG_REST_PORT:-9001}/iceberg}"
export TEMPORAL_ADDRESS="${TEMPORAL_ADDRESS:-127.0.0.1:${TEMPORAL_PORT:-7233}}"

echo "==> Running Rust live integration tests (cargo test --workspace -- --ignored)"
cargo test --workspace -- --ignored --nocapture

echo "==> Running Temporal Go live integration tests"
(cd temporal/go && go test -tags=integration -v ./...)
