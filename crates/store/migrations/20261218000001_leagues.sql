-- A league outlives seasons and accounts: a membership keeps its row and name when its account
-- is deleted, so other members' history stays whole (#93).
CREATE TYPE league_role AS ENUM ('owner', 'admin', 'member');

CREATE TABLE leagues (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 80),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE league_members (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    league_id uuid NOT NULL REFERENCES leagues ON DELETE CASCADE,
    account_id uuid REFERENCES accounts ON DELETE SET NULL,
    display_name text NOT NULL CHECK (length(display_name) BETWEEN 1 AND 40),
    role league_role NOT NULL,
    joined_at timestamptz NOT NULL DEFAULT now(),
    left_at timestamptz,
    CHECK (joined_at <= left_at)
);
CREATE UNIQUE INDEX league_members_owner ON league_members (league_id)
    WHERE role = 'owner' AND left_at IS NULL;
CREATE UNIQUE INDEX league_members_account ON league_members (account_id, league_id)
    WHERE left_at IS NULL;
CREATE INDEX league_members_league_id ON league_members (league_id, id) WHERE left_at IS NULL;

CREATE TABLE league_seasons (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    league_id uuid NOT NULL REFERENCES leagues ON DELETE CASCADE,
    season_id uuid NOT NULL REFERENCES seasons,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (league_id, season_id)
);

-- Codes live only with whoever shares them; the database keeps their SHA-256.
CREATE TABLE league_invites (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    token_hash bytea NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    league_id uuid NOT NULL REFERENCES leagues ON DELETE CASCADE,
    created_by uuid NOT NULL REFERENCES league_members,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    max_uses integer CHECK (max_uses > 0),
    uses integer NOT NULL DEFAULT 0 CHECK (uses >= 0 AND uses <= max_uses),
    revoked_at timestamptz
);
CREATE INDEX league_invites_league_id ON league_invites (league_id, id);
