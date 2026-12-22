-- The account of the owner was erased while others still used the file: its name goes with the file.
ALTER TABLE media ADD COLUMN owner_erased boolean NOT NULL DEFAULT false;
