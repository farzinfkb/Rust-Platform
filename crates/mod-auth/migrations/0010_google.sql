-- Google sign-in (AUTH-05): one row per started authorization-code flow (decisions §63).
-- The browser holds only a random binding cookie; `state`, `nonce` and the PKCE verifier live
-- here. A row is claimed (consumed_at) by the first callback that presents its state together
-- with the matching cookie, so a replayed callback never gets a second exchange.
CREATE TABLE google_logins (
    id               uuid PRIMARY KEY,
    -- HMAC of `state` under the server key (the raw value only travels through the browser).
    state_hash       bytea NOT NULL UNIQUE,
    -- SHA-256 of the pre-auth cookie value.
    browser_hash     bytea NOT NULL,
    -- HMAC of `nonce`; the ID token's nonce claim is hashed and compared in constant time.
    nonce_hash       bytea NOT NULL,
    -- PKCE code_verifier sealed with the server key (needed again for the token exchange).
    verifier_sealed  bytea NOT NULL,
    purpose          text NOT NULL CHECK (purpose IN ('login', 'link')),
    -- Set for `link`: the customer who started it (the callback must run in that session).
    user_id          uuid REFERENCES users(id),
    -- Same-origin relative path the panel asked to return to.
    next_path        text,
    expires_at       timestamptz NOT NULL,
    consumed_at      timestamptz,
    created_at       timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX google_logins_expiry ON google_logins (expires_at);
