-- Who fantavoti come from. What it published outlives a deleted account, as memberships do.
CREATE TABLE publishers (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    account_id uuid REFERENCES accounts ON DELETE SET NULL,
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 80),
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX publishers_account_id ON publishers (account_id, id);

-- The exact text of every formula fantavoti were published for; each one compiled. The key is a
-- hash because an index entry cannot hold the 4096 bytes a formula may have.
CREATE TABLE fantavoto_formulas (
    hash bytea PRIMARY KEY CHECK (hash = sha256(convert_to(source, 'UTF8'))),
    source text NOT NULL
);

-- The fantavoti, in hundredths, a publisher's formula gives the players of a matchday, as
-- append-only versions. players is ordered by id and fantavoti runs parallel to it.
CREATE TABLE fantavoti_sets (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    publisher_id uuid NOT NULL REFERENCES publishers,
    season_id uuid NOT NULL,
    matchday smallint NOT NULL,
    formula_hash bytea NOT NULL REFERENCES fantavoto_formulas,
    version integer NOT NULL CHECK (version > 0),
    players uuid[] NOT NULL,
    fantavoti integer[] NOT NULL,
    published_at timestamptz NOT NULL,
    UNIQUE (publisher_id, season_id, matchday, formula_hash, version),
    FOREIGN KEY (season_id, matchday) REFERENCES matchdays (season_id, number),
    CHECK (cardinality(players) > 0 AND cardinality(players) = cardinality(fantavoti))
);
