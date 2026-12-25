-- When each matchday starts: the earlier of its own start and its first kick-off, null while
-- unknown. Rules settle and lineups are due by then.
CREATE VIEW matchday_starts AS
SELECT season_id, number,
       least(starts_at,
             (SELECT min(kicks_off_at) FROM fixtures
              WHERE fixtures.season_id = matchdays.season_id
                AND fixtures.matchday = matchdays.number)) AS starts_at
FROM matchdays;

-- A team's lineups for a matchday, as append-only versions fantasma_domain::check_lineup passed
-- under rules_version. A late one was submitted once the matchday had started.
CREATE TABLE lineups (
    team_id uuid NOT NULL REFERENCES teams ON DELETE CASCADE,
    matchday smallint NOT NULL CHECK (matchday > 0),
    version integer NOT NULL CHECK (version > 0),
    starters uuid[] NOT NULL,
    bench uuid[] NOT NULL,
    rules_version integer NOT NULL,
    late boolean NOT NULL,
    submitted_by uuid NOT NULL REFERENCES league_members ON DELETE CASCADE,
    submitted_at timestamptz NOT NULL,
    PRIMARY KEY (team_id, matchday, version)
);
CREATE INDEX lineups_submitted_by ON lineups (submitted_by);
