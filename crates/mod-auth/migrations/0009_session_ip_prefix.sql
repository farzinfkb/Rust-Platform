-- AUTH-29: the coarse network of a session, shown masked in the session lists.
-- Only the masked prefix is stored ("203.0.113.0/24", "2001:db8:1::/48"), never the full
-- address; it is refreshed with the throttled last_seen_at write, not on every request.
ALTER TABLE sessions ADD COLUMN ip_prefix text;
