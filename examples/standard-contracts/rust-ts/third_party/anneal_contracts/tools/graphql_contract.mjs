// GraphQL contract helper (graphql-js from the routed node_modules).
//   node graphql_contract.mjs schema OUT.graphql SRC.graphql...
//       Build one schema from the sources and print it sorted, so reordering,
//       comments and formatting produce identical bytes.
//   node graphql_contract.mjs validate SCHEMA.graphql DOC.graphql...
//       Validate every operation document against the schema; exit 1 on errors.
import { readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";

const require = createRequire(join(process.cwd(), "noop.js"));
const graphql = require("graphql");
const [mode, first, ...rest] = process.argv.slice(2);

if (mode === "schema") {
  const sdl = rest.map((f) => readFileSync(f, "utf8")).join("\n");
  const schema = graphql.buildSchema(sdl);
  writeFileSync(first, graphql.printSchema(graphql.lexicographicSortSchema(schema)) + "\n");
} else if (mode === "validate") {
  const schema = graphql.buildSchema(readFileSync(first, "utf8"));
  let failures = 0;
  for (const file of rest) {
    const errors = graphql.validate(schema, graphql.parse(readFileSync(file, "utf8")));
    for (const e of errors) {
      failures += 1;
      console.log(`not ok ${file}: ${e.message}`);
    }
    if (errors.length === 0) console.log(`ok ${file}`);
  }
  process.exit(failures ? 1 : 0);
} else {
  console.error("usage: graphql_contract.mjs schema|validate ...");
  process.exit(2);
}
