CREATE TYPE invoice_status AS ENUM ('open', 'paid', 'void');
CREATE TABLE invoice (
    id bigserial PRIMARY KEY,
    account_id bigint NOT NULL REFERENCES account (id),
    total_cents integer NOT NULL,
    status invoice_status NOT NULL DEFAULT 'open',
    issued_on date NOT NULL
);
CREATE VIEW open_invoices AS
    SELECT id, account_id, total_cents FROM invoice WHERE status = 'open';
