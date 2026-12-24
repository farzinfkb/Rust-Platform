-- Button labels staff have replaced. A keyboard already sent still sends its old label as text.
CREATE TABLE old_labels (
    label       text PRIMARY KEY,
    key         text NOT NULL CHECK (key <> ''),
    replaced_at timestamptz NOT NULL DEFAULT now()
);
