-- Per-staff saved list filters (decisions §95). `query` is the panel's query params as a flat
-- {key: string | [string]} object (validated by the application: key pattern, 4 KB, flat values).
-- A shared filter is visible to every staff member holding the list's view permission; only its
-- owner edits or deletes it. Not a secret store: a filter is a search, never a credential.

CREATE TABLE saved_filters (
    id         uuid PRIMARY KEY,
    owner_id   uuid NOT NULL,
    list       text NOT NULL CHECK (list IN ('tickets', 'customers', 'products', 'orders', 'invoices')),
    name       text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 60),
    query      jsonb NOT NULL CHECK (jsonb_typeof(query) = 'object'),
    shared     boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
-- One name per person per list, ignoring case.
CREATE UNIQUE INDEX saved_filters_owner_name_idx ON saved_filters (owner_id, list, lower(name));
CREATE INDEX saved_filters_shared_idx ON saved_filters (list) WHERE shared;
