-- HTTP-level log of authenticated mutating calls (decisions §102, CRM-05).
-- One row per POST / PUT / PATCH / DELETE made by a signed-in caller. It stores who (id and kind),
-- what (method and the matched route TEMPLATE, never the raw path), the outcome (status), cost
-- (duration), a request id for correlation and the caller's network (IPv4 /24, IPv6 /48).
-- No body, no query string, no header is ever stored. Append-only; kept forever (decisions §7).
CREATE TABLE http_log (
    id             uuid PRIMARY KEY,
    at             timestamptz NOT NULL,
    principal_id   uuid NOT NULL,
    principal_kind text NOT NULL CHECK (principal_kind IN ('staff', 'customer', 'token')),
    method         text NOT NULL CHECK (method IN ('POST', 'PUT', 'PATCH', 'DELETE')),
    route          text NOT NULL CHECK (char_length(route) <= 200),
    status         smallint NOT NULL CHECK (status BETWEEN 100 AND 599),
    duration_ms    integer NOT NULL CHECK (duration_ms >= 0),
    request_id     text NOT NULL CHECK (char_length(request_id) <= 64),
    ip_prefix      text CHECK (char_length(ip_prefix) <= 45)
);
CREATE INDEX http_log_at_idx ON http_log (at DESC, id DESC);
CREATE INDEX http_log_principal_idx ON http_log (principal_id, at DESC, id DESC);
CREATE INDEX http_log_route_idx ON http_log (route text_pattern_ops, at DESC, id DESC);

CREATE FUNCTION http_log_append_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'audit.http_log is append-only';
END $$;
CREATE TRIGGER http_log_append_only BEFORE UPDATE OR DELETE ON http_log
    FOR EACH ROW EXECUTE FUNCTION http_log_append_only();
