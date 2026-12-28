-- Files that the server stores itself, and quotas for them.
ALTER TABLE media
    -- 'object': in the object storage, with presigned URLs. 'file': in the server's file store.
    ADD COLUMN backend     text NOT NULL DEFAULT 'object' CHECK (backend IN ('object', 'file')),
    -- Computed while a server file arrived.
    ADD COLUMN sha256      bytea CHECK (octet_length(sha256) = 32),
    -- Whose quota `size` counts against. NULL: nobody's, or given back because the file is gone.
    ADD COLUMN quota_owner uuid;

CREATE TABLE quotas (
    owner       uuid PRIMARY KEY,
    -- Sum of `size` over the media rows with this quota_owner.
    used_bytes  bigint NOT NULL DEFAULT 0 CHECK (used_bytes >= 0),
    -- NULL: no limit.
    quota_bytes bigint CHECK (quota_bytes >= 0)
);
-- To check that sum, and for an owner's files.
CREATE INDEX media_quota_owner_idx ON media (quota_owner) WHERE quota_owner IS NOT NULL;
