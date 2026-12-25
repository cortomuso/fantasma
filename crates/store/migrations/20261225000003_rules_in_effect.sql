-- The rules a matchday is played under: the newest version that applies from it or earlier. The
-- planner inlines it, so a query that calls it for many league seasons still reads by index.
CREATE FUNCTION rules_in_effect(league_season_id uuid, matchday smallint)
RETURNS SETOF league_rules LANGUAGE sql STABLE PARALLEL SAFE ROWS 1 AS $$
    SELECT * FROM league_rules AS rules
    WHERE rules.league_season_id = rules_in_effect.league_season_id
      AND rules.effective_from_matchday <= rules_in_effect.matchday
    ORDER BY rules.version DESC
    LIMIT 1
$$;
