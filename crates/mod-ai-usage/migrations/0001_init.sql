-- What workspaces spend on AI and with whose keys, how much they may, and which model does what. Workspaces and people
-- belong to other modules, so their ids have no foreign key. Money is in millionths of a US dollar.

CREATE TABLE provider_keys (
    id              uuid PRIMARY KEY,
    scope_id        uuid        NOT NULL,
    provider        text        NOT NULL,
    -- Sealed by the application's vault for this workspace and provider.
    secret          bytea       NOT NULL,
    last4           text        NOT NULL,
    -- What the provider last said of it.
    status          text        NOT NULL CHECK (status IN ('ok', 'limited', 'invalid', 'unreachable')),
    checked_at      timestamptz NOT NULL DEFAULT now(),
    limit_micro_usd bigint,
    usage_micro_usd bigint,
    added_by        uuid,
    added_at        timestamptz NOT NULL DEFAULT now(),
    UNIQUE (scope_id, provider)
);
CREATE INDEX provider_keys_added_by ON provider_keys (added_by) WHERE added_by IS NOT NULL;

CREATE TABLE limits (
    id            uuid PRIMARY KEY,
    scope_id      uuid    NOT NULL,
    -- NULL is every task, and every model. A model that ends in / stands for all that start with it.
    task          text,
    model         text,
    period        text    NOT NULL CHECK (period IN ('day', 'month')),
    cap_micro_usd bigint  CHECK (cap_micro_usd > 0),
    cap_requests  bigint  CHECK (cap_requests > 0),
    warn_percent  integer CHECK (warn_percent BETWEEN 1 AND 99),
    position      integer NOT NULL,
    CHECK (cap_micro_usd IS NOT NULL OR cap_requests IS NOT NULL),
    UNIQUE NULLS NOT DISTINCT (scope_id, period, task, model)
);

-- One row for each request to a provider, written before it is sent.
CREATE TABLE ledger (
    id                 uuid PRIMARY KEY,
    scope_id           uuid        NOT NULL,
    task               text        NOT NULL,
    model              text        NOT NULL,
    -- That one and what the gateway can put in its place.
    routes             text[]      NOT NULL CHECK (cardinality(routes) > 0),
    -- The one that answered. Until it is known, the call counts for all of `routes`.
    served_model       text,
    key_source         text        NOT NULL CHECK (key_source IN ('own', 'shared')),
    estimate_micro_usd bigint      NOT NULL CHECK (estimate_micro_usd >= 0),
    cost_micro_usd     bigint      CHECK (cost_micro_usd >= 0),
    -- One that stays held was cut off, so nobody knows what it cost.
    status             text        NOT NULL DEFAULT 'held' CHECK (status IN ('held', 'settled', 'failed')),
    created_at         timestamptz NOT NULL DEFAULT clock_timestamp(),
    settled_at         timestamptz,
    -- What counts against a limit: the cost, the estimate while that is not known, and nothing for a failure.
    spent_micro_usd    bigint      NOT NULL GENERATED ALWAYS AS (
        CASE status WHEN 'failed' THEN 0 ELSE COALESCE(cost_micro_usd, estimate_micro_usd) END) STORED,
    counted_model      text        NOT NULL GENERATED ALWAYS AS (COALESCE(served_model, model)) STORED
);
-- A report adds up two periods, from the index alone.
CREATE INDEX ledger_scope ON ledger (scope_id, created_at)
    INCLUDE (task, counted_model, key_source, status, spent_micro_usd);
-- The calls that are not in `sums`.
CREATE INDEX ledger_open ON ledger (scope_id, created_at) WHERE served_model IS NULL AND status <> 'failed';
CREATE INDEX ledger_costs ON ledger (scope_id, model, created_at) WHERE status = 'settled' AND cost_micro_usd IS NOT NULL;
CREATE INDEX ledger_created ON ledger (created_at);

-- The settled calls of which the model is known, added up by quarters of an hour: every day in every time zone begins
-- with one. This is what a call is checked against, so that it does not have to add up a month.
CREATE TABLE sums (
    scope_id        uuid        NOT NULL,
    start_at        timestamptz NOT NULL,
    task            text        NOT NULL,
    model           text        NOT NULL,
    key_source      text        NOT NULL,
    spent_micro_usd bigint      NOT NULL,
    requests        bigint      NOT NULL,
    PRIMARY KEY (scope_id, start_at, task, model, key_source)
);
CREATE INDEX sums_start ON sums (start_at);

-- A warning that was given, so that it is given once in a period.
CREATE TABLE warnings (
    scope_id     uuid        NOT NULL,
    limit_key    text        NOT NULL,
    period_start timestamptz NOT NULL,
    PRIMARY KEY (scope_id, limit_key, period_start)
);
CREATE INDEX warnings_period ON warnings (period_start);

CREATE TABLE model_rules (
    id         uuid PRIMARY KEY,
    scope_id   uuid        NOT NULL,
    name       text        NOT NULL,
    -- The name as `kit_rules::match_key` sees it.
    name_key   text        NOT NULL,
    tasks      text[]      NOT NULL CHECK (cardinality(tasks) > 0),
    conditions jsonb       NOT NULL,
    model      text        NOT NULL,
    fallbacks  text[]      NOT NULL DEFAULT '{}',
    enabled    boolean     NOT NULL DEFAULT true,
    position   integer     NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (scope_id, name_key)
);
CREATE INDEX model_rules_order ON model_rules (scope_id, position);
