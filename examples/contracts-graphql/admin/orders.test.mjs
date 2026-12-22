import assert from "node:assert/strict"
import test from "node:test"
import { decode, request } from "./client/index.mjs"

test("orders request carries the validated query and fragment", () => {
  const body = request("RecentOrders", { first: 2 })
  assert.match(body.query, /orders\(first: \$first\)/)
  assert.match(body.query, /fragment OrderRow on Order/)
})

test("orders decoder accepts known statuses", () => {
  const data = decode("RecentOrders", { orders: [{ id: "o1", total: 1250, status: "PAID" }] })
  assert.equal(data.orders[0].total, 1250)
})

test("orders decoder requires a status for every order", () => {
  assert.throws(() => decode("RecentOrders", { orders: [{ id: "o1", total: 1250, status: null }] }),
    /status is required/)
  assert.throws(() => decode("RecentOrders", { orders: [{ id: "o1", total: 1250, status: "LOST" }] }),
    /must be one of/)
})
