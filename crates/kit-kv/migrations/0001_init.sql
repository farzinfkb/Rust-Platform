-- Disposable data: an UNLOGGED table is emptied after a crash and is not replicated.
CREATE UNLOGGED TABLE entries (
    key        text COLLATE "C" PRIMARY KEY CHECK (octet_length(key) BETWEEN 1 AND 512),
    value      bytea NOT NULL CHECK (octet_length(value) <= 1048576),
    expires_at timestamptz NOT NULL
);

-- Lets `sweep` find expired rows without scanning the table.
CREATE INDEX entries_expires_at_idx ON entries (expires_at);
