-- Shop & شاهی (Shahi) wallet schema. Design: docs/shop-design.md.
-- Balances change only server-side; every change writes a ledger entry.

CREATE TABLE IF NOT EXISTS wallets (
    user_id       UUID PRIMARY KEY REFERENCES users (id),
    balance_shahi BIGINT NOT NULL DEFAULT 0 CHECK (balance_shahi >= 0),
    updated_at    BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS wallet_ledger (
    id            UUID PRIMARY KEY,
    user_id       UUID NOT NULL REFERENCES users (id),
    delta_shahi   BIGINT NOT NULL,
    balance_after BIGINT NOT NULL CHECK (balance_after >= 0),
    reason        TEXT NOT NULL,
    reference     TEXT,
    created_at    BIGINT NOT NULL
);

-- One grant per (user, reason, reference): replays cannot double-credit.
CREATE UNIQUE INDEX IF NOT EXISTS wallet_ledger_grant_uidx
    ON wallet_ledger (user_id, reason, reference)
    WHERE reference IS NOT NULL;
CREATE INDEX IF NOT EXISTS wallet_ledger_user_idx
    ON wallet_ledger (user_id, created_at DESC);

CREATE TABLE IF NOT EXISTS catalog_items (
    id          TEXT PRIMARY KEY,
    item_type   TEXT NOT NULL,
    price_shahi BIGINT NOT NULL CHECK (price_shahi >= 0),
    active      BOOLEAN NOT NULL DEFAULT TRUE,
    metadata    JSONB NOT NULL DEFAULT '{}'::jsonb
);

CREATE TABLE IF NOT EXISTS inventory (
    user_id     UUID NOT NULL REFERENCES users (id),
    item_id     TEXT NOT NULL REFERENCES catalog_items (id),
    acquired_at BIGINT NOT NULL,
    PRIMARY KEY (user_id, item_id)
);
