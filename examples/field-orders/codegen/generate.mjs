// Emit one decoder per message. Decoders reject unknown, missing and mistyped fields.
import { mkdirSync, readFileSync, writeFileSync } from "node:fs"

const { enums, messages } = JSON.parse(readFileSync("orders.json", "utf8"))
const lines = [
  "// Generated from orders.json. Do not edit.",
  `export const ENUMS = ${JSON.stringify(enums)}`,
  `export const MESSAGES = ${JSON.stringify(messages)}`,
  "",
  "function check(kind, value, path) {",
  "  const [base, arg] = kind.split(':')",
  "  if (base === 'list') {",
  "    if (!Array.isArray(value)) throw new TypeError(`${path}: expected list`)",
  "    return value.map((v, i) => decodeMessage(arg, v, `${path}[${i}]`))",
  "  }",
  "  if (base === 'enum') {",
  "    if (!ENUMS[arg].includes(value)) throw new TypeError(`${path}: not a ${arg}`)",
  "    return value",
  "  }",
  "  const ok = base === 'integer' ? Number.isInteger(value) : typeof value === base",
  "  if (!ok) throw new TypeError(`${path}: expected ${base}`)",
  "  return value",
  "}",
  "",
  "export function decodeMessage(name, value, path = name) {",
  "  const spec = MESSAGES[name]",
  "  for (const key of Object.keys(value)) {",
  "    if (!(key in spec)) throw new TypeError(`${path}.${key}: unknown field`)",
  "  }",
  "  const out = {}",
  "  for (const [field, { type, required }] of Object.entries(spec)) {",
  "    if (value[field] === undefined) {",
  "      if (required) throw new TypeError(`${path}.${field}: missing`)",
  "      continue",
  "    }",
  "    out[field] = check(type, value[field], `${path}.${field}`)",
  "  }",
  "  return out",
  "}",
  "",
]
for (const name of Object.keys(messages).sort()) {
  lines.push(`export const decode${name} = (value) => decodeMessage(${JSON.stringify(name)}, value)`)
}
mkdirSync("client", { recursive: true })
writeFileSync("client/orders.mjs", lines.join("\n") + "\n")
