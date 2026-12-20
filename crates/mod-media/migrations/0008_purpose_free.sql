-- Purposes belong to the app (v0.2.2): the app's purpose enum decides which values are valid, so
-- the module no longer pins the list in a CHECK constraint.
ALTER TABLE media DROP CONSTRAINT media_purpose_check;
