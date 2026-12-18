-- Italian Wikipedia's club-season pages list the squads, under CC BY-SA 4.0. Nothing below uses the
-- new values, which Postgres allows only once this transaction commits.
ALTER TYPE registry_source ADD VALUE 'itwiki';
ALTER TYPE open_licence ADD VALUE 'CC-BY-SA-4.0';

-- The fantacalcio role belongs to the season, and a row names the source revision it was read from,
-- which is what attributes it. The table is empty, so neither column needs a backfill.
ALTER TABLE squad_members
    ADD COLUMN role player_position NOT NULL,
    ADD COLUMN revision_id bigint NOT NULL;
