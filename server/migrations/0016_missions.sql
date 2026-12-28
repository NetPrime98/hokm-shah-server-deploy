-- Daily missions (owner 2026-12-27): server-authoritative progress
-- per user per Tehran day; rewards are credited once through the
-- shahi ledger (idempotent reference mission:{day}:{id}).
CREATE TABLE IF NOT EXISTS mission_progress (
    user_id    UUID NOT NULL,
    day        TEXT NOT NULL,
    played     BIGINT NOT NULL DEFAULT 0,
    won        BIGINT NOT NULL DEFAULT 0,
    won_hokm   BIGINT NOT NULL DEFAULT 0,
    won_shelem BIGINT NOT NULL DEFAULT 0,
    won_haft   BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (user_id, day)
);
CREATE TABLE IF NOT EXISTS mission_applied_matches (
    match_id   UUID PRIMARY KEY,
    applied_at BIGINT NOT NULL
);
