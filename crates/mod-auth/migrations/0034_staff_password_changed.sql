-- The last new password of a staff account; NULL when it had none. `recovered_at` stays what it is: a new password does not
-- make a link of the host too old.
ALTER TABLE staff_credentials ADD COLUMN password_changed_at timestamptz;
-- New passwords from before this column are in the audit log.
UPDATE staff_credentials c SET password_changed_at = a.at
  FROM (SELECT target_id, max(created_at) AS at FROM admin_audit
         WHERE action IN ('staff.password_reset', 'staff.password_set') GROUP BY target_id) a
 WHERE a.target_id = c.user_id;
