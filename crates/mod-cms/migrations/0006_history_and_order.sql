-- The trail also holds authors, and what `revisions` does not show about an entry: its status changes
-- and the address change of an entry that has been public.
ALTER TABLE admin_audit DROP CONSTRAINT admin_audit_object_kind_check;
ALTER TABLE admin_audit ADD CONSTRAINT admin_audit_object_kind_check
    CHECK (object_kind IN ('cms_banner', 'cms_redirect', 'cms_author', 'cms_entry'));

-- true: a text somebody proposed for a live article, kept for staff to restore. It never was the
-- content of the entry.
ALTER TABLE revisions ADD COLUMN proposed boolean NOT NULL DEFAULT false;

-- The public article list, newest first, by the date it shows.
CREATE INDEX entries_public_order_idx ON entries
    (kind, locale, (CASE status WHEN 'scheduled' THEN publish_at ELSE published_at END) DESC, id DESC)
    WHERE status IN ('published', 'scheduled');
CREATE INDEX authors_name_idx ON authors (name, id);
