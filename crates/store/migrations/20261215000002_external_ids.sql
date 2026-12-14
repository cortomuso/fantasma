-- Clients the operator trusts to maintain the shared external ID mappings. They authenticate with
-- their secret alone, with no user in the loop, so only a confidential client can be one.
ALTER TABLE clients
    ADD COLUMN registry_writer boolean NOT NULL DEFAULT false,
    ADD CHECK (NOT registry_writer OR secret_hash IS NOT NULL);

-- Provider ids are opaque: Fantasma stores which registry player one names, never what it means.
CREATE TABLE external_ids (
    namespace text CHECK (namespace ~ '^[a-z0-9][a-z0-9-]{0,31}$'),
    external_id text CHECK (external_id ~ '^[!-~]{1,64}$'),
    player_id uuid NOT NULL REFERENCES players ON DELETE CASCADE,
    -- The registry writer that last changed the mapping. Every client reads the mapping, so it
    -- outlives the writer.
    client_id uuid REFERENCES clients ON DELETE SET NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (namespace, external_id)
);
CREATE INDEX external_ids_player_id ON external_ids (player_id);
