import type { CustomerBalanceResult, InvoiceStatus, Queries } from "./db";

export function badge(status: InvoiceStatus): string {
  switch (status) {
    case "draft":
      return "grey";
    case "issued":
      return "amber";
    case "paid":
      return "green";
    case "void":
      return "red";
  }
}

export function outstanding(rows: CustomerBalanceResult[]): string[] {
  return rows.map((row) => `${row.display_name ?? "?"}: ${row.outstanding_cents ?? "0"}¢`);
}

export type OpenInvoiceRow = Queries["open_invoices"]["row"];

export function overdue(rows: OpenInvoiceRow[], today: Date): OpenInvoiceRow[] {
  return rows.filter((row) => row.issued_on !== null && row.issued_on < today);
}
