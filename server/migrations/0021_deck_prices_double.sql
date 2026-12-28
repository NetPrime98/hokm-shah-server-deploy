-- Deck prices doubled (owner 2026-12-28: «قیمت کل دسته ها رو
-- ۱۰۰ درصد بیشتر کن»). Migrations run every boot, so each
-- update only fires from the known old price; admin edits
-- after that are not overwritten. Free decks stay 0.
-- Owned decks are unaffected (inventory rows untouched).
UPDATE catalog_items SET price = 800 WHERE id = 'deck_achaemenid' AND price = 400;
UPDATE catalog_items SET price = 1600 WHERE id = 'deck_parthian' AND price = 800;
UPDATE catalog_items SET price = 800 WHERE id = 'deck_sassanid' AND price = 400;
UPDATE catalog_items SET price = 2000 WHERE id = 'deck_safavid' AND price = 1000;
UPDATE catalog_items SET price = 1600 WHERE id = 'deck_qajar' AND price = 800;
UPDATE catalog_items SET price = 800 WHERE id = 'deck_pahlavi' AND price = 400;
UPDATE catalog_items SET price = 1200 WHERE id = 'deck_isfahan' AND price = 600;
UPDATE catalog_items SET price = 1200 WHERE id = 'deck_garden' AND price = 600;
UPDATE catalog_items SET price = 1600 WHERE id = 'deck_simorgh' AND price = 800;
UPDATE catalog_items SET price = 1400 WHERE id = 'deck_kilim' AND price = 700;
