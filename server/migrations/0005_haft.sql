-- Haft va Chahar (هفت و چهار) as third game kind: match records may
-- carry game = 'haft'. Idempotent like the other migrations (the
-- runner re-applies every file on startup).
ALTER TABLE matches DROP CONSTRAINT IF EXISTS matches_game_check;
ALTER TABLE matches ADD CONSTRAINT matches_game_check
    CHECK (game IN ('hokm', 'shelem', 'haft'));
