import { strict as assert } from "node:assert"
import { test } from "node:test"
import { ApiError, isOrder, type Fetch } from "../generated/client/index.ts"
import { page, reorder, summary } from "./app.ts"

const stored = { id: 7, sku: "tea", quantity: 2 }

function server(calls: string[]): Fetch {
  return async (url, init) => {
    calls.push(`${init.method} ${url}`)
    if (init.method === "GET") return { status: 200, json: async () => stored }
    const body = JSON.parse(init.body ?? "{}")
    return { status: 201, json: async () => ({ id: 8, ...body }) }
  }
}

test("the generated client round-trips an order", async () => {
  const calls: string[] = []
  const created = await reorder(server(calls), 7)
  assert.deepEqual(created, { id: 8, sku: "tea", quantity: 2 })
  assert.deepEqual(calls, [
    "GET https://orders.invalid/orders/7",
    "POST https://orders.invalid/orders",
  ])
})

test("the generated validators reject drifted responses", async () => {
  assert.equal(isOrder(stored), true)
  assert.equal(isOrder({ ...stored, quantity: "2" }), false)
  assert.equal(isOrder({ ...stored, extra: true }), false)
  const drifted: Fetch = async () => ({ status: 200, json: async () => ({ id: "7" }) })
  await assert.rejects(reorder(drifted, 7), ApiError)
})

test("the page renders from generated types", () => {
  assert.equal(summary([stored, { ...stored, id: 8 }]), "2 order(s), 4 unit(s)")
  assert.match(page([stored]), /Orders API v1\.0\.0/)
})
