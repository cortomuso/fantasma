-- What changed in each league, numbered by leagues.last_change. That row stays locked until the
-- change commits, so a reader never sees a number before the ones below it, as it could with a
-- sequence. Its clock runs under that lock too, so happened_at follows seq.
ALTER TABLE leagues ADD COLUMN last_change bigint NOT NULL DEFAULT 0;
CREATE TABLE league_changes (
    league_id uuid NOT NULL REFERENCES leagues ON DELETE CASCADE,
    seq bigint NOT NULL,
    happened_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    kind text NOT NULL,
    subject jsonb NOT NULL,
    PRIMARY KEY (league_id, seq)
);
