import { mkdirSync, writeFileSync } from "node:fs"
import { page } from "./app.ts"

mkdirSync("dist", { recursive: true })
writeFileSync("dist/index.html", page([{ id: 1, sku: "tea", quantity: 2 }]))
