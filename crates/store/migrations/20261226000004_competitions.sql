-- What a league season plays on its lineups besides the standings. The registry's competitions are
-- the real ones, such as Serie A.
CREATE TABLE league_competitions (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    league_season_id uuid NOT NULL REFERENCES league_seasons ON DELETE CASCADE,
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 80),
    -- fantasma_domain::Format.
    format jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (league_season_id, name)
);

-- Who takes part. position is the place in the draw, from 1.
CREATE TABLE league_competition_teams (
    competition_id uuid NOT NULL REFERENCES league_competitions ON DELETE CASCADE,
    team_id uuid NOT NULL REFERENCES teams ON DELETE CASCADE,
    position smallint NOT NULL CHECK (position > 0),
    PRIMARY KEY (competition_id, team_id),
    UNIQUE (competition_id, position)
);
CREATE INDEX league_competition_teams_team_id ON league_competition_teams (team_id);

CREATE TABLE league_competition_rounds (
    competition_id uuid NOT NULL REFERENCES league_competitions ON DELETE CASCADE,
    round smallint NOT NULL CHECK (round > 0),
    matchday smallint NOT NULL CHECK (matchday > 0),
    PRIMARY KEY (competition_id, round),
    UNIQUE (competition_id, matchday)
);

-- A team of the competition without a match in a round rests.
CREATE TABLE league_competition_matches (
    competition_id uuid NOT NULL,
    round smallint NOT NULL,
    slot smallint NOT NULL CHECK (slot > 0),
    home_team_id uuid NOT NULL,
    away_team_id uuid NOT NULL,
    PRIMARY KEY (competition_id, round, slot),
    FOREIGN KEY (competition_id, round) REFERENCES league_competition_rounds ON DELETE CASCADE,
    FOREIGN KEY (competition_id, home_team_id) REFERENCES league_competition_teams
        ON DELETE CASCADE,
    FOREIGN KEY (competition_id, away_team_id) REFERENCES league_competition_teams
        ON DELETE CASCADE,
    CHECK (home_team_id <> away_team_id)
);

-- What each run of the round's matchday gave a match, append-only like the runs; the newest run
-- counts. run_version is that run's, and a round with one keeps its matchday.
CREATE TABLE league_competition_results (
    competition_id uuid NOT NULL,
    round smallint NOT NULL,
    slot smallint NOT NULL,
    run_version integer NOT NULL CHECK (run_version > 0),
    home_goals integer NOT NULL CHECK (home_goals BETWEEN 0 AND 1000),
    away_goals integer NOT NULL CHECK (away_goals BETWEEN 0 AND 1000),
    home_points smallint NOT NULL CHECK (home_points >= 0),
    away_points smallint NOT NULL CHECK (away_points >= 0),
    PRIMARY KEY (competition_id, round, slot, run_version),
    FOREIGN KEY (competition_id, round, slot) REFERENCES league_competition_matches
        ON DELETE CASCADE
);

-- What the team counts for in a match at home; total is what it counts for away and in the
-- standings. Null when no competition had a round on the matchday.
ALTER TABLE team_scores
    ADD COLUMN home_total bigint CHECK (home_total BETWEEN -1000000000 AND 1000000000);
