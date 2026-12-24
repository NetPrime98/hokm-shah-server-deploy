-- Seed شاهی shop catalog (owner 2026-12-23). inventory.item_id
-- references catalog_items(id); without these rows every purchase
-- with enough balance failed FK and returned 503 (2026-12-24).
INSERT INTO catalog_items (id, item_type, price_shahi, active) VALUES
    ('deck_achaemenid', 'deck', 400, TRUE),
    ('deck_sassanid', 'deck', 400, TRUE),
    ('deck_pahlavi', 'deck', 400, TRUE),
    ('table_royal_night', 'table', 350, TRUE),
    ('frame_jeweled', 'frame', 300, TRUE),
    ('frame_anim_simorgh', 'frame', 600, TRUE),
    ('referral_claimed', 'marker', 0, FALSE)
ON CONFLICT (id) DO UPDATE SET
    item_type = EXCLUDED.item_type,
    price_shahi = EXCLUDED.price_shahi,
    active = EXCLUDED.active;
