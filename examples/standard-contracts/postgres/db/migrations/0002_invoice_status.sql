-- Invoices gain an explicit lifecycle. Existing rows were all issued.
CREATE TYPE invoice_status AS ENUM ('draft', 'issued', 'paid', 'void');

ALTER TABLE invoices ADD COLUMN status invoice_status NOT NULL DEFAULT 'issued';
ALTER TABLE invoices ADD COLUMN paid_at timestamptz;
