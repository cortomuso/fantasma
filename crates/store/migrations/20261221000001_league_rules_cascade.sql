-- Members are only deleted with their league, which deletes its rules too; without the cascade
-- the members' deletion trips this reference first and the league cannot be deleted.
ALTER TABLE league_rules
    DROP CONSTRAINT league_rules_created_by_fkey,
    ADD CONSTRAINT league_rules_created_by_fkey
        FOREIGN KEY (created_by) REFERENCES league_members ON DELETE CASCADE;
