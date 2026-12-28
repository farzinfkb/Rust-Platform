-- How long the prompt and the answer were, as the provider says. NULL where it says neither, and for the calls before this.
-- `NOT VALID` leaves the rows that are there unread, so the lock on the ledger is short.
ALTER TABLE ledger
    ADD COLUMN input_tokens  bigint,
    ADD COLUMN output_tokens bigint,
    ADD CONSTRAINT ledger_input_tokens_check CHECK (input_tokens >= 0) NOT VALID,
    ADD CONSTRAINT ledger_output_tokens_check CHECK (output_tokens >= 0) NOT VALID;
