-- name: open_invoices
SELECT i.id, c.email, i.amount_cents, i.status, i.issued_on
FROM invoices i JOIN customers c ON c.id = i.customer_id
WHERE i.status IN ('draft', 'issued') AND i.customer_id = $1
ORDER BY i.issued_on, i.id;

-- name: create_invoice
INSERT INTO invoices (customer_id, amount_cents, issued_on, memo)
VALUES ($1, $2, $3, $4)
RETURNING id, status;

-- name: mark_paid
UPDATE invoices SET status = 'paid', paid_at = now() WHERE id = $1;

-- name: customer_balance
SELECT c.id, c.display_name, coalesce(sum(i.amount_cents), 0)::bigint AS outstanding_cents
FROM customers c LEFT JOIN invoices i ON i.customer_id = c.id AND i.status = 'issued'
GROUP BY c.id, c.display_name
ORDER BY c.id;
