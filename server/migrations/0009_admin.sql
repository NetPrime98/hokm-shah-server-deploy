-- Admin panel (owner 2026-12-18): last activity + ban flag.
ALTER TABLE users ADD COLUMN IF NOT EXISTS last_seen_at BIGINT;
ALTER TABLE users ADD COLUMN IF NOT EXISTS banned_at BIGINT;
CREATE INDEX IF NOT EXISTS users_last_seen_idx ON users (last_seen_at DESC);
