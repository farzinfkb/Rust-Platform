-- Default staff roles the owner can assign right away (and edit or delete later). A role the
-- owner already created with the same name is left as it is.
INSERT INTO roles (id, name, staff, perms) VALUES
    ('01938000-0000-7000-8000-000000000003', 'support', true,
     '{admin.access,tickets.view,tickets.reply,orders.view,catalog.view,training.view}'),
    ('01938000-0000-7000-8000-000000000004', 'hr_manager', true,
     '{admin.access,hr.manage,hr.reports,training.view}')
ON CONFLICT DO NOTHING;
