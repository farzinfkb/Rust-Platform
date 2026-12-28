-- Reads the ledger once, while calls go on writing to it.
ALTER TABLE ledger
    VALIDATE CONSTRAINT ledger_input_tokens_check,
    VALIDATE CONSTRAINT ledger_output_tokens_check;
