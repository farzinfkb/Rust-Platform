-- The library's default list: everything not deleted, newest first.
CREATE INDEX media_live_idx ON media (created_at DESC, id DESC) WHERE status <> 'deleted';

ALTER TABLE media
    -- When the clean-up job may remove the files of a deleted row itself. NULL: at deleted_at.
    ADD COLUMN purge_due_at        timestamptz,
    -- Rendition files written, or about to be, that `variants` does not list (yet).
    ADD COLUMN rendition_keys      text[],
    -- Runs of the variants job since the last final state, and the last look at the row.
    ADD COLUMN variants_tries      integer NOT NULL DEFAULT 0 CHECK (variants_tries >= 0),
    ADD COLUMN variants_checked_at timestamptz;

-- Deleted rows whose files are still in storage, or may be again: an upload that began before its URL
-- expired can write the object once more, up to an hour after the expiry.
CREATE INDEX media_purge_idx ON media ((COALESCE(purge_due_at, deleted_at, created_at)))
    WHERE status = 'deleted' AND (purged_at IS NULL OR purged_at - upload_expires_at < interval '1 hour');

-- The job of a waiting image may be dead and hold the usual dedupe key for good; one counted try
-- makes the sweep use a fresh key.
UPDATE media SET variants_tries = 1
 WHERE status = 'ready' AND visibility = 'public' AND variants_state IS NULL;

DROP INDEX media_variants_todo_idx;
CREATE INDEX media_variants_todo_idx ON media ((COALESCE(variants_checked_at, ready_at)))
    WHERE status = 'ready' AND visibility = 'public' AND variants_state IS NULL;
