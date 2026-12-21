-- A league season's rules, as append-only versions of the document fantasma_domain::Rules checks.
-- A version applies from its matchday on, until a later version takes over; it is only accepted
-- for a matchday that has not started, so a scored matchday keeps the rules it was scored under.
CREATE TABLE league_rules (
    league_season_id uuid NOT NULL REFERENCES league_seasons ON DELETE CASCADE,
    version integer NOT NULL CHECK (version > 0),
    effective_from_matchday smallint NOT NULL CHECK (effective_from_matchday > 0),
    schema_version smallint NOT NULL CHECK (schema_version > 0),
    document jsonb NOT NULL,
    created_by uuid NOT NULL REFERENCES league_members,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (league_season_id, version)
);
CREATE INDEX league_rules_matchday ON league_rules (league_season_id, effective_from_matchday);
