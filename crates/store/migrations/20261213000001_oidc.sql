-- Where the browser goes after signing in, when sign-in interrupted an authorization request.
ALTER TABLE magic_links ADD COLUMN return_to text;

-- ES256 keys, PKCS#8 sealed with the key-encryption key. A key is published from creation,
-- signs from activates_at, and stays published until retires_at so tokens it signed still verify.
CREATE TABLE signing_keys (
    kid text PRIMARY KEY,
    sealed_pkcs8 bytea NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    activates_at timestamptz NOT NULL,
    retires_at timestamptz
);

CREATE TABLE clients (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    name text NOT NULL CHECK (length(name) BETWEEN 1 AND 100),
    redirect_uris text[] NOT NULL CHECK (cardinality(redirect_uris) > 0),
    -- Confidential clients only; public clients authenticate with PKCE alone.
    secret_hash bytea CHECK (length(secret_hash) = 32),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE authorization_codes (
    code_hash bytea PRIMARY KEY CHECK (length(code_hash) = 32),
    client_id uuid NOT NULL REFERENCES clients ON DELETE CASCADE,
    account_id uuid NOT NULL REFERENCES accounts ON DELETE CASCADE,
    redirect_uri text NOT NULL,
    scope text NOT NULL,
    code_challenge text NOT NULL,
    nonce text,
    auth_time timestamptz NOT NULL,
    expires_at timestamptz NOT NULL
);
CREATE INDEX authorization_codes_expires_at ON authorization_codes (expires_at);
