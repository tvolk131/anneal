package com.example.wallet

import uniffi.wallet_core.ReceiptSummary
import uniffi.wallet_core.TransferQuote
import uniffi.wallet_core.TransferStatus
import uniffi.wallet_core.WalletException
import uniffi.wallet_core.coreApiVersion
import uniffi.wallet_core.formatReceipt
import uniffi.wallet_core.quoteTransfer

class WalletClient {
    fun apiVersion(): UInt = coreApiVersion()

    fun buildSettledReceipt(
        amountCents: ULong,
        availableCents: ULong,
        currency: String,
        reference: String,
    ): ReceiptSummary {
        val quote: TransferQuote = quoteTransfer(
            amountCents = amountCents,
            availableCents = availableCents,
            currency = currency,
        )
        check(quote.amountCents == amountCents)
        check(quote.feeCents >= 0UL)
        check(quote.totalCents == quote.amountCents + quote.feeCents)
        check(quote.currency.isNotEmpty())
        check(quote.status == TransferStatus.SETTLED || quote.status == TransferStatus.PENDING)
        return formatReceipt(quote = quote, reference = reference)
    }

    fun describeError(err: WalletException): String = when (err) {
        is WalletException.InvalidAmount -> "invalid-amount"
        is WalletException.UnsupportedCurrency -> "unsupported:${err.code}"
        is WalletException.InsufficientBalance ->
            "insufficient:${err.requiredCents}/${err.availableCents}"
    }
}
