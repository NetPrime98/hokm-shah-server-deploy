-- Rotating wheel prizes (owner 2026-12-28): prize kind/label/XP/
-- item/expiry on each spin, 24h temp cosmetic grants, entry
-- tickets, and idempotent XP grants. All prize application is
-- keyed by the spin reference, so a retried spin request can
-- never double-grant. Migrations run every boot: IF NOT EXISTS
-- everywhere, defaults keep pre-rotation rows valid.
ALTER TABLE wheel_spins ADD COLUMN IF NOT EXISTS prize_kind TEXT NOT NULL DEFAULT '';
ALTER TABLE wheel_spins ADD COLUMN IF NOT EXISTS label_fa TEXT NOT NULL DEFAULT '';
ALTER TABLE wheel_spins ADD COLUMN IF NOT EXISTS reward_xp BIGINT NOT NULL DEFAULT 0;
ALTER TABLE wheel_spins ADD COLUMN IF NOT EXISTS item_id TEXT;
ALTER TABLE wheel_spins ADD COLUMN IF NOT EXISTS duration_hours BIGINT NOT NULL DEFAULT 0;
ALTER TABLE wheel_spins ADD COLUMN IF NOT EXISTS expires_at BIGINT;

-- Temporary frame/table/deck grants. Included in shop inventory
-- while expires_at > now, excluded after (the permanent
-- inventory row, if the user also owns the item, is untouched,
-- so expiry reverts cleanly). No FK to catalog_items: a prize
-- grant must not fail because a catalog row was deactivated;
-- item ids come from the catalog seed in wheel.rs.
CREATE TABLE IF NOT EXISTS temp_item_grants (
    reference  TEXT NOT NULL,
    user_id    UUID NOT NULL,
    item_id    TEXT NOT NULL,
    expires_at BIGINT NOT NULL,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (user_id, reference)
);
CREATE INDEX IF NOT EXISTS temp_item_grants_user_idx
    ON temp_item_grants (user_id, expires_at);

-- Entry tickets: granted once per spin reference, consumed once
-- instead of the online entry debit. consume_reference is the
-- entry reference (match_entry:{room}:{attempt}); it is unique
-- so the same entry can never burn two tickets, and clearing
-- it (abort before match start) restores the ticket.
CREATE TABLE IF NOT EXISTS entry_tickets (
    grant_reference   TEXT NOT NULL,
    user_id           UUID NOT NULL,
    granted_at        BIGINT NOT NULL,
    consumed_at       BIGINT,
    consume_reference TEXT UNIQUE,
    PRIMARY KEY (user_id, grant_reference)
);
CREATE INDEX IF NOT EXISTS entry_tickets_user_idx
    ON entry_tickets (user_id, consumed_at);

-- Idempotent XP grants (wheel XP): one row per (user, spin
-- reference); player_ratings.xp is only bumped when this row
-- is first inserted.
CREATE TABLE IF NOT EXISTS xp_grants (
    user_id    UUID NOT NULL,
    reference  TEXT NOT NULL,
    amount     BIGINT NOT NULL,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (user_id, reference)
);
