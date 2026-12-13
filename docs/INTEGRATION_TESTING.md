# Live Integration Conformance Testing (Milestone 6D)

Karst keeps standard CI unit/E2E suites deterministic and zero-external-service by marking live cluster tests with `#[ignore]` (Rust) and `//go:build integration` (Temporal Go).

## Docker Compose Stack

The integration stack in [`docker-compose.integration.yml`](../docker-compose.integration.yml) starts:

| Service | Purpose | Default Host Port |
| --- | --- | --- |
| `postgres` | PostgreSQL 16 with `scram-sha-256` auth + generated CA/server TLS certs (`integration/postgres/entrypoint-tls.sh`) | `5432` |
| `doris-fe` | Apache Doris 4.x Frontend (MySQL `9030`, HTTP Stream Load `8030`) | `9030`, `8030` |
| `doris-be` | Apache Doris 4.x Backend (Stream Load `307` redirect target) | `8040` |
| `gravitino` | Apache Gravitino REST (`1.0.0`) | `8090` |
| `gravitino-iceberg-rest` | Apache Gravitino Iceberg REST Catalog (`1.0.0`, memory backend) | `9001` |
| `temporal` | Temporal Server (`auto-setup`) backed by Postgres | `7233` |
| `karst-temporal-worker` | Containerized Go worker + `karst` CLI (`integration/Dockerfile.worker`) | — |

## Starting & Running the Suite

```sh
# 1. Start infrastructure services
docker compose -f docker-compose.integration.yml up -d postgres doris-fe doris-be gravitino gravitino-iceberg-rest temporal

# 2. Build karst binary onto PATH for Go worker activities (if running Go tests on host)
cargo build -p karst-cli
export PATH="$PWD/target/debug:$PATH"

# 3. Run all ignored Rust integration tests + Go integration tests
./scripts/run-integration-tests.sh

# 4. Tear down volumes and generated certs when finished
docker compose -f docker-compose.integration.yml down -v
```

## Environment Variables

| Variable | Default | Used By |
| --- | --- | --- |
| `KARST_TEST_PG_URL` | `postgresql://karst:karst@127.0.0.1:5432/karst?sslmode=verify-ca&sslrootcert=integration/.certs/ca.crt` | `karst-state`, `karst-exec` |
| `KARST_TEST_DORIS_HOST` | `127.0.0.1` | `karst-adapter-doris`, `karst-exec` |
| `KARST_TEST_DORIS_PORT` | `9030` | `karst-adapter-doris`, `karst-exec` |
| `KARST_TEST_DORIS_HTTP_PORT` | `8030` | `karst-adapter-doris` (`stream_load`) |
| `KARST_TEST_DORIS_BE_HOST` | `127.0.0.1` on macOS local FE | `karst-adapter-doris` (NAT/Docker redirect host override) |
| `KARST_TEST_DORIS_USER` | `root` | `karst-adapter-doris`, `karst-exec` |
| `KARST_TEST_DORIS_PASSWORD` | empty | `karst-adapter-doris`, `karst-exec` |
| `KARST_TEST_DORIS_TLS` | `disable` | `karst-adapter-doris` |
| `KARST_TEST_DORIS_AUTH` | `auto` | `karst-adapter-doris` |
| `KARST_TEST_GRAVITINO_URL` | `http://127.0.0.1:8090` | `karst-catalog-gravitino` |
| `KARST_TEST_ICEBERG_REST_URL` | `http://127.0.0.1:9001/iceberg` | `karst-catalog-gravitino` |
| `KARST_TEST_METALAKE` / `KARST_TEST_CATALOG` / `KARST_TEST_SCHEMA` | ephemeral `karst_it_*` / `lakehouse_*` / `silver_*` unless set | `karst-catalog-gravitino` |
| `KARST_TEST_WAP_BRANCH` | unset (optional Iceberg WAP branch fast-forward test) | `karst-catalog-gravitino` |
| `TEMPORAL_ADDRESS` | `127.0.0.1:7233` | `temporal/go` (`TestLiveTemporalParallelDagAndCancel`) |
