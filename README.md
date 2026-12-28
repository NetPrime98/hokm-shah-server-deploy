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

Health check: `GET /health` -> `{"status":"ok","version":1}`

Deploy note 2026-12-28: redeploy trigger after deck-price migration fix.
