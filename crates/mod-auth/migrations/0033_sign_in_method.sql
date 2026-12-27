-- How the host checked the first factor of a sign-in, and of the session it became; NULL for this module's own
-- ways to sign in. The host ends what one of its methods opened when the link behind it is gone.
ALTER TABLE staff_challenges ADD COLUMN method text;
ALTER TABLE sessions ADD COLUMN method text;
-- The last recovery of the account (a new authenticator or e-mail): a link of the host from before it opens
-- no session.
ALTER TABLE staff_credentials ADD COLUMN recovered_at timestamptz;
