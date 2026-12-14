-- شمار بازیکن (player rating), online track — owner 2026-12-13.
-- Server-authoritative Elo (server/src/rating.rs, docs/rating-system.md).
-- One row per user; leaderboard = ORDER BY points DESC.
CREATE TABLE IF NOT EXISTS player_ratings (
    user_id     UUID PRIMARY KEY REFERENCES users (id),
    points      BIGINT NOT NULL DEFAULT 1000,
    wins        BIGINT NOT NULL DEFAULT 0,
    losses      BIGINT NOT NULL DEFAULT 0,
    streak      BIGINT NOT NULL DEFAULT 0,
    best_streak BIGINT NOT NULL DEFAULT 0,
    last_delta  BIGINT NOT NULL DEFAULT 0,
    updated_at  BIGINT NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS player_ratings_points_idx
    ON player_ratings (points DESC);

-- Idempotency: a match's rating is applied at most once.
CREATE TABLE IF NOT EXISTS rating_applied_matches (
    match_id   UUID PRIMARY KEY,
    applied_at BIGINT NOT NULL
);
