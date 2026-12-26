-- A match without an away team is a bye: the home team goes through without playing. The matches
-- of a cup stage are written once the stage before says who plays them.
ALTER TABLE league_competition_matches ALTER COLUMN away_team_id DROP NOT NULL;
