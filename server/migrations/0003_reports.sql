-- Player reports (chat/moderation hook). Design: docs/server-design.md.

CREATE TABLE IF NOT EXISTS reports (
    id               UUID PRIMARY KEY,
    reporter_user_id UUID NOT NULL REFERENCES users (id),
    reported_user_id UUID REFERENCES users (id),
    room_id          UUID,
    reason           TEXT,
    created_at       BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS reports_reported_idx
    ON reports (reported_user_id, created_at DESC);
