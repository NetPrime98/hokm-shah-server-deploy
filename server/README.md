# Server (Milestone 3 — built)

Tokio + Axum HTTP/WebSocket server, crate `hokm_server`.
Design: `docs/server-design.md`. Protocol: `docs/protocol.md`.
Shop/شاهی data model: `docs/shop-design.md`.

- One actor task per table (mpsc); the actor owns the authoritative
  engine state and validates every client intent through the reducer.
  Clients receive only per-seat projections — never hidden cards/seed.
- Private rooms by invite code with user-configurable `RuleSet`;
  public quick-match queues per game with bot fill after a timeout;
  host can start early with bots.
- Turn timers with bot auto-play, AFK takeover after repeated
  timeouts, disconnect → bot plays, reconnect within 60 s with full
  per-seat resync, idempotent actions via per-seat sequence numbers.
- JWT auth (guest/dev login now; phone/Google providers plug in later),
  per-user/per-IP rate limits, input size/schema validation.
- Persistence behind repository traits: in-memory for tests/dev;
  sqlx Postgres (users, matches with seed + action log, شاهی
  wallet/ledger/inventory) and redis-rs presence behind the
  `postgres` / `redis-backend` cargo features, selected by
  `DATABASE_URL` / `REDIS_URL`. Migrations in `server/migrations/`.

Run: `cargo run -p hokm_server` (dev, in-memory) or the compose stack
in `infra/`. Tests: `cargo test -p hokm_server` (unit + real
WebSocket integration: full Hokm/Shelem/Haft va Chahar matches
(incl. 2-player rooms), reconnect, timeout,
leakage scan).
