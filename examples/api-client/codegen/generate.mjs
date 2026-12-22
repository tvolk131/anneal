import { mkdirSync, readFileSync, writeFileSync } from "node:fs"

const schema = JSON.parse(readFileSync("item.json", "utf8"))
mkdirSync("client", { recursive: true })
writeFileSync("client/item.mjs", `
const schema = ${JSON.stringify(schema)}

export function decode(item) {
  for (const [field, kind] of Object.entries(schema)) {
    if (typeof item[field] !== kind) throw new TypeError("Invalid " + field)
  }
  return item
}
`)
