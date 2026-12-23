-- Rendition files that no run needs any more and that are being removed from storage, or could not be.
-- `rendition_keys` holds what a run writes; a file on its way out moves here, so a run that still wants it
-- notices, and the next run or the purge finds it when the removal stops half-way.
-- `removing_since` is set while a removal goes on, and stays when a listed file may be gone: the run died,
-- another run listed the file meanwhile, or storage never answered. After an hour the sweep has the renditions
-- made again.
ALTER TABLE media
    ADD COLUMN removing_keys  text[],
    ADD COLUMN removing_since timestamptz;
CREATE INDEX media_removing_idx ON media (removing_since) WHERE removing_since IS NOT NULL;
