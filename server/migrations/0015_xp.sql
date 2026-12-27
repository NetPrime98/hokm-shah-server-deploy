-- XP level model (owner 2026-12-27): level from experience,
-- never decreases. Retroactive: wins*30 + losses*12.
ALTER TABLE player_ratings ADD COLUMN IF NOT EXISTS xp BIGINT NOT NULL DEFAULT 0;
UPDATE player_ratings SET xp = GREATEST(xp, wins * 30 + losses * 12);
