-- Advanced admin panel (owner 2026-12-27): ban reason/duration,
-- scheduled/expiring news, report queue status, admin audit log.
ALTER TABLE users ADD COLUMN IF NOT EXISTS ban_reason TEXT;
ALTER TABLE users ADD COLUMN IF NOT EXISTS ban_until BIGINT;
ALTER TABLE news ADD COLUMN IF NOT EXISTS publish_at BIGINT;
ALTER TABLE news ADD COLUMN IF NOT EXISTS expires_at BIGINT;
ALTER TABLE reports ADD COLUMN IF NOT EXISTS status TEXT NOT NULL DEFAULT 'open';
CREATE TABLE IF NOT EXISTS admin_audit (
    id UUID PRIMARY KEY,
    action TEXT NOT NULL,
    detail TEXT NOT NULL,
    created_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS admin_audit_created_idx ON admin_audit (created_at DESC);
CREATE INDEX IF NOT EXISTS reports_status_idx ON reports (status, created_at DESC);
