-- چرخ شانس روزانه (daily lucky wheel, owner 2026-12-28):
-- server-authoritative spins; one free + up to three rewarded-ad
-- spins per Tehran day. Reference is idempotent per client
-- request so a lost response never double-credits.
CREATE TABLE IF NOT EXISTS wheel_spins (
    user_id        UUID NOT NULL,
    day            TEXT NOT NULL,
    spin_index     BIGINT NOT NULL,
    kind           TEXT NOT NULL,
    segment        BIGINT NOT NULL,
    reward_shahi   BIGINT NOT NULL DEFAULT 0,
    reward_ashrafi BIGINT NOT NULL DEFAULT 0,
    reference      TEXT NOT NULL UNIQUE,
    created_at     BIGINT NOT NULL,
    PRIMARY KEY (user_id, day, spin_index)
);
