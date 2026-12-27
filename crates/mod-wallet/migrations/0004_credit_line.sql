-- Reseller credit line (decisions §65). A user wallet may go below zero only down to
-- -credit_limit, and only through an order payment (`debit_on_credit`); every other movement
-- still needs a covered balance. The balance stays the sum of the entries: nothing is stored
-- apart from the ledger. Limits are set by the reseller module and recorded below.

-- The old floor (balance >= 0) is replaced by balance >= -credit_limit.
DO $$
DECLARE c text;
BEGIN
    SELECT conname INTO c FROM pg_constraint
     WHERE conrelid = 'wallet.accounts'::regclass AND contype = 'c'
       AND pg_get_constraintdef(oid) LIKE '%balance >= 0%';
    IF c IS NOT NULL THEN
        EXECUTE format('ALTER TABLE wallet.accounts DROP CONSTRAINT %I', c);
    END IF;
END $$;

ALTER TABLE accounts
    ADD COLUMN credit_limit  bigint  NOT NULL DEFAULT 0,
    ADD COLUMN credit_frozen boolean NOT NULL DEFAULT false,
    -- Only IRR user wallets can carry a limit.
    ADD CONSTRAINT accounts_credit_limit_ck
        CHECK (credit_limit >= 0 AND (credit_limit = 0 OR (kind = 'user' AND currency = 'IRR'))),
    ADD CONSTRAINT accounts_balance_floor_ck
        CHECK (kind <> 'user' OR balance >= -credit_limit);

-- Every limit change: who, why, before and after. Immutable like the ledger.
CREATE TABLE credit_changes (
    id         uuid PRIMARY KEY,
    account_id uuid   NOT NULL REFERENCES accounts (id),
    old_limit  bigint NOT NULL CHECK (old_limit >= 0),
    new_limit  bigint NOT NULL CHECK (new_limit >= 0),
    actor      uuid   NOT NULL,
    reason     text   NOT NULL CHECK (char_length(btrim(reason)) BETWEEN 3 AND 500),
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK (old_limit <> new_limit)
);
CREATE INDEX credit_changes_account ON credit_changes (account_id, created_at DESC, id DESC);
CREATE TRIGGER credit_changes_immutable BEFORE UPDATE OR DELETE ON credit_changes
    FOR EACH ROW EXECUTE FUNCTION forbid_change();
