// Emit Rust structs with a strict `key=value;...` record parser for each message.
import { mkdirSync, readFileSync, writeFileSync } from "node:fs"

const contract = JSON.parse(readFileSync("readings.json", "utf8"))
const rust = { string: "String", integer: "i64", boolean: "bool" }
const out = ["// Generated from readings.json. Do not edit.", ""]
for (const [name, fields] of Object.entries(contract)) {
  const ty = (f) => (f.required ? rust[f.type] : `Option<${rust[f.type]}>`)
  out.push("#[derive(Debug, Clone, PartialEq)]", `pub struct ${name} {`)
  for (const f of fields) out.push(`    pub ${f.name}: ${ty(f)},`)
  out.push("}", "", `impl ${name} {`)
  out.push(`    pub const FIELDS: &'static [&'static str] = &[${fields.map((f) => JSON.stringify(f.name)).join(", ")}];`, "")
  out.push("    pub fn parse(record: &str) -> Result<Self, String> {")
  for (const f of fields) out.push(`        let mut ${f.name}: Option<${rust[f.type]}> = None;`)
  out.push("        for pair in record.split(';').filter(|p| !p.is_empty()) {",
    "            let (key, value) = pair.split_once('=').ok_or_else(|| format!(\"malformed pair {pair}\"))?;",
    "            match key {")
  for (const f of fields) {
    const conv = f.type === "string" ? "value.to_string()"
      : `value.parse::<${rust[f.type]}>().map_err(|_| format!(\"${f.name}: expected ${f.type}\"))?`
    out.push(`                "${f.name}" => ${f.name} = Some(${conv}),`)
  }
  out.push("                other => return Err(format!(\"{other}: unknown field\")),", "            }", "        }")
  out.push("        Ok(Self {")
  for (const f of fields) {
    out.push(f.required
      ? `            ${f.name}: ${f.name}.ok_or("${f.name}: missing")?,`
      : `            ${f.name},`)
  }
  out.push("        })", "    }", "}", "")
}
mkdirSync("generated", { recursive: true })
writeFileSync("generated/readings.rs", out.join("\n"))
