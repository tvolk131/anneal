-- FIXTURE: rows a ledger 1.0 database holds before the upgrade.
INSERT INTO account (email, display_name, created_at) VALUES
  ('ops@example.com', 'Ops', '2025-01-01 00:00:00+00'),
  ('Billing@Example.com', NULL, '2025-01-02 00:00:00+00');
INSERT INTO invoice (account_id, total_cents, status, issued_on) VALUES
  (1, 12000, 'paid', '2025-02-01'),
  (1, 4500, 'open', '2025-02-15'),
  (2, 99, 'void', '2025-03-01');
