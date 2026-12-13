-- What each user has allowed each application to do; consent is asked only for what is missing.
CREATE TABLE grants (
    account_id uuid NOT NULL REFERENCES accounts ON DELETE CASCADE,
    client_id uuid NOT NULL REFERENCES clients ON DELETE CASCADE,
    scopes text[] NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, client_id)
);
