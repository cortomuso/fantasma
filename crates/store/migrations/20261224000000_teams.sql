-- A member's team for a league season. It references the membership, never the account, so it
-- outlives a deleted account (#93).
CREATE TABLE teams (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    league_season_id uuid NOT NULL REFERENCES league_seasons ON DELETE CASCADE,
    member_id uuid NOT NULL REFERENCES league_members ON DELETE CASCADE,
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 40),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (member_id, league_season_id),
    UNIQUE (league_season_id, id)
);

-- Append-only: a player who leaves a team keeps their entry, with released_at set. The role is the
-- registry's for the season when the player joined, so a later registry change does not rewrite a
-- roster. Credits are never stored: the newest rules' budget less the prices of the entries held.
CREATE TABLE roster_entries (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    team_id uuid NOT NULL,
    league_season_id uuid NOT NULL,
    player_id uuid NOT NULL REFERENCES players,
    role player_position NOT NULL,
    price integer NOT NULL CHECK (price > 0),
    acquired_at timestamptz NOT NULL DEFAULT now(),
    released_at timestamptz,
    FOREIGN KEY (league_season_id, team_id) REFERENCES teams (league_season_id, id)
        ON DELETE CASCADE,
    CHECK (acquired_at <= released_at)
);
CREATE UNIQUE INDEX roster_entries_held ON roster_entries (league_season_id, player_id)
    WHERE released_at IS NULL;
CREATE INDEX roster_entries_team_id ON roster_entries (team_id);
