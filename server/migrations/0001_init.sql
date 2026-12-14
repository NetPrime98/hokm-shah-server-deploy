-- Hokm/Shelem server schema (Milestone 3).
-- Match seed + action log are server-side only (audit/replay);
-- never expose them through any client-facing API.

CREATE TABLE IF NOT EXISTS users (
    id           UUID PRIMARY KEY,
    display_name TEXT NOT NULL,
    created_at   BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS matches (
    id           UUID PRIMARY KEY,
    game         TEXT NOT NULL CHECK (game IN ('hokm', 'shelem')),
    room_code    TEXT,
    rules        JSONB NOT NULL,
    seed_hex     TEXT NOT NULL,
    action_log   JSONB NOT NULL,
    winner_team  SMALLINT,
    scores       JSONB NOT NULL,
    players      JSONB NOT NULL,
    started_at   BIGINT NOT NULL,
    finished_at  BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS matches_finished_at_idx ON matches (finished_at DESC);
CREATE INDEX IF NOT EXISTS matches_game_idx ON matches (game);
