-- A run without a set came in with a league from another server, whose fantavoti stayed there.
ALTER TABLE scoring_runs ALTER COLUMN set_id DROP NOT NULL;
