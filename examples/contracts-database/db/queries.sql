-- Named queries consumed by the application. Each one is PREPAREd against a
-- database built from every migration; parameter and result types become the
-- generated bindings. A query that no longer matches the schema fails generation.

-- name: account_by_email
SELECT id, email, name FROM accounts WHERE email = $1;

-- name: open_invoices
SELECT i.id, i.account_id, i.total_cents, i.status::text AS status, i.issued_on
FROM invoices i
WHERE i.account_id = $1 AND i.status = 'open'
ORDER BY i.id;

-- name: outstanding_cents
SELECT a.id AS account_id, COALESCE(sum(i.total_cents), 0)::bigint AS outstanding_cents
FROM accounts a
LEFT JOIN invoices i ON i.account_id = a.id AND i.status = 'open'
GROUP BY a.id
ORDER BY a.id;
