import { strict as assert } from "node:assert"
import { test } from "node:test"
import { canShip, totalCents } from "./checkout.mjs"

const order = {
  id: "o-1",
  status: "paid",
  items: [
    { sku: "pen", quantity: 3, unit_cents: 150 },
    { sku: "pad", quantity: 1, unit_cents: 499 },
  ],
}

test("totals a decoded order", () => {
  assert.equal(totalCents(order), 949)
  assert.equal(canShip(order), true)
})

test("rejects an unknown status", () => {
  assert.throws(() => totalCents({ ...order, status: "lost" }), /not a Status/)
})

test("rejects a fractional quantity in a nested item", () => {
  const items = [{ sku: "pen", quantity: 1.5, unit_cents: 150 }]
  assert.throws(() => totalCents({ ...order, items }), /items\[0\]\.quantity: expected integer/)
})

test("rejects fields the contract does not declare", () => {
  assert.throws(() => totalCents({ ...order, coupon: "X" }), /coupon: unknown field/)
})
