-- WebAuthn credentials. `credential` is the relying-party library's serialised passkey: public key,
-- algorithm and signature counter, never a secret.
CREATE TABLE passkeys (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    account_id uuid NOT NULL REFERENCES accounts ON DELETE CASCADE,
    credential_id bytea NOT NULL UNIQUE CHECK (length(credential_id) BETWEEN 1 AND 1023),
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 100),
    credential jsonb NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    last_used_at timestamptz
);
CREATE INDEX passkeys_account_id ON passkeys (account_id);

-- A registration or sign-in in progress: the challenge the browser must sign, kept server side
-- and consumed once. Registrations belong to the signed-in account; sign-ins to no one yet.
CREATE TABLE webauthn_ceremonies (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    kind text NOT NULL CHECK (kind IN ('register', 'authenticate')),
    account_id uuid REFERENCES accounts ON DELETE CASCADE,
    state jsonb NOT NULL,
    expires_at timestamptz NOT NULL,
    CHECK ((kind = 'register') = (account_id IS NOT NULL))
);
CREATE INDEX webauthn_ceremonies_expires_at ON webauthn_ceremonies (expires_at);
