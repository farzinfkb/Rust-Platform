-- A broadcast staff stopped before its last recipient: never sent again, pruned like a done one.
ALTER TABLE broadcasts DROP CONSTRAINT broadcasts_status_check;
ALTER TABLE broadcasts ADD CONSTRAINT broadcasts_status_check
    CHECK (status IN ('queued', 'running', 'done', 'stopped'));
