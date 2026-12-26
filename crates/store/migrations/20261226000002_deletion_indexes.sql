-- Exporting an account, and deleting an account, a league or a client, find rows by these columns.
-- Without an index each reads the whole table, once per member for what a member created. Former
-- members count, so league_members_league_id holds them too.
DROP INDEX league_members_league_id;
CREATE INDEX league_members_league_id ON league_members (league_id, id);
CREATE INDEX league_members_account_id ON league_members (account_id);
CREATE INDEX league_rules_created_by ON league_rules (created_by);
CREATE INDEX league_invites_created_by ON league_invites (created_by);
CREATE INDEX grants_client_id ON grants (client_id);
CREATE INDEX refresh_tokens_client_id ON refresh_tokens (client_id);
CREATE INDEX authorization_codes_account_id ON authorization_codes (account_id);
CREATE INDEX authorization_codes_client_id ON authorization_codes (client_id);
CREATE INDEX webauthn_ceremonies_account_id ON webauthn_ceremonies (account_id)
    WHERE account_id IS NOT NULL;
