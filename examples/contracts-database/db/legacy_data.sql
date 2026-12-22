-- Production-shaped rows written by the 0001 schema, loaded before the
-- remaining migrations run. The upgrade path must preserve and backfill them.
INSERT INTO accounts (email, name) VALUES
    ('ada@example.test', 'Ada'),
    ('grace@example.test', 'Grace');
INSERT INTO invoices (account_id, total_cents, paid) VALUES
    (1, 1200, true),
    (1, 3400, false),
    (2, 560, false);
