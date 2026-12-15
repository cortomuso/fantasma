-- The football registry, imported only from openly licensed sources. Every row records its source
-- and the licence it was published under; open_licence has no value for any other licence.
CREATE TYPE registry_source AS ENUM ('wikidata', 'openfootball');
CREATE TYPE open_licence AS ENUM ('CC0-1.0');
-- Not `position`: Postgres reserves that word as a type name, so it would need quoting everywhere.
CREATE TYPE player_position AS ENUM ('goalkeeper', 'defender', 'midfielder', 'forward');

-- Entities carry their source's own key, so an importer upserts on (source, source_id).
CREATE TABLE competitions (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    name text NOT NULL,
    source registry_source NOT NULL,
    source_id text NOT NULL,
    licence open_licence NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (source, source_id)
);

CREATE TABLE seasons (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    competition_id uuid NOT NULL REFERENCES competitions,
    name text NOT NULL,
    starts_on date NOT NULL,
    ends_on date NOT NULL,
    source registry_source NOT NULL,
    source_id text NOT NULL,
    licence open_licence NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (source, source_id),
    UNIQUE (competition_id, name),
    CHECK (starts_on < ends_on)
);

CREATE TABLE clubs (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    name text NOT NULL,
    source registry_source NOT NULL,
    source_id text NOT NULL,
    licence open_licence NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (source, source_id)
);

CREATE TABLE players (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    name text NOT NULL,
    date_of_birth date,
    position player_position,
    source registry_source NOT NULL,
    source_id text NOT NULL,
    licence open_licence NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (source, source_id)
);

-- Memberships and matchdays are keyed by what they belong to, so they need no source_id.
CREATE TABLE season_clubs (
    season_id uuid NOT NULL REFERENCES seasons,
    club_id uuid NOT NULL REFERENCES clubs,
    source registry_source NOT NULL,
    licence open_licence NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (season_id, club_id)
);

CREATE TABLE squad_members (
    season_id uuid NOT NULL,
    club_id uuid NOT NULL,
    player_id uuid NOT NULL REFERENCES players,
    shirt_number smallint CHECK (shirt_number BETWEEN 1 AND 99),
    joined_on date,
    left_on date,
    source registry_source NOT NULL,
    licence open_licence NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (season_id, player_id, club_id),
    FOREIGN KEY (season_id, club_id) REFERENCES season_clubs,
    CHECK (joined_on <= left_on)
);
CREATE INDEX squad_members_season_id_club_id ON squad_members (season_id, club_id);

-- Kickoff facts only: the lineup deadline is a league rule.
CREATE TABLE matchdays (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    season_id uuid NOT NULL REFERENCES seasons,
    number smallint NOT NULL CHECK (number > 0),
    starts_at timestamptz,
    ends_at timestamptz,
    source registry_source NOT NULL,
    licence open_licence NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (season_id, number),
    CHECK (starts_at <= ends_at)
);
