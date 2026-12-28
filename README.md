# Hokm Shah Server

Online multiplayer server for the Hokm Shah card game (Hokm, Shelem,
Haft-o-Chahar). Rust + Tokio + Axum, actor-per-table, WebSocket.

## Run

```sh
cargo build --release -p hokm_server --features postgres,redis-backend
./target/release/hokm_server
```

## Environment

| Variable | Required | Notes |
| --- | --- | --- |
| `PORT` | PaaS | Bind `0.0.0.0:$PORT` (or set `BIND_ADDR` directly) |
| `JWT_SECRET` | yes | Long random secret for JWT signing |
| `DATABASE_URL` | yes | Postgres URL; migrations run automatically |
| `REDIS_URL` | optional | Redis/Valkey URL for presence; in-memory if unset |
| `GOOGLE_CLIENT_ID` | optional | Google OAuth Web client ID |
| `SMTP_HOST/PORT/USER/PASS/FROM` | optional | Email verification codes |

Health check: `GET /health` → `{"status":"ok","version":1}`

## Bug/crash logs

- `POST /client-logs` — the app sends batches
  (`{"logs":[{level, category, app_version, device_model,
  android_version, message, stack, context}]}`), no login needed so
  a crash before sign-in still arrives. Hard caps: 256 KiB body,
  20 entries/batch, message 2000 chars, stack 8000 chars, context
  4 KiB; per-IP rate limit (burst 20, ~20/min, IP only hashed in
  memory). Entries are sanitized server-side (email/token/password/
  phone/IP patterns redacted, sensitive context keys dropped); no
  raw IP or personal data is stored. Answers `202 {"accepted": n}`.
- Server errors (panics, DB/wallet/rating failures, abnormal
  WebSocket drops) land in the same store with `source: "server"`,
  throttled per category.
- Storage: Postgres table `client_logs` (migration
  `0010_client_logs.sql`) on the primary server; a secondary
  forwards its batches to the primary's `/internal/client-logs`
  (sync-secret guarded), so all rows live on the foreign server.
  Without `DATABASE_URL` an in-memory store with the same limits
  is used. Retention 30 days, hard cap 5000 rows, pruned on
  insert/read and hourly.
- `GET /admin/api/logs?limit=&since=&category=` — newest first,
  guarded by the `x-admin-token` header: the full `ADMIN_TOKEN`
  works, and so does the optional read-only `LOG_READ_TOKEN` env,
  which is accepted ONLY for this endpoint and grants no other
  admin access (404 when neither token is configured, 401 on a
  wrong token).
- `GET /health` includes `"client_logs": true` so a deploy with
  this feature is verifiable from outside.

Deploy note 2026-12-28: redeploy after deck-price migration fix.
