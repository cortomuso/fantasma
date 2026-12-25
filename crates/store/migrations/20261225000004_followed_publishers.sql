-- Whose fantavoti the league plays the season with. A publisher outlives its account, so one that
-- was deleted is still followed until the league picks another.
ALTER TABLE league_seasons ADD COLUMN publisher_id uuid REFERENCES publishers;
CREATE INDEX league_seasons_publisher_id ON league_seasons (publisher_id, season_id)
    WHERE publisher_id IS NOT NULL;

-- The key of a formula in fantavoto_formulas. A generated column takes only immutable functions and
-- convert_to is stable, for conversions can be redefined, but a UTF8 database converts nothing here.
CREATE FUNCTION fantavoto_formula_hash(source text)
RETURNS bytea LANGUAGE sql IMMUTABLE PARALLEL SAFE
RETURN sha256(convert_to(source, 'UTF8'));

-- Counting the formulas of a publisher's 100k leagues took 1.1 s when each document was read for
-- its formula. With the hash in the index that finds the rules in effect it takes 0.14 s.
ALTER TABLE league_rules
    ADD COLUMN formula_hash bytea
        GENERATED ALWAYS AS (fantavoto_formula_hash(document ->> 'fantavoto')) STORED,
    DROP CONSTRAINT league_rules_pkey,
    ADD PRIMARY KEY (league_season_id, version) INCLUDE (effective_from_matchday, formula_hash);
DROP INDEX league_rules_matchday;
