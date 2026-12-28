-- A code is bound to what it was asked for (migration 8): add the first step of a staff sign-in.
ALTER TABLE otp_challenges DROP CONSTRAINT otp_challenges_purpose_check;
ALTER TABLE otp_challenges ADD CONSTRAINT otp_challenges_purpose_check
    CHECK (purpose IN ('login', 'contact_change', 'account_deletion', 'staff_login'));
