-- Admin shop section (owner 2026-12-28): catalog names/currency
-- on the server (price authority), seeded from the app catalog.
-- ON CONFLICT DO NOTHING: admin price/active edits must survive
-- restarts (migrations run every boot).
ALTER TABLE catalog_items ADD COLUMN IF NOT EXISTS name_fa TEXT NOT NULL DEFAULT '';
ALTER TABLE catalog_items ADD COLUMN IF NOT EXISTS currency TEXT NOT NULL DEFAULT 'shahi';
INSERT INTO catalog_items (id, item_type, price_shahi, active, name_fa, currency) VALUES
    ('deck_achaemenid', 'deck', 400, TRUE, 'دسته هخامنشی', 'shahi'),
    ('deck_parthian', 'deck', 800, TRUE, 'دسته اشکانی', 'ashrafi'),
    ('deck_sassanid', 'deck', 400, TRUE, 'دسته ساسانی', 'shahi'),
    ('deck_safavid', 'deck', 1000, TRUE, 'دسته صفوی', 'ashrafi'),
    ('deck_qajar', 'deck', 800, TRUE, 'دسته قاجاری', 'ashrafi'),
    ('deck_pahlavi', 'deck', 400, TRUE, 'دسته پهلوی', 'shahi'),
    ('deck_isfahan', 'deck', 600, TRUE, 'دسته کاشی اصفهان', 'ashrafi'),
    ('deck_garden', 'deck', 600, TRUE, 'دسته باغ ایرانی', 'ashrafi'),
    ('deck_simorgh', 'deck', 800, TRUE, 'دسته سیمرغ و شب', 'ashrafi'),
    ('deck_kilim', 'deck', 700, TRUE, 'دسته گلیم قشقایی', 'ashrafi'),
    ('deck_classic', 'deck', 0, TRUE, 'دسته کلاسیک', 'ashrafi'),
    ('deck_minimal', 'deck', 0, TRUE, 'دسته مینیمال سفید', 'ashrafi'),
    ('table_wooden', 'table', 0, TRUE, 'میز چوبی شاهی', 'ashrafi'),
    ('table_isfahan_tile', 'table', 700, TRUE, 'میز کاشی اصفهان', 'ashrafi'),
    ('table_red_carpet', 'table', 800, TRUE, 'میز فرش قرمز', 'ashrafi'),
    ('table_iranian_garden', 'table', 700, TRUE, 'میز باغ ایرانی', 'ashrafi'),
    ('table_royal_night', 'table', 350, TRUE, 'میز شب سلطنتی', 'shahi'),
    ('table_hybrid_ancient', 'table', 1000, TRUE, 'میز باستانی', 'ashrafi'),
    ('table_hybrid_achaemenid', 'table', 1000, TRUE, 'میز هخامنشی', 'ashrafi'),
    ('table_hybrid_sassanid', 'table', 1000, TRUE, 'میز ساسانی', 'ashrafi'),
    ('table_hybrid_yalda', 'table', 1200, TRUE, 'میز یلدا', 'ashrafi'),
    ('table_hybrid_nowruz', 'table', 1200, TRUE, 'میز نوروز', 'ashrafi'),
    ('table_hybrid_pahlavi', 'table', 1400, TRUE, 'میز پهلوی', 'ashrafi'),
    ('frame_gold', 'frame', 500, TRUE, 'قاب طلایی', 'ashrafi'),
    ('frame_jeweled', 'frame', 300, TRUE, 'قاب جواهرنشان', 'shahi'),
    ('frame_anim_wave', 'frame', 900, TRUE, 'قاب متحرک موج فیروزه', 'ashrafi'),
    ('frame_anim_gold', 'frame', 1000, TRUE, 'قاب متحرک برق طلا', 'ashrafi'),
    ('frame_anim_fire', 'frame', 1200, TRUE, 'قاب متحرک شعله آتش', 'ashrafi'),
    ('frame_anim_simorgh', 'frame', 600, TRUE, 'قاب متحرک بال سیمرغ', 'shahi'),
    ('frame_code_royal_sun', 'frame', 1400, TRUE, 'قاب خورشید سلطنتی', 'ashrafi'),
    ('frame_code_turquoise_girih', 'frame', 1600, TRUE, 'قاب گره فیروزه‌ای', 'ashrafi'),
    ('frame_code_simorgh_flame', 'frame', 1800, TRUE, 'قاب شعله سیمرغ', 'ashrafi'),
    ('frame_code_emerald_crown', 'frame', 2000, TRUE, 'قاب تاج زمردی', 'ashrafi')
ON CONFLICT (id) DO UPDATE SET
    name_fa = CASE WHEN catalog_items.name_fa = '' THEN EXCLUDED.name_fa ELSE catalog_items.name_fa END,
    currency = EXCLUDED.currency,
    item_type = EXCLUDED.item_type;
