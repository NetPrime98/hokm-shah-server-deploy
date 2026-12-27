-- News inbox (owner 2026-12-27): announcements sent from the
-- admin panel, read in the app from the Iranian letter beside
-- the main-menu settings gear.
CREATE TABLE IF NOT EXISTS news (
    id UUID PRIMARY KEY,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    created_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS news_created_idx ON news (created_at DESC);
