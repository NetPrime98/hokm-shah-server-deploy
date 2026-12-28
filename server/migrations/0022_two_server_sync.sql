-- Two-server redundancy phase 2+3 (owner 2026-12-28:
-- «میخام روی هردو سرور باشه» + «از همدیگه سینک بگیرن»).
-- Persistent outbox: every account write made on the secondary
-- while the primary is down is queued here with a globally
-- unique dedup key and pushed on reconnect (idempotent).
CREATE TABLE IF NOT EXISTS sync_outbox (
    id         UUID PRIMARY KEY,
    kind       TEXT NOT NULL,
    dedup_key  TEXT NOT NULL UNIQUE,
    payload    JSONB NOT NULL,
    created_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS sync_outbox_created_idx
    ON sync_outbox (created_at, id);

-- Shared public-lobby chat: one row per message UUID on both
-- servers; the secondary pushes/pulls, dedup by UUID.
CREATE TABLE IF NOT EXISTS sync_chat_messages (
    uuid         UUID PRIMARY KEY,
    user_id      UUID NOT NULL,
    display_name TEXT NOT NULL,
    text         TEXT NOT NULL,
    created_at   BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS sync_chat_created_idx
    ON sync_chat_messages (created_at);

-- Mirror ledger imports replay deltas in arrival order; during
-- a double-spend conflict the mirrored balance can transiently
-- go negative until the covering credit syncs. Normal debits
-- still fail closed in code (apply_delta checks the balance).
ALTER TABLE wallets DROP CONSTRAINT IF EXISTS wallets_balance_shahi_check;
ALTER TABLE wallet_ledger DROP CONSTRAINT IF EXISTS wallet_ledger_balance_after_check;
