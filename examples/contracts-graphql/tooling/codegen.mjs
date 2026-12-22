// GraphQL contract generator built on the pinned graphql-js in tooling/.
//
//   node codegen.mjs normalize <sdl-dir> <out.graphql>
//     Validate every SDL file and print one sorted, comment-free schema.
//   node codegen.mjs client <schema.graphql> <operations-dir> <out-dir>
//     Validate queries and fragments against the schema and write a client
//     that embeds only the selected fields, so unrelated schema edits leave
//     its bytes unchanged.
import { mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs"
import { join } from "node:path"
import {
  Kind, buildSchema, getNamedType, getNullableType, isEnumType, isListType,
  isNonNullType, isObjectType, lexicographicSortSchema, parse, print, printSchema,
  validate, validateSchema,
} from "graphql"

const SCALARS = { ID: "string", String: "string", Int: "number", Float: "number", Boolean: "boolean" }

function readGraphql(dir) {
  return readdirSync(dir).filter((f) => f.endsWith(".graphql")).sort()
    .map((f) => ({ file: f, text: readFileSync(join(dir, f), "utf8") }))
}

function fail(lines) {
  for (const line of lines) console.error(line)
  process.exit(1)
}

function normalize(dir, out) {
  const sdl = readGraphql(dir).map((s) => s.text).join("\n")
  const schema = buildSchema(sdl)
  const errors = validateSchema(schema)
  if (errors.length) fail(errors.map((e) => `schema: ${e.message}`))
  writeFileSync(out, printSchema(lexicographicSortSchema(schema)) + "\n")
}

function shapeOf(schema, parentType, selectionSet, fragments) {
  const fields = {}
  for (const sel of selectionSet.selections) {
    if (sel.kind === Kind.FRAGMENT_SPREAD) {
      Object.assign(fields, shapeOf(schema, parentType, fragments[sel.name.value].selectionSet, fragments))
      continue
    }
    if (sel.kind === Kind.INLINE_FRAGMENT) {
      Object.assign(fields, shapeOf(schema, parentType, sel.selectionSet, fragments))
      continue
    }
    const def = parentType.getFields()[sel.name.value]
    fields[sel.alias?.value ?? sel.name.value] = typeShape(schema, def.type, def.description, sel, fragments)
  }
  return fields
}

function typeShape(schema, type, description, sel, fragments) {
  const shape = { nullable: !isNonNullType(type) }
  if (description) shape.description = description
  const inner = getNullableType(type)
  if (isListType(inner)) {
    shape.list = typeShape(schema, inner.ofType, undefined, sel, fragments)
    return shape
  }
  const named = getNamedType(type)
  if (isObjectType(named)) shape.fields = shapeOf(schema, named, sel.selectionSet, fragments)
  else if (isEnumType(named)) shape.enum = named.getValues().map((v) => v.name)
  else shape.scalar = SCALARS[named.name] ?? "string"
  return shape
}

function client(schemaFile, dir, outDir) {
  const schema = buildSchema(readFileSync(schemaFile, "utf8"))
  const sources = readGraphql(dir)
  const errors = []
  const operations = {}
  const fragments = {}
  const docs = sources.map((s) => ({ ...s, doc: parse(s.text) }))
  for (const { doc } of docs) {
    for (const def of doc.definitions) {
      if (def.kind === Kind.FRAGMENT_DEFINITION) fragments[def.name.value] = def
    }
  }
  const all = { kind: Kind.DOCUMENT, definitions: docs.flatMap((d) => d.doc.definitions) }
  for (const e of validate(schema, all)) {
    const at = e.locations?.[0]
    errors.push(`operations: ${e.message}${at ? ` (line ${at.line})` : ""}`)
  }
  if (errors.length) fail(errors)
  for (const def of all.definitions) {
    if (def.kind !== Kind.OPERATION_DEFINITION) continue
    const used = new Set()
    const collect = (node) => {
      for (const sel of node.selectionSet?.selections ?? []) {
        if (sel.kind === Kind.FRAGMENT_SPREAD && !used.has(sel.name.value)) {
          used.add(sel.name.value)
          collect(fragments[sel.name.value])
        } else collect(sel)
      }
    }
    collect(def)
    const document = [def, ...[...used].sort().map((n) => fragments[n])].map(print).join("\n\n")
    operations[def.name.value] = {
      kind: def.operation,
      document,
      variables: Object.fromEntries((def.variableDefinitions ?? []).map((v) => [v.variable.name.value, print(v.type)])),
      data: shapeOf(schema, schema.getRootType(def.operation), def.selectionSet, fragments),
    }
  }
  mkdirSync(outDir, { recursive: true })
  writeFileSync(join(outDir, "index.mjs"), `// Generated from operations/*.graphql by codegen.mjs. Do not edit.
export const operations = ${JSON.stringify(operations, null, 2)}

function check(shape, value, path) {
  if (value === null || value === undefined) {
    if (!shape.nullable) throw new TypeError(path + " is required")
    return value ?? null
  }
  if (shape.list) {
    if (!Array.isArray(value)) throw new TypeError(path + " must be a list")
    return value.map((v, i) => check(shape.list, v, path + "[" + i + "]"))
  }
  if (shape.fields) {
    const out = {}
    for (const [key, field] of Object.entries(shape.fields)) out[key] = check(field, value[key], path + "." + key)
    return out
  }
  if (shape.enum) {
    if (!shape.enum.includes(value)) throw new TypeError(path + " must be one of " + shape.enum.join(", "))
    return value
  }
  if (typeof value !== shape.scalar) throw new TypeError(path + " must be a " + shape.scalar)
  return value
}

/** Build a request body for a named operation. */
export function request(name, variables) {
  const op = operations[name]
  if (!op) throw new Error("unknown operation " + name)
  return { query: op.document, operationName: name, variables }
}

/** Decode a response \`data\` object against the operation's selected fields. */
export function decode(name, data) {
  const op = operations[name]
  if (!op) throw new Error("unknown operation " + name)
  return check({ nullable: false, fields: op.data }, data, name)
}
`)
}

const [mode, ...args] = process.argv.slice(2)
if (mode === "normalize" && args.length === 2) normalize(...args)
else if (mode === "client" && args.length === 3) client(...args)
else fail(["usage: codegen.mjs normalize <dir> <out> | client <schema> <dir> <out>"])
