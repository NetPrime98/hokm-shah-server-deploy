-- Google sign-in + unique username + friends (lobby chat is ephemeral).
ALTER TABLE users ADD COLUMN IF NOT EXISTS username TEXT;
ALTER TABLE users ADD COLUMN IF NOT EXISTS google_sub TEXT;
ALTER TABLE users ADD COLUMN IF NOT EXISTS avatar_id BIGINT NOT NULL DEFAULT 1;
ALTER TABLE users ADD COLUMN IF NOT EXISTS username_changed_at BIGINT;
CREATE UNIQUE INDEX IF NOT EXISTS users_username_lower_idx
    ON users (lower(username)) WHERE username IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS users_google_sub_idx
    ON users (google_sub) WHERE google_sub IS NOT NULL;
CREATE TABLE IF NOT EXISTS friendships (
    user_a UUID NOT NULL,
    user_b UUID NOT NULL,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (user_a, user_b)
);
CREATE TABLE IF NOT EXISTS friend_requests (
    from_user UUID NOT NULL,
    to_user UUID NOT NULL,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (from_user, to_user)
);
