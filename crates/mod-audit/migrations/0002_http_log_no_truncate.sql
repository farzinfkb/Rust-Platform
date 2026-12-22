-- The append-only trigger is per row and TRUNCATE fires no row triggers: close that gap too.
CREATE TRIGGER http_log_no_truncate BEFORE TRUNCATE ON http_log
    FOR EACH STATEMENT EXECUTE FUNCTION http_log_append_only();
