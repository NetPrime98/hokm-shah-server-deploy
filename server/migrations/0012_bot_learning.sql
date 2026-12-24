-- یادگیری ربات‌ها (adaptive bots, owner 2026-12-24): learned
-- bot profile per user per game (engine BotProfile as JSON).
-- A missing row = new user = normal strength. Only public play
-- is ever recorded (cards played, bids, result).
CREATE TABLE IF NOT EXISTS bot_learning (
    user_id    UUID NOT NULL REFERENCES users (id),
    game       TEXT NOT NULL,
    profile    JSONB NOT NULL,
    updated_at BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (user_id, game)
);

-- Idempotency: a match teaches the bots at most once.
CREATE TABLE IF NOT EXISTS bot_learning_applied_matches (
    match_id   UUID PRIMARY KEY,
    applied_at BIGINT NOT NULL
);
