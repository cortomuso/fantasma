-- RFC 7591 metadata. Clients created before registration existed keep both grants and the
-- authentication method their secret implies.
ALTER TABLE clients
    ADD COLUMN application_type text NOT NULL DEFAULT 'web'
        CHECK (application_type IN ('web', 'native')),
    ADD COLUMN token_endpoint_auth_method text NOT NULL DEFAULT 'none'
        CHECK (token_endpoint_auth_method IN ('none', 'client_secret_basic', 'client_secret_post')),
    ADD COLUMN grant_types text[] NOT NULL DEFAULT '{authorization_code,refresh_token}',
    -- RFC 7592: the bearer token a registrant manages its client with; NULL for admin-created ones.
    ADD COLUMN registration_token_hash bytea CHECK (length(registration_token_hash) = 32);

UPDATE clients SET token_endpoint_auth_method = 'client_secret_basic' WHERE secret_hash IS NOT NULL;

ALTER TABLE clients
    ALTER COLUMN application_type DROP DEFAULT,
    ALTER COLUMN token_endpoint_auth_method DROP DEFAULT,
    ALTER COLUMN grant_types DROP DEFAULT,
    ADD CHECK ((secret_hash IS NULL) = (token_endpoint_auth_method = 'none')),
    ADD CHECK (application_type = 'web' OR secret_hash IS NULL);
