-- Who created, changed or deleted a banner or a redirect. Append only; `meta` holds the public
-- fields before and after ({"before": ..., "after": ...}, null when there was no row). Entries keep
-- their own history in `revisions`.
CREATE TABLE admin_audit (
    id          uuid PRIMARY KEY,
    actor_id    uuid        NOT NULL,
    action      text        NOT NULL,
    object_kind text        NOT NULL CHECK (object_kind IN ('cms_banner', 'cms_redirect')),
    object_id   uuid        NOT NULL,
    meta        jsonb       NOT NULL DEFAULT '{}'::jsonb,
    created_at  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX admin_audit_created ON admin_audit (created_at DESC, id DESC);
