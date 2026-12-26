-- A league that came in as a file, and who brought it, so that the same account sending the same
-- bytes again finds the league rather than making another. Nobody is behind it once that account
-- is deleted, or has left the league and imported the file anew.
CREATE TABLE league_imports (
    league_id uuid PRIMARY KEY REFERENCES leagues ON DELETE CASCADE,
    account_id uuid REFERENCES accounts ON DELETE SET NULL,
    file_hash bytea NOT NULL CHECK (length(file_hash) = 32),
    imported_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (account_id, file_hash)
);
