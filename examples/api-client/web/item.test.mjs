import { strict as assert } from "node:assert"
import { test } from "node:test"
import { decode } from "./client/item.mjs"

test("the client decodes a public item and rejects a numeric title", () => {
  const item = { title: "Example", has_description: false }
  assert.deepEqual(decode(item), item)
  assert.throws(() => decode({ ...item, title: 1 }), /Invalid title/)
})
