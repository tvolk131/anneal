// Fail if the installed graphql-js differs from the reviewed lockfile pin.
import { readFileSync } from "node:fs"
import { version } from "graphql"

const lock = JSON.parse(readFileSync("package-lock.json", "utf8"))
const pinned = lock.packages["node_modules/graphql"].version
if (version !== pinned) {
  console.error(`graphql ${version} installed, ${pinned} pinned`)
  process.exit(1)
}
console.log(`graphql ${version} matches the lockfile pin`)
