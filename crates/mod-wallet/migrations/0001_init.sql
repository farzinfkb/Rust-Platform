-- Double-entry ledger. Every movement is one transaction whose entries sum to zero per
-- currency. User accounts keep a cached balance (row-locked on change, never below zero);
-- system accounts (sales, refunds, gateway clearing, adjustments, rewards) may go negative and
-- their balance is the sum of their entries. Transactions and entries are immutable.

CREATE TABLE accounts (
    id          uuid PRIMARY KEY,
    owner_id    uuid,                         -- user id for user accounts, NULL for system ones
    kind        text NOT NULL,                -- 'user' or 'system:<name>'
    currency    text NOT NULL,
    balance     bigint NOT NULL DEFAULT 0,    -- maintained for user accounts only
    created_at  timestamptz NOT NULL DEFAULT now(),
    CHECK ((kind = 'user') = (owner_id IS NOT NULL)),
    CHECK (kind <> 'user' OR balance >= 0)
);
CREATE UNIQUE INDEX accounts_user ON accounts (owner_id, currency) WHERE kind = 'user';
CREATE UNIQUE INDEX accounts_system ON accounts (kind, currency) WHERE kind <> 'user';

CREATE TABLE transactions (
    id              uuid PRIMARY KEY,
    kind            text NOT NULL,            -- invoice_payment, refund, topup, adjustment, referral_reward...
    subject_kind    text NOT NULL,
    subject_id      uuid NOT NULL,
    actor           uuid,                     -- staff user for manual movements
    reason          text,
    idempotency_key text NOT NULL UNIQUE,
    created_at      timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX transactions_subject ON transactions (subject_kind, subject_id);

CREATE TABLE entries (
    id              uuid PRIMARY KEY,
    transaction_id  uuid NOT NULL REFERENCES transactions (id),
    account_id      uuid NOT NULL REFERENCES accounts (id),
    amount          bigint NOT NULL CHECK (amount <> 0),   -- + into the account, - out of it
    currency        text NOT NULL,
    balance_after   bigint,                                 -- user accounts only
    created_at      timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX entries_account ON entries (account_id, created_at DESC, id DESC);
CREATE INDEX entries_transaction ON entries (transaction_id);

CREATE FUNCTION forbid_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'wallet ledger rows are immutable (%)', TG_TABLE_NAME;
END $$;
CREATE TRIGGER transactions_immutable BEFORE UPDATE OR DELETE ON transactions
    FOR EACH ROW EXECUTE FUNCTION forbid_change();
CREATE TRIGGER entries_immutable BEFORE UPDATE OR DELETE ON entries
    FOR EACH ROW EXECUTE FUNCTION forbid_change();

-- Each transaction must balance to zero per currency, checked at commit.
CREATE FUNCTION check_balanced() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM wallet.entries WHERE transaction_id = NEW.transaction_id
        GROUP BY currency HAVING sum(amount) <> 0
    ) THEN
        RAISE EXCEPTION 'wallet transaction % does not balance', NEW.transaction_id;
    END IF;
    RETURN NULL;
END $$;
CREATE CONSTRAINT TRIGGER entries_balanced AFTER INSERT ON entries
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_balanced();
