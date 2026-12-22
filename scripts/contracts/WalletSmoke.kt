import com.example.wallet.WalletClient
import uniffi.wallet_core.WalletException

// Exercise the Android library's actual call sites against the host cdylib.
fun main() {
    val wallet = WalletClient()
    check(wallet.apiVersion() == 1u)
    val receipt = wallet.buildSettledReceipt(10000uL, 20000uL, "usd", "host-π")
    check(receipt.reference == "host-π")
    check(receipt.displayTotal == "USD 101.50")
    check(receipt.settled)
    try {
        wallet.buildSettledReceipt(10000uL, 9000uL, "usd", "insufficient")
        error("Rust accepted an unaffordable transfer")
    } catch (err: WalletException) {
        check(wallet.describeError(err) == "insufficient:10150/9000")
    }
    println("wallet-jvm-ok")
}
