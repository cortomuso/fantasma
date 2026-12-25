-- Whether the publisher expects to add nothing. Sets before this column were sent once their
-- matchday was complete.
ALTER TABLE fantavoti_sets ADD COLUMN final boolean NOT NULL DEFAULT true;
ALTER TABLE fantavoti_sets ALTER COLUMN final DROP DEFAULT;
