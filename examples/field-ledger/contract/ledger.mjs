// Ledger contract owned by the Node service. Python clients are generated from ledger.json.
import { writeFileSync } from "node:fs"

const contract = {
  Entry: {
    account: { type: "string", required: true },
    amount_cents: { type: "integer", required: true },
    direction: { type: "enum", values: ["debit", "credit"], required: true },
  },
}

writeFileSync("ledger.json", JSON.stringify(contract, null, 2) + "\n")
