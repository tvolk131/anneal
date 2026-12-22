import assert from "node:assert/strict"
import test from "node:test"
import { decode, operations, request } from "./client/index.mjs"

test("profile request carries the validated query and fragment", () => {
  const body = request("Profile", { id: "u1" })
  assert.match(body.query, /query Profile\(\$id: ID!\)/)
  assert.match(body.query, /fragment UserCard on User/)
  assert.deepEqual(operations.Profile.variables, { id: "ID!" })
})

test("profile decoder accepts a user card", () => {
  const data = decode("Profile", { user: { id: "u1", name: "Ada", email: "ada@example.invalid" } })
  assert.equal(data.user.email, "ada@example.invalid")
  assert.deepEqual(decode("Profile", { user: null }), { user: null })
})

test("profile decoder rejects a missing email", () => {
  assert.throws(() => decode("Profile", { user: { id: "u1", name: "Ada" } }), /email is required/)
})
