import init, {
  initSync,
  contract_version,
  quote_line_total_cents,
  calculate_tax_cents,
  compute_invoice_quote,
  format_receipt_line,
  type InvoiceQuote,
} from "./generated/invoice_wasm.js";

export interface OrderInput {
  sku: string;
  unitCents: number;
  quantity: number;
  discountBps: number;
  taxBps: number;
}

export interface PricedInvoice {
  contractVersion: number;
  subtotalCents: bigint;
  taxCents: bigint;
  totalCents: bigint;
  receiptLine: string;
}

export async function initWeb(): Promise<void> {
  await init();
}

export function initFromWasmBytes(bytes: BufferSource): void {
  initSync({ module: bytes });
}

export function getContractVersion(): number {
  return contract_version();
}

export function quoteLineTotal(
  unitCents: number,
  quantity: number,
  discountBps: number,
): bigint {
  return quote_line_total_cents(unitCents, quantity, discountBps);
}

export function calculateTax(subtotalCents: bigint, taxBps: number): bigint {
  return calculate_tax_cents(subtotalCents, taxBps);
}

export function priceInvoice(input: OrderInput): PricedInvoice {
  const quote: InvoiceQuote = compute_invoice_quote(
    input.unitCents,
    input.quantity,
    input.discountBps,
    input.taxBps,
  );
  try {
    return {
      contractVersion: contract_version(),
      subtotalCents: quote.subtotal_cents,
      taxCents: quote.tax_cents,
      totalCents: quote.total_cents,
      receiptLine: format_receipt_line(
        input.sku,
        input.unitCents,
        input.quantity,
        input.discountBps,
        input.taxBps,
      ),
    };
  } finally {
    quote.free();
  }
}

export function renderReceipt(input: OrderInput): string {
  return priceInvoice(input).receiptLine;
}
