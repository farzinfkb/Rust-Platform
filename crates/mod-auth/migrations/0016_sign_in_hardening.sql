-- Telegram sign-in needs a second step: `/start` only claims the login, a button of the bot's
-- answer completes it. The buttons carry a one-time token; its HMAC waits here.
-- `match_code` is the number the sign-in page shows; the person picks it out of three in the bot.
ALTER TABLE telegram_logins ADD COLUMN confirm_hash bytea, ADD COLUMN match_code smallint;
CREATE UNIQUE INDEX telegram_logins_confirm ON telegram_logins (confirm_hash)
    WHERE confirm_hash IS NOT NULL;
-- Erasure looks the rows of a customer up by their Telegram id.
CREATE INDEX telegram_logins_telegram_id ON telegram_logins (telegram_id)
    WHERE telegram_id IS NOT NULL;

-- Housekeeping deletes dead rows in batches. The indexes of the large tables follow in files of
-- their own, which build them without blocking writes.
CREATE INDEX staff_challenges_expiry ON staff_challenges (expires_at);
CREATE INDEX webauthn_challenges_expiry ON webauthn_challenges (expires_at);
CREATE INDEX contact_notices_open ON contact_notices (created_at) WHERE email IS NOT NULL;

-- Staff search without extensions. A name or an e-mail address is cut into lower-case words; a
-- search word matches the start of any of them. Separators and the two Arabic letters that Persian
-- keyboards write differently are fixed here: a text search parser would cut Persian words
-- differently from one database locale to another.
CREATE FUNCTION search_terms(t text) RETURNS text[]
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN array_remove(string_to_array(translate(lower(left(t, 300)),
        U&'\064A\0643' || U&'\200C\200D\200E\200F\00A0' || E'\t\r\n@._+-/\\|&!:*()<>%"'',;',
        U&'\06CC\06A9' || repeat(' ', 34)), ' '), '');

CREATE FUNCTION search_words(t text) RETURNS tsvector
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN array_to_tsvector(search_terms(t));

-- Every word of the search must match; NULL (which matches nothing) when it has none.
CREATE FUNCTION search_query(t text) RETURNS tsquery
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN (SELECT string_agg('''' || w || ''':*', ' & ')::tsquery FROM unnest(search_terms(t)) w);

-- The audit of the panel is append-only, for the app's own database role too.
CREATE FUNCTION admin_audit_append_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'auth.admin_audit is append-only';
END $$;
CREATE TRIGGER admin_audit_append_only BEFORE UPDATE OR DELETE ON admin_audit
    FOR EACH ROW EXECUTE FUNCTION admin_audit_append_only();
CREATE TRIGGER admin_audit_no_truncate BEFORE TRUNCATE ON admin_audit
    FOR EACH STATEMENT EXECUTE FUNCTION admin_audit_append_only();

-- Linking a Google account sends a notice too.
ALTER TABLE contact_notices DROP CONSTRAINT contact_notices_kind_check,
    ADD CONSTRAINT contact_notices_kind_check CHECK (kind IN ('phone', 'email', 'google'));

-- Who asked for a contact-change or deletion code. The contact it went to may belong to nobody
-- yet, so without this the erasure of the account cannot find it. NULL for sign-in codes.
-- Last in this file: the table is locked from here to the commit, not while indexes are built.
-- `network` is a keyed hash of the network that asked for the code; wrong guesses from any other
-- network count in `other_attempts`, so a stranger cannot use up the owner's tries.
ALTER TABLE otp_challenges ADD COLUMN user_id uuid, ADD COLUMN network text,
    ADD COLUMN other_attempts integer NOT NULL DEFAULT 0;
