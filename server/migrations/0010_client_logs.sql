-- Bug/crash logs (owner 2026-12-21): app batches via POST
-- /client-logs, server errors/panics with source='server', read
-- back via GET /admin/api/logs. No raw IP or personal data is
-- stored (sanitized server-side before insert). Retention 30 days
-- + 5000-row cap, pruned on insert/read and hourly.
CREATE TABLE IF NOT EXISTS client_logs (
    id              UUID PRIMARY KEY,
    created_at      BIGINT NOT NULL,
    source          TEXT NOT NULL,
    level           TEXT NOT NULL,
    category        TEXT NOT NULL,
    app_version     TEXT,
    device_model    TEXT,
    android_version TEXT,
    message         TEXT NOT NULL,
    stack           TEXT,
    context         JSONB
);

CREATE INDEX IF NOT EXISTS client_logs_created_idx
    ON client_logs (created_at DESC);
CREATE INDEX IF NOT EXISTS client_logs_category_idx
    ON client_logs (category, created_at DESC);
