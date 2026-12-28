-- The keys of the last day, each with the request it was used for and what came of it.
CREATE TABLE claims (
    scope_id    uuid        NOT NULL,
    -- Whose key it is: an access key, a person.
    owner_id    uuid        NOT NULL,
    key         text        NOT NULL CHECK (key ~ '^[\x21-\x7e]{1,255}$'),
    -- The run that holds the key. Another one takes it over when this one must have died.
    run_id      uuid        NOT NULL,
    fingerprint bytea       NOT NULL CHECK (octet_length(fingerprint) = 32),
    -- running; written: the change is made and the answer is still to come; answered; unknown: the change is made and
    -- there will be no answer.
    state       text        NOT NULL DEFAULT 'running' CHECK (state IN ('running', 'written', 'answered', 'unknown')),
    status      integer     CHECK (status BETWEEN 200 AND 599),
    -- json and not jsonb: a repeated request gets the same bytes.
    body        json,
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (scope_id, owner_id, key),
    CHECK ((state = 'answered') = (status IS NOT NULL)),
    CHECK ((state = 'answered') = (body IS NOT NULL))
);
CREATE INDEX claims_created ON claims (created_at);
