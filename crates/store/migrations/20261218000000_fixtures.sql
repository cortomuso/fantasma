-- Who plays whom in each round, and when, once both clubs' pages agree on it. Each row names the
-- source revisions of the home and the away club's pages, which attribute it.
CREATE TABLE fixtures (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    season_id uuid NOT NULL,
    matchday smallint NOT NULL,
    home_club_id uuid NOT NULL,
    away_club_id uuid NOT NULL,
    kicks_off_at timestamptz,
    home_revision_id bigint NOT NULL,
    away_revision_id bigint NOT NULL,
    source registry_source NOT NULL,
    licence open_licence NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (season_id, matchday) REFERENCES matchdays (season_id, number),
    FOREIGN KEY (season_id, home_club_id) REFERENCES season_clubs,
    FOREIGN KEY (season_id, away_club_id) REFERENCES season_clubs,
    UNIQUE (season_id, matchday, home_club_id),
    UNIQUE (season_id, matchday, away_club_id),
    CHECK (home_club_id <> away_club_id)
);
CREATE INDEX fixtures_season_id_home_club_id ON fixtures (season_id, home_club_id);
CREATE INDEX fixtures_season_id_away_club_id ON fixtures (season_id, away_club_id);
