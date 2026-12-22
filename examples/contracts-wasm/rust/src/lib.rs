use wasm_bindgen::prelude::*;

const MAX_BPS: u16 = 10_000;

/// Internal basis-point helper (half-up rounding).
fn apply_bps(amount: u64, bps: u16) -> u64 {
    let clamped = bps.min(MAX_BPS) as u64;
    (amount.saturating_mul(clamped) + 5_000) / 10_000
}

#[wasm_bindgen]
pub struct InvoiceQuote {
    subtotal_cents: u64,
    tax_cents: u64,
    total_cents: u64,
}

#[wasm_bindgen]
impl InvoiceQuote {
    #[wasm_bindgen(getter)]
    pub fn subtotal_cents(&self) -> u64 {
        self.subtotal_cents
    }

    #[wasm_bindgen(getter)]
    pub fn tax_cents(&self) -> u64 {
        self.tax_cents
    }

    #[wasm_bindgen(getter)]
    pub fn total_cents(&self) -> u64 {
        self.total_cents
    }
}

#[wasm_bindgen]
pub fn contract_version() -> u32 {
    1
}

/// Computes the discounted line total in cents with half-up basis-point rounding.
///
/// ```
/// assert_eq!(invoice_wasm::quote_line_total_cents(1_999, 3, 1_000), 5_397);
/// ```
#[wasm_bindgen]
pub fn quote_line_total_cents(unit_cents: u32, quantity: u32, discount_bps: u16) -> u64 {
    let gross = (unit_cents as u64).saturating_mul(quantity as u64);
    let discount = apply_bps(gross, discount_bps);
    gross.saturating_sub(discount)
}

#[wasm_bindgen]
pub fn calculate_tax_cents(subtotal_cents: u64, tax_bps: u16) -> u64 {
    apply_bps(subtotal_cents, tax_bps)
}

#[wasm_bindgen]
pub fn compute_invoice_quote(
    unit_cents: u32,
    quantity: u32,
    discount_bps: u16,
    tax_bps: u16,
) -> InvoiceQuote {
    let subtotal_cents = quote_line_total_cents(unit_cents, quantity, discount_bps);
    let tax_cents = calculate_tax_cents(subtotal_cents, tax_bps);
    let total_cents = subtotal_cents.saturating_add(tax_cents);
    InvoiceQuote {
        subtotal_cents,
        tax_cents,
        total_cents,
    }
}

#[wasm_bindgen]
pub fn format_receipt_line(
    sku: &str,
    unit_cents: u32,
    quantity: u32,
    discount_bps: u16,
    tax_bps: u16,
) -> String {
    let quote = compute_invoice_quote(unit_cents, quantity, discount_bps, tax_bps);
    let dollars = quote.total_cents / 100;
    let cents = quote.total_cents % 100;
    format!(
        "{sku} x{quantity}: ${dollars}.{cents:02} (sub={}, tax={})",
        quote.subtotal_cents, quote.tax_cents
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discounts_round_half_up() {
        assert_eq!(quote_line_total_cents(1_999, 3, 1_000), 5_397);
        assert_eq!(quote_line_total_cents(500, 2, 0), 1_000);
    }

    #[test]
    fn tax_calculation_clamps_and_rounds() {
        assert_eq!(calculate_tax_cents(5_397, 825), 445);
        assert_eq!(calculate_tax_cents(100, 25_000), 100);
    }

    #[test]
    fn quote_struct_sums_subtotal_and_tax() {
        let q = compute_invoice_quote(2_500, 4, 500, 800);
        assert_eq!(q.subtotal_cents(), 9_500);
        assert_eq!(q.tax_cents(), 760);
        assert_eq!(q.total_cents(), 10_260);
    }

    #[test]
    fn receipt_line_formats_currency() {
        let line = format_receipt_line("WIDGET-A", 2_500, 4, 500, 800);
        assert_eq!(line, "WIDGET-A x4: $102.60 (sub=9500, tax=760)");
        assert_eq!(contract_version(), 1);
    }
}
