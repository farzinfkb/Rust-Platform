-- The broadcast audiences and the link prefix come from the app's catalog (v0.2.3): the module
-- checks both in Rust on every write path. The length limit stays in the database.
ALTER TABLE broadcasts DROP CONSTRAINT broadcasts_audience_check;
ALTER TABLE broadcasts DROP CONSTRAINT broadcasts_link_check;
ALTER TABLE broadcasts ADD CONSTRAINT broadcasts_link_length
    CHECK (link IS NULL OR char_length(link) <= 500);
