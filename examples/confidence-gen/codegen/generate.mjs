// Generate a dependency-free TypeScript client package from OpenAPI 3.1.
// Output is a pure function of the document: sorted where the document is
// unordered, no timestamps, so identical input gives identical bytes.
import { mkdirSync, readFileSync, writeFileSync } from "node:fs"
import { join } from "node:path"

const [input, out] = process.argv.slice(2)
const doc = JSON.parse(readFileSync(input, "utf8"))
const schemas = doc.components?.schemas ?? {}
const header = "// Generated from OpenAPI by codegen/generate.mjs. Do not edit.\n"

const refName = (schema) => schema.$ref.split("/").pop()

function tsType(schema) {
  if (schema.$ref) return refName(schema)
  if (schema.type === "array") return `${tsType(schema.items)}[]`
  if (schema.type === "integer") return "number"
  return schema.type
}

function check(schema, expr) {
  if (schema.$ref) return `is${refName(schema)}(${expr})`
  if (schema.type === "array") return `Array.isArray(${expr})`
  if (schema.type === "integer") return `Number.isInteger(${expr})`
  return `typeof ${expr} === "${schema.type}"`
}

function model(name, schema) {
  const required = new Set(schema.required ?? [])
  const props = Object.entries(schema.properties ?? {})
  const refs = [...new Set(props.filter(([, s]) => s.$ref).map(([, s]) => refName(s)))].sort()
  const imports = refs.map((r) => `import { is${r}, type ${r} } from "./${r}.ts"\n`).join("")
  const fields = props
    .map(([key, s]) => `  ${key}${required.has(key) ? "" : "?"}: ${tsType(s)}\n`)
    .join("")
  const known = JSON.stringify(props.map(([key]) => key))
  const checks = props
    .map(([key, s]) =>
      required.has(key)
        ? `    ${check(s, `record.${key}`)}`
        : `    (record.${key} === undefined || ${check(s, `record.${key}`)})`,
    )
    .join(" &&\n")
  const strict = schema.additionalProperties === false
    ? `    Object.keys(record).every((key) => KNOWN.includes(key))${checks ? " &&\n" : ""}`
    : ""
  return `${header}${imports}
export interface ${name} {
${fields}}

const KNOWN: readonly string[] = ${known}

export function is${name}(value: unknown): value is ${name} {
  if (typeof value !== "object" || value === null) return false
  const record = value as Record<string, unknown>
  return (
${strict}${checks || "    true"}
  )
}
`
}

function operation(path, method, op) {
  const params = (op.parameters ?? []).filter((p) => p.in === "path").map((p) => p.name)
  const body = op.requestBody?.content?.["application/json"]?.schema
  const [status, response] = Object.entries(op.responses)[0]
  const schema = response.content["application/json"].schema
  const args = [...params.map((p) => `${p}: number`), ...(body ? [`body: ${tsType(body)}`] : [])]
  const url = "`" + path.replace(/\{(\w+)\}/g, "${encodeURIComponent($1)}") + "`"
  const valid = schema.type === "array"
    ? `Array.isArray(data) && data.every(is${refName(schema.items)})`
    : check(schema, "data")
  return `
    async ${op.operationId}(${args.join(", ")}): Promise<${tsType(schema)}> {
      const response = await fetchImpl(baseUrl + ${url}, {
        method: "${method.toUpperCase()}",${body ? `\n        headers: { "content-type": "application/json" },\n        body: JSON.stringify(body),` : ""}
      })
      if (response.status !== ${status}) throw new ApiError("${op.operationId}", response.status)
      const data: unknown = await response.json()
      if (!(${valid})) throw new ApiError("${op.operationId}", response.status, "unexpected response body")
      return data
    },`
}

const names = Object.keys(schemas).sort()
const ops = []
for (const path of Object.keys(doc.paths ?? {}).sort()) {
  for (const method of Object.keys(doc.paths[path]).sort()) {
    ops.push(operation(path, method, doc.paths[path][method]))
  }
}

const index = `${header}${names.map((n) => `import { is${n}, type ${n} } from "./models/${n}.ts"\n`).join("")}
${names.map((n) => `export { is${n}, type ${n} } from "./models/${n}.ts"\n`).join("")}
export const API_TITLE = ${JSON.stringify(doc.info.title)}
export const API_VERSION = ${JSON.stringify(doc.info.version)}

export class ApiError extends Error {
  readonly operation: string
  readonly status: number
  constructor(operation: string, status: number, detail = "unexpected status") {
    super(\`\${operation}: \${detail} \${status}\`)
    this.operation = operation
    this.status = status
  }
}

export type Fetch = (url: string, init: { method: string; headers?: Record<string, string>; body?: string }) => Promise<{ status: number; json(): Promise<unknown> }>

export function createClient(baseUrl: string, fetchImpl: Fetch) {
  return {${ops.join("")}
  }
}
`

const pkg = {
  name: "@orders/api-client",
  version: doc.info.version,
  private: true,
  type: "module",
  exports: { ".": "./index.ts" },
  files: ["index.ts", "models"],
}

mkdirSync(join(out, "models"), { recursive: true })
writeFileSync(join(out, "package.json"), JSON.stringify(pkg, null, 2) + "\n")
writeFileSync(join(out, "index.ts"), index)
for (const name of names) {
  writeFileSync(join(out, "models", `${name}.ts`), model(name, schemas[name]))
}
