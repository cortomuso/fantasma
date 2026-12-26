-- Final sets whose leagues are not all in scoring_queue yet. Publishing a set writes one row here,
-- whoever follows it: a row for each of 100k leagues took 0.8 s of the publication.
CREATE TABLE sets_to_queue (
    set_id uuid PRIMARY KEY REFERENCES fantavoti_sets,
    -- The last league season looked at, in id order.
    after uuid
);
INSERT INTO sets_to_queue (set_id) SELECT id FROM fantavoti_sets WHERE final;

DROP INDEX league_seasons_publisher_id;
CREATE INDEX league_seasons_publisher_id ON league_seasons (publisher_id, season_id, id)
    WHERE publisher_id IS NOT NULL;

-- League matchdays to look at. An entry holds no decision: whoever takes it finds what to score,
-- or that there is nothing to. Taking one puts due_at off, so an entry whose taker dies comes back.
-- One with a failure waits for another set, publisher or request.
CREATE TABLE scoring_queue (
    league_season_id uuid NOT NULL REFERENCES league_seasons ON DELETE CASCADE,
    matchday smallint NOT NULL CHECK (matchday > 0),
    due_at timestamptz NOT NULL DEFAULT statement_timestamp(),
    attempts integer NOT NULL DEFAULT 0,
    failure text,
    PRIMARY KEY (league_season_id, matchday)
);
CREATE INDEX scoring_queue_due_at ON scoring_queue (due_at) WHERE failure IS NULL;

-- The set a league matchday is scored with: the newest final one the followed publisher sent for
-- the formula in effect.
CREATE FUNCTION final_set_in_effect(league_season_id uuid, matchday smallint)
RETURNS SETOF fantavoti_sets LANGUAGE sql STABLE PARALLEL SAFE ROWS 1 AS $$
    SELECT sets.*
    FROM league_seasons AS season
         CROSS JOIN rules_in_effect(season.id, final_set_in_effect.matchday) AS rules
         JOIN fantavoti_sets AS sets ON sets.publisher_id = season.publisher_id
                                    AND sets.season_id = season.season_id
                                    AND sets.matchday = final_set_in_effect.matchday
                                    AND sets.formula_hash = rules.formula_hash
    WHERE season.id = final_set_in_effect.league_season_id AND sets.final
    ORDER BY sets.version DESC
    LIMIT 1
$$;

-- What a league matchday was scored with, as append-only versions; the newest counts. deadline is
-- when the matchday started as known then: rosters, roles and lineups carried over are those of
-- that moment. A member asked for the run, or nobody did for an automatic one.
CREATE TABLE scoring_runs (
    league_season_id uuid NOT NULL REFERENCES league_seasons ON DELETE CASCADE,
    matchday smallint NOT NULL CHECK (matchday > 0),
    version integer NOT NULL CHECK (version > 0),
    set_id uuid NOT NULL REFERENCES fantavoti_sets,
    rules_version integer NOT NULL,
    deadline timestamptz NOT NULL,
    requested_by uuid REFERENCES league_members ON DELETE CASCADE,
    scored_at timestamptz NOT NULL,
    PRIMARY KEY (league_season_id, matchday, version)
);
CREATE INDEX scoring_runs_requested_by ON scoring_runs (requested_by)
    WHERE requested_by IS NOT NULL;

-- What a run gave each team, in hundredths. fielded and fantavoti run parallel to the lineup's
-- starters: who counted in each place, and for how much, null where nobody did. A team no lineup
-- counted for has zero and no lineup. The bound keeps any sum of totals within a bigint.
CREATE TABLE team_scores (
    league_season_id uuid NOT NULL,
    matchday smallint NOT NULL,
    version integer NOT NULL,
    team_id uuid NOT NULL,
    lineup_matchday smallint,
    lineup_version integer,
    fielded uuid[],
    fantavoti integer[],
    total bigint NOT NULL CHECK (total BETWEEN -1000000000 AND 1000000000),
    PRIMARY KEY (league_season_id, matchday, version, team_id) INCLUDE (total),
    FOREIGN KEY (league_season_id, matchday, version) REFERENCES scoring_runs ON DELETE CASCADE,
    FOREIGN KEY (league_season_id, team_id) REFERENCES teams (league_season_id, id)
        ON DELETE CASCADE,
    CHECK (num_nulls(lineup_matchday, lineup_version, fielded, fantavoti) IN (0, 4)),
    CHECK (cardinality(fielded) = cardinality(fantavoti))
);

-- Each team's total over the matchdays its league season has scored, by their newest runs. Every
-- run writes it again from team_scores in its own transaction.
CREATE TABLE standings (
    league_season_id uuid NOT NULL,
    team_id uuid NOT NULL,
    total bigint NOT NULL,
    matchdays smallint NOT NULL,
    PRIMARY KEY (league_season_id, team_id),
    FOREIGN KEY (league_season_id, team_id) REFERENCES teams (league_season_id, id)
        ON DELETE CASCADE
);
