-- Per-user welcome letter (owner 2026-12-28): inserted once at
-- account creation, shown only to that user in the news inbox.
CREATE TABLE IF NOT EXISTS user_news (
    id UUID PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users (id),
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    UNIQUE (user_id, kind)
);
CREATE INDEX IF NOT EXISTS user_news_user_idx ON user_news (user_id, created_at DESC);
