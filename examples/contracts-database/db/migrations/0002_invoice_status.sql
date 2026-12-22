-- 0002: replace the boolean `paid` flag with an explicit status and record
-- when each invoice was issued. Existing rows are backfilled in place.
CREATE TYPE invoice_status AS ENUM ('open', 'paid', 'void');

ALTER TABLE invoices ADD COLUMN status invoice_status;
UPDATE invoices SET status = CASE WHEN paid THEN 'paid' ELSE 'open' END::invoice_status;
ALTER TABLE invoices ALTER COLUMN status SET NOT NULL;
ALTER TABLE invoices ALTER COLUMN status SET DEFAULT 'open';
ALTER TABLE invoices DROP COLUMN paid;

ALTER TABLE invoices ADD COLUMN issued_on date NOT NULL DEFAULT DATE '2026-01-01';
CREATE INDEX invoices_account_status ON invoices (account_id, status);
