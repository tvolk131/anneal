-- Production-shaped rows written by the 0001 schema, before invoice_status existed.
INSERT INTO customers (email, display_name) VALUES
    ('ada@example.com', 'Ada'),
    ('grace@example.com', 'Grace');
INSERT INTO invoices (customer_id, amount_cents, issued_on, memo) VALUES
    (1, 1200, '2026-01-05', 'January'),
    (1, 800, '2026-02-05', NULL),
    (2, 4500, '2026-02-10', 'Annual');
