ALTER TABLE users ADD COLUMN IF NOT EXISTS device_id TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS users_device_id_idx ON users(device_id) WHERE device_id IS NOT NULL;
