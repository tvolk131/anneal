//! Shared Rust mobile wallet core exported to Swift and Kotlin via UniFFI.

use std::fmt;

uniffi::setup_scaffolding!();

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum TransferStatus {
    Pending,
    Settled,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TransferQuote {
    pub amount_cents: u64,
    pub fee_cents: u64,
    pub total_cents: u64,
    pub currency: String,
    pub status: TransferStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ReceiptSummary {
    pub reference: String,
    pub display_total: String,
    pub settled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Error)]
pub enum WalletError {
    InvalidAmount,
    UnsupportedCurrency {
        code: String,
    },
    InsufficientBalance {
        required_cents: u64,
        available_cents: u64,
    },
}

impl fmt::Display for WalletError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAmount => write!(f, "amount must be greater than zero"),
            Self::UnsupportedCurrency { code } => write!(f, "unsupported currency: {code}"),
            Self::InsufficientBalance {
                required_cents,
                available_cents,
            } => write!(
                f,
                "insufficient balance: need {required_cents} cents, have {available_cents} cents"
            ),
        }
    }
}

impl std::error::Error for WalletError {}

fn fee_bps_for_currency(currency: &str) -> Result<u32, WalletError> {
    match currency {
        "USD" => Ok(150),
        "EUR" => Ok(175),
        "GBP" => Ok(200),
        other => Err(WalletError::UnsupportedCurrency {
            code: other.to_string(),
        }),
    }
}

fn quote_transfer_impl(
    amount_cents: u64,
    available_cents: u64,
    currency: String,
    urgent: bool,
) -> Result<TransferQuote, WalletError> {
    if amount_cents == 0 {
        return Err(WalletError::InvalidAmount);
    }
    let normalized = currency.to_ascii_uppercase();
    let base_bps = fee_bps_for_currency(&normalized)? as u64;
    let effective_bps = if urgent { base_bps + 50 } else { base_bps };
    let fee_cents = (amount_cents.saturating_mul(effective_bps)).div_ceil(10_000);
    let total_cents = amount_cents.saturating_add(fee_cents);
    if total_cents > available_cents {
        return Err(WalletError::InsufficientBalance {
            required_cents: total_cents,
            available_cents,
        });
    }
    let status = if total_cents <= 50_000 {
        TransferStatus::Settled
    } else {
        TransferStatus::Pending
    };
    Ok(TransferQuote {
        amount_cents,
        fee_cents,
        total_cents,
        currency: normalized,
        status,
    })
}

#[uniffi::export]
pub fn core_api_version() -> u32 {
    1
}

#[uniffi::export]
pub fn quote_transfer(
    amount_cents: u64,
    available_cents: u64,
    currency: String,
) -> Result<TransferQuote, WalletError> {
    quote_transfer_impl(amount_cents, available_cents, currency, false)
}

#[uniffi::export]
pub fn format_receipt(quote: TransferQuote, reference: String) -> ReceiptSummary {
    let whole = quote.total_cents / 100;
    let frac = quote.total_cents % 100;
    ReceiptSummary {
        reference,
        display_total: format!("{} {}.{:02}", quote.currency, whole, frac),
        settled: quote.status == TransferStatus::Settled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_version_is_stable() {
        assert_eq!(core_api_version(), 1);
    }

    #[test]
    fn quotes_usd_transfer_and_formats_receipt() {
        let quote = quote_transfer_impl(10_000, 20_000, "usd".into(), false).unwrap();
        assert_eq!(quote.fee_cents, 150);
        assert_eq!(quote.total_cents, 10_150);
        assert_eq!(quote.currency, "USD");
        assert_eq!(quote.status, TransferStatus::Settled);

        let receipt = format_receipt(quote, "TX-1001".into());
        assert_eq!(receipt.display_total, "USD 101.50");
        assert!(receipt.settled);
    }

    #[test]
    fn rejects_invalid_amount_and_currency() {
        assert_eq!(
            quote_transfer_impl(0, 10_000, "USD".into(), false),
            Err(WalletError::InvalidAmount)
        );
        assert_eq!(
            quote_transfer_impl(1_000, 10_000, "JPY".into(), false),
            Err(WalletError::UnsupportedCurrency {
                code: "JPY".into()
            })
        );
    }

    #[test]
    fn rejects_insufficient_balance() {
        assert_eq!(
            quote_transfer_impl(10_000, 10_000, "USD".into(), false),
            Err(WalletError::InsufficientBalance {
                required_cents: 10_150,
                available_cents: 10_000,
            })
        );
    }
}
