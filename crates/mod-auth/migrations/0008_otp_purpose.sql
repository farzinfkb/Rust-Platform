-- A one-time code is bound to what it was asked for (decisions §44.1): a sign-in code can never
-- complete a contact change and the other way round. Existing rows are sign-in codes.
ALTER TABLE otp_challenges
    ADD COLUMN purpose text NOT NULL DEFAULT 'login'
    CHECK (purpose IN ('login', 'contact_change'));
