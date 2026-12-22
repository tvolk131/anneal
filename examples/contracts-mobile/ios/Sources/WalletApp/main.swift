import Foundation

func expect(_ condition: Bool, _ message: String) {
    if !condition {
        fputs("FAIL: \(message)\n", stderr)
        exit(1)
    }
}

let version = coreApiVersion()
expect(version == 1, "expected coreApiVersion() == 1, got \(version)")

do {
    let quote = try quoteTransfer(
        amountCents: 10_000,
        availableCents: 20_000,
        currency: "usd"
    )
    expect(quote.amountCents == 10_000, "unexpected amountCents \(quote.amountCents)")
    expect(quote.feeCents == 150, "unexpected feeCents \(quote.feeCents)")
    expect(quote.totalCents == 10_150, "unexpected totalCents \(quote.totalCents)")
    expect(quote.currency == "USD", "unexpected currency \(quote.currency)")
    expect(quote.status == .settled, "expected settled status")

    let receipt = formatReceipt(quote: quote, reference: "IOS-1001")
    expect(receipt.reference == "IOS-1001", "unexpected receipt reference")
    expect(receipt.displayTotal == "USD 101.50", "unexpected displayTotal \(receipt.displayTotal)")
    expect(receipt.settled, "expected settled receipt")

    var sawInvalidAmount = false
    do {
        _ = try quoteTransfer(amountCents: 0, availableCents: 20_000, currency: "USD")
    } catch WalletError.InvalidAmount {
        sawInvalidAmount = true
    }
    expect(sawInvalidAmount, "expected WalletError.InvalidAmount")

    var sawUnsupported = false
    do {
        _ = try quoteTransfer(amountCents: 1_000, availableCents: 20_000, currency: "JPY")
    } catch let WalletError.UnsupportedCurrency(code) {
        sawUnsupported = (code == "JPY")
    }
    expect(sawUnsupported, "expected WalletError.UnsupportedCurrency(JPY)")

    var sawInsufficient = false
    do {
        _ = try quoteTransfer(amountCents: 10_000, availableCents: 10_000, currency: "USD")
    } catch let WalletError.InsufficientBalance(requiredCents, availableCents) {
        sawInsufficient = (requiredCents == 10_150 && availableCents == 10_000)
    }
    expect(sawInsufficient, "expected WalletError.InsufficientBalance")

    print(
        "{\"ok\":true,\"runtime\":\"swift-macos-host\",\"api_version\":\(version),"
        + "\"display_total\":\"\(receipt.displayTotal)\",\"settled\":\(receipt.settled),"
        + "\"errors_verified\":3}"
    )
} catch {
    fputs("FAIL: unexpected error: \(error)\n", stderr)
    exit(1)
}
