-- Current release: multi-currency invoices. Additive: existing rows get EUR.
ALTER TABLE invoice ADD COLUMN currency char(3) NOT NULL DEFAULT 'EUR';
CREATE INDEX invoice_account_idx ON invoice (account_id);
