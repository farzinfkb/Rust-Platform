-- What a person was shown before they confirm a deletion; one each, for ten minutes.
CREATE TABLE delete_previews (
    person     uuid PRIMARY KEY,
    token      uuid NOT NULL,
    media_ids  uuid[] NOT NULL,
    expires_at timestamptz NOT NULL
);
CREATE INDEX delete_previews_expiry_idx ON delete_previews (expires_at);
