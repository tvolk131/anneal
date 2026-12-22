#!/usr/bin/env node
import path from "node:path";
import { fileURLToPath } from "node:url";

import { runCli, WasmExecutionError } from "../../examples/wasm-generator/runtime/runner.mjs";
import { WasmPolicyError } from "../../examples/wasm-generator/runtime/validator.mjs";

export * from "../../examples/wasm-generator/runtime/runner.mjs";

const thisFile = fileURLToPath(import.meta.url);
if (process.argv[1] && path.resolve(process.argv[1]) === path.resolve(thisFile)) {
  try {
    runCli();
  } catch (err) {
    const code =
      err instanceof WasmPolicyError || err instanceof WasmExecutionError
        ? err.code
        : "CLI_ERROR";
    process.stderr.write(`[${code}] ${err.message}\n`);
    process.exit(1);
  }
}
