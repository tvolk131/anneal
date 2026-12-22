//! End-to-end tests for optional scoped inputs (`srcs` and `scripts[name].inputs`)
//! on `npm_workspace`.
//!
//! Verifies:
//! - Scoped generator scripts avoid rerunning on unrelated UI edits/deletions while
//!   unscoped sibling consumers still re-verify against the cached generated tree.
//! - Action cache keys and actual staged sandbox files correspond 1-to-1; attempting
//!   to read an undeclared package file fails inside the sealed sandbox.
//! - No implicit narrowing (unscoped targets and unscoped sibling scripts still sweep
//!   the package) and no implicit caching (`deterministic = True` remains opt-in).
//! - Manifest, lockfile, env, routed `data`, executable-bit changes, and deletions
//!   all invalidate soundly.
//! - Cold vs warm Anneal outputs and native `npm run` outputs match byte-for-byte.
//! - Unsafe and ambiguous declarations fail loudly.

mod common;
use common::{workspace_command as anneal_cmd, write_file as put};

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

fn run_json(root: &Path, store_dir: &str, args: &[&str], expected_exit: i32) -> Value {
    common::run_json(anneal_cmd(root, store_dir).args(args), expected_exit)
}

fn run_status(root: &Path, store_dir: &str, args: &[&str]) -> (i32, String, String) {
    let out = anneal_cmd(root, store_dir).args(args).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn commit(root: &Path) {
    for args in [
        vec!["init", "-q"],
        vec!["add", "."],
        vec!["commit", "-qm", "seed"],
    ] {
        let ok = Command::new("git")
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git commit failed");
    }
}

fn action<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["action"] == name)
        .unwrap_or_else(|| panic!("missing action {name:?} in {report}"))
}

fn read_tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let mut entries: Vec<_> = fs::read_dir(cur).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let p = entry.path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                let rel = p
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn seed_openapi_workspace(root: &Path, frontend_build: &str) {
    put(
        root,
        ".gitignore",
        ".anneal/\n/frontend/src/client/\n/frontend/node_modules/\n",
    );
    put(
        root,
        "anneal.toml",
        r#"[[materialize]]
target = "//frontend:app"

[[verify.required]]
target = "//frontend:app"
kind = "check"
when = ["//backend:openapi"]
"#,
    );
    put(
        root,
        "backend/schema.json",
        r#"{"title":"Items","fields":["id","title","description"]}"#,
    );
    put(
        root,
        "backend/BUILD",
        r#"genrule(
    name = "openapi",
    srcs = ["schema.json"],
    outs = ["openapi.json"],
    cmd = "cp schema.json openapi.json",
    deterministic = True,
)
"#,
    );

    put(
        root,
        "frontend/package.json",
        &json!({
            "name": "frontend",
            "private": true,
            "version": "1.0.0",
            "type": "module",
            "scripts": {
                "generate-client": "node gen-client.mjs",
                "typecheck": "node check-ui.mjs"
            }
        })
        .to_string(),
    );
    put(
        root,
        "frontend/package-lock.json",
        &json!({
            "name": "frontend",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "packages": {
                "": {
                    "name": "frontend",
                    "version": "1.0.0"
                }
            }
        })
        .to_string(),
    );
    put(
        root,
        "frontend/openapi-ts.config.mjs",
        "export default { header: '// generated-v1', outputDir: 'src/client' };\n",
    );
    put(
        root,
        "frontend/gen-client.mjs",
        r#"import fs from 'node:fs';
import path from 'node:path';
import cfg from './openapi-ts.config.mjs';

const spec = JSON.parse(fs.readFileSync('openapi.json', 'utf8'));
const envTag = process.env.GEN_TAG || 'default';
const outDir = process.env.OUT_DIR || cfg.outputDir;
fs.mkdirSync(outDir, { recursive: true });
fs.writeFileSync(
  path.join(outDir, 'types.gen.mjs'),
  `${cfg.header}\n// tag=${envTag}\nexport const FIELDS = ${JSON.stringify(spec.fields)};\n`
);
fs.writeFileSync(
  path.join(outDir, 'sdk.gen.mjs'),
  `${cfg.header}\nimport { FIELDS } from './types.gen.mjs';\nexport function hasField(name) { return FIELDS.includes(name); }\n`
);
"#,
    );
    put(
        root,
        "frontend/check-ui.mjs",
        r#"import fs from 'node:fs';
import { hasField } from './src/client/sdk.gen.mjs';
import { REQUIRED_FIELDS, label } from './src/components/ItemCard.mjs';

for (const f of REQUIRED_FIELDS) {
  if (!hasField(f)) {
    console.error(`contract mismatch: missing field ${f}`);
    process.exit(1);
  }
}
if (!label().trim()) {
  console.error('empty label');
  process.exit(1);
}
if (fs.existsSync('src/components/Unused.mjs')) {
  fs.readFileSync('src/components/Unused.mjs', 'utf8');
}
"#,
    );
    put(
        root,
        "frontend/src/components/ItemCard.mjs",
        "export const REQUIRED_FIELDS = ['id', 'title', 'description'];\nexport function label() { return 'Item v1'; }\n",
    );
    put(
        root,
        "frontend/src/components/Unused.mjs",
        "export const unused = 1;\n",
    );
    put(root, "frontend/BUILD", frontend_build);
}

#[test]
fn scoped_srcs_skips_generator_on_ui_edits_and_matches_cold_and_native() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    seed_openapi_workspace(
        &root,
        r#"npm_workspace(
    name = "client",
    srcs = ["openapi-ts.config.mjs", "gen-client.mjs"],
    data = {"//backend:openapi": "openapi.json"},
    scripts = {
        "generate-client": {
            "kind": "build",
            "output_dirs": ["src/client"],
            "deterministic": True,
        },
    },
)

npm_workspace(
    name = "app",
    node_modules = "//frontend:client[env]",
    data = {"//frontend:client": "src/client"},
    scripts = {
        "typecheck": {
            "kind": "build",
            "deterministic": True,
        },
    },
)
"#,
    );
    commit(&root);

    // 1. Clean full verification + setup.
    let clean = run_json(&root, "local", &["verify", "--full"], 0);
    assert_eq!(clean["ok"], true);
    assert_eq!(
        action(
            &clean,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none"
    );
    assert_eq!(
        action(&clean, "npm_workspace build //frontend:app typecheck")["cache"],
        "none"
    );
    let (rc, _, stderr) = run_status(&root, "local", &["setup"]);
    assert_eq!(rc, 0, "setup failed: {stderr}");
    let (rc, _, _) = run_status(&root, "local", &["setup", "--check"]);
    assert_eq!(rc, 0);
    let warm_client_tree = read_tree(&root.join("frontend/src/client"));
    assert_eq!(warm_client_tree.len(), 2);

    // 2. Unrelated UI edit: generator MUST hit local cache, typecheck MUST rerun and pass.
    put(
        &root,
        "frontend/src/components/ItemCard.mjs",
        "export const REQUIRED_FIELDS = ['id', 'title', 'description'];\nexport function label() { return 'Item v2 UI copy'; }\n",
    );
    let ui_edit = run_json(&root, "local", &["verify"], 0);
    assert_eq!(ui_edit["ok"], true);
    assert_eq!(
        action(
            &ui_edit,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "local",
        "unrelated UI edit must not rerun scoped generator: {ui_edit}"
    );
    assert_eq!(
        action(&ui_edit, "npm_workspace build //frontend:app typecheck")["cache"],
        "none",
        "unscoped UI consumer must rerun on UI edit: {ui_edit}"
    );
    let (rc, _, _) = run_status(&root, "local", &["setup", "--check"]);
    assert_eq!(rc, 0, "materialized client must remain fresh after UI edit");

    // 3. Unrelated UI file deletion: generator STILL hits cache, typecheck reruns and passes.
    fs::remove_file(root.join("frontend/src/components/Unused.mjs")).unwrap();
    let ui_del = run_json(&root, "local", &["verify"], 0);
    assert_eq!(ui_del["ok"], true);
    assert_eq!(
        action(
            &ui_del,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "local"
    );
    assert_eq!(
        action(&ui_del, "npm_workspace build //frontend:app typecheck")["cache"],
        "none"
    );

    // 4. Breaking UI edit: generator STILL hits cache, typecheck catches the error.
    put(
        &root,
        "frontend/src/components/ItemCard.mjs",
        "export const REQUIRED_FIELDS = ['id', 'nonexistent_field'];\nexport function label() { return 'Broken'; }\n",
    );
    let ui_bad = run_json(&root, "local", &["verify"], 1);
    assert_eq!(ui_bad["ok"], false);
    assert_eq!(
        action(
            &ui_bad,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "local"
    );
    assert_eq!(
        action(&ui_bad, "npm_workspace build //frontend:app typecheck")["code"],
        "action_failed"
    );

    // 5. Cold vs warm parity + native parity.
    put(
        &root,
        "frontend/src/components/ItemCard.mjs",
        "export const REQUIRED_FIELDS = ['id', 'title', 'description'];\nexport function label() { return 'Item v2 UI copy'; }\n",
    );
    let cold_store = tmp.path().join("cold-store");
    let cold = run_json(
        &root,
        cold_store.to_str().unwrap(),
        &["verify", "--full"],
        0,
    );
    assert_eq!(
        action(
            &cold,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none"
    );
    // Export cold client tree via `anneal setup` into a clean worktree copy.
    fs::remove_dir_all(root.join("frontend/src/client")).unwrap();
    let (rc, _, stderr) = run_status(&root, cold_store.to_str().unwrap(), &["setup"]);
    assert_eq!(rc, 0, "cold setup failed: {stderr}");
    let cold_client_tree = read_tree(&root.join("frontend/src/client"));
    assert_eq!(
        warm_client_tree, cold_client_tree,
        "warm and cold client trees must match byte-for-byte"
    );

    // Native run outside Anneal.
    let native = tmp.path().join("native-frontend");
    fs::create_dir_all(&native).unwrap();
    for f in [
        "package.json",
        "package-lock.json",
        "openapi-ts.config.mjs",
        "gen-client.mjs",
        "check-ui.mjs",
        "src/components/ItemCard.mjs",
    ] {
        put(
            &native,
            f,
            &fs::read_to_string(root.join("frontend").join(f)).unwrap(),
        );
    }
    fs::copy(
        root.join("backend/schema.json"),
        native.join("openapi.json"),
    )
    .unwrap();
    let gen_out = Command::new("npm")
        .current_dir(&native)
        .args(["run", "generate-client"])
        .output()
        .unwrap();
    assert!(
        gen_out.status.success(),
        "native generate-client failed: {}",
        String::from_utf8_lossy(&gen_out.stderr)
    );
    let tc_out = Command::new("npm")
        .current_dir(&native)
        .args(["run", "typecheck"])
        .output()
        .unwrap();
    assert!(
        tc_out.status.success(),
        "native typecheck failed: {}",
        String::from_utf8_lossy(&tc_out.stderr)
    );
    let native_client_tree = read_tree(&native.join("src/client"));
    assert_eq!(
        warm_client_tree, native_client_tree,
        "Anneal scoped client output must match native npm run byte-for-byte"
    );
}

#[test]
fn staged_files_match_cache_key_and_undeclared_reads_fail_in_sandbox() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    seed_openapi_workspace(
        &root,
        r#"npm_workspace(
    name = "client",
    srcs = ["openapi-ts.config.mjs", "gen-client.mjs"],
    data = {"//backend:openapi": "openapi.json"},
    scripts = {
        "generate-client": {
            "kind": "build",
            "outputs": ["staged.json"],
            "deterministic": True,
        },
    },
)
"#,
    );
    // Generator inspects the exact sandbox working tree (excluding node_modules and .anneal).
    put(
        &root,
        "frontend/gen-client.mjs",
        r#"import fs from 'node:fs';
import path from 'node:path';

function walk(dir, base = '') {
  const out = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === 'node_modules' || entry.name === '.anneal' || entry.name === '.home' || entry.name === '.tmp') continue;
    const rel = base ? `${base}/${entry.name}` : entry.name;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) out.push(...walk(full, rel));
    else out.push(rel);
  }
  return out.sort();
}

const files = walk('.');
fs.writeFileSync('staged.json', JSON.stringify(files));
"#,
    );
    commit(&root);

    let out_file = root.join(".anneal/staged-out.json");
    let (rc, _, stderr) = run_status(
        &root,
        "local",
        &[
            "build",
            "//frontend:client",
            "--out",
            out_file.to_str().unwrap(),
        ],
    );
    assert_eq!(rc, 0, "build failed: {stderr}");
    let staged: Vec<String> =
        serde_json::from_str(&fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(
        staged,
        vec![
            "gen-client.mjs",
            "openapi-ts.config.mjs",
            "openapi.json",
            "package-lock.json",
            "package.json",
        ],
        "sandbox must stage ONLY cache-keyed files"
    );

    // Attempting to read an undeclared package file MUST fail inside the sandbox.
    put(
        &root,
        "frontend/gen-client.mjs",
        r#"import fs from 'node:fs';
const secret = fs.readFileSync('src/components/ItemCard.mjs', 'utf8');
fs.writeFileSync('staged.json', JSON.stringify({ secret }));
"#,
    );
    let (rc, stdout, stderr) = run_status(&root, "local", &["build", "//frontend:client"]);
    assert_ne!(
        rc, 0,
        "undeclared read must fail in sealed sandbox; stdout={stdout} stderr={stderr}"
    );

    // Declaring the file in `srcs` makes it both staged AND part of the cache key.
    put(
        &root,
        "frontend/BUILD",
        r#"npm_workspace(
    name = "client",
    srcs = ["openapi-ts.config.mjs", "gen-client.mjs", "src/components/ItemCard.mjs"],
    data = {"//backend:openapi": "openapi.json"},
    scripts = {
        "generate-client": {
            "kind": "build",
            "outputs": ["staged.json"],
            "deterministic": True,
        },
    },
)
"#,
    );
    let run1 = run_json(&root, "local", &["build", "//frontend:client"], 0);
    assert_eq!(
        action(
            &run1,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none"
    );
    // Now editing ItemCard.mjs MUST invalidate the cache key.
    put(
        &root,
        "frontend/src/components/ItemCard.mjs",
        "export const REQUIRED_FIELDS = ['id'];\nexport function label() { return 'updated'; }\n",
    );
    let run2 = run_json(&root, "local", &["build", "//frontend:client"], 0);
    assert_eq!(
        action(
            &run2,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none"
    );
}

#[test]
fn scoped_inputs_invalidate_on_config_manifest_lock_env_routed_data_exec_bit_and_deletions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    seed_openapi_workspace(
        &root,
        r#"npm_workspace(
    name = "env",
)

npm_workspace(
    name = "client",
    node_modules = "//frontend:env[env]",
    srcs = ["openapi-ts.config.mjs", "gen-client.mjs"],
    data = {"//backend:openapi": "openapi.json"},
    env = {"GEN_TAG": "v1"},
    scripts = {
        "generate-client": {
            "kind": "build",
            "output_dirs": ["src/client"],
            "env": {"SCRIPT_FLAG": "a"},
            "deterministic": True,
        },
    },
)
"#,
    );
    commit(&root);

    // Warm build.
    let w1 = run_json(&root, "local", &["build", "//frontend:client"], 0);
    assert_eq!(
        action(&w1, "npm_workspace build //frontend:client generate-client")["cache"],
        "none"
    );
    let w2 = run_json(&root, "local", &["build", "//frontend:client"], 0);
    assert_eq!(
        action(&w2, "npm_workspace build //frontend:client generate-client")["cache"],
        "local"
    );

    // 1. Config input change -> MISS.
    put(
        &root,
        "frontend/openapi-ts.config.mjs",
        "export default { header: '// generated-v2', outputDir: 'src/client' };\n",
    );
    let r_cfg = run_json(&root, "local", &["build", "//frontend:client"], 0);
    assert_eq!(
        action(
            &r_cfg,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none"
    );

    // 2. package.json manifest change -> MISS.
    let mut pkg: Value =
        serde_json::from_str(&fs::read_to_string(root.join("frontend/package.json")).unwrap())
            .unwrap();
    pkg["version"] = json!("1.0.1");
    put(&root, "frontend/package.json", &pkg.to_string());
    let r_pkg = run_json(&root, "local", &["build", "//frontend:client"], 0);
    assert_eq!(
        action(
            &r_pkg,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none"
    );

    // 3. package-lock.json change -> MISS.
    let mut lock: Value =
        serde_json::from_str(&fs::read_to_string(root.join("frontend/package-lock.json")).unwrap())
            .unwrap();
    lock["version"] = json!("1.0.1");
    lock["packages"][""]["version"] = json!("1.0.1");
    put(&root, "frontend/package-lock.json", &lock.to_string());
    let r_lock = run_json(&root, "local", &["build", "//frontend:client"], 0);
    assert_eq!(
        action(
            &r_lock,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none"
    );

    // 4. Target env change -> MISS.
    let build_v2 = fs::read_to_string(root.join("frontend/BUILD"))
        .unwrap()
        .replace(r#""GEN_TAG": "v1""#, r#""GEN_TAG": "v2""#);
    put(&root, "frontend/BUILD", &build_v2);
    let r_env = run_json(&root, "local", &["build", "//frontend:client"], 0);
    assert_eq!(
        action(
            &r_env,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none"
    );

    // 5. Per-script env change -> MISS.
    let build_v3 = build_v2.replace(r#""SCRIPT_FLAG": "a""#, r#""SCRIPT_FLAG": "b""#);
    put(&root, "frontend/BUILD", &build_v3);
    let r_senv = run_json(&root, "local", &["build", "//frontend:client"], 0);
    assert_eq!(
        action(
            &r_senv,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none"
    );

    // 6. Routed `data` input change -> MISS.
    put(
        &root,
        "backend/schema.json",
        r#"{"title":"Items","fields":["id","title","description","summary"]}"#,
    );
    let r_data = run_json(&root, "local", &["build", "//frontend:client"], 0);
    assert_eq!(
        action(
            &r_data,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none"
    );

    // 7. Executable bit change on declared input -> MISS.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let gen_path = root.join("frontend/gen-client.mjs");
        let mut perms = fs::metadata(&gen_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gen_path, perms).unwrap();
        let r_exec = run_json(&root, "local", &["build", "//frontend:client"], 0);
        assert_eq!(
            action(
                &r_exec,
                "npm_workspace build //frontend:client generate-client"
            )["cache"],
            "none"
        );
    }

    // 8. Deletion of package-lock.json on a shared-node_modules consumer -> MISS (not stale hit).
    // Point `client` to a separate package's `[env]` so `frontend/package-lock.json` is optional.
    put(
        &root,
        "envpkg/package.json",
        &json!({"name": "envpkg", "private": true}).to_string(),
    );
    put(
        &root,
        "envpkg/package-lock.json",
        &json!({"name": "envpkg", "version": "1.0.0", "lockfileVersion": 3, "packages": {"": {}}})
            .to_string(),
    );
    put(&root, "envpkg/BUILD", r#"npm_workspace(name = "env")"#);
    put(
        &root,
        "frontend/BUILD",
        r#"npm_workspace(
    name = "client",
    node_modules = "//envpkg:env[env]",
    srcs = ["openapi-ts.config.mjs", "gen-client.mjs"],
    data = {"//backend:openapi": "openapi.json"},
    scripts = {
        "generate-client": {
            "kind": "build",
            "output_dirs": ["src/client"],
            "deterministic": True,
        },
    },
)
"#,
    );
    let r_pre_del = run_json(&root, "local", &["build", "//frontend:client"], 0);
    assert_eq!(
        action(
            &r_pre_del,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none"
    );
    fs::remove_file(root.join("frontend/package-lock.json")).unwrap();
    let r_post_del = run_json(&root, "local", &["build", "//frontend:client"], 0);
    assert_eq!(
        action(
            &r_post_del,
            "npm_workspace build //frontend:client generate-client"
        )["cache"],
        "none",
        "deleting package-lock.json must invalidate cached action"
    );

    // 9. Deletion of declared `srcs` file -> hard analysis failure.
    fs::remove_file(root.join("frontend/openapi-ts.config.mjs")).unwrap();
    let (rc, _, stderr) = run_status(&root, "local", &["build", "//frontend:client"]);
    assert_ne!(rc, 0, "deleted declared input must fail");
    assert!(
        stderr.contains("openapi-ts.config.mjs") && stderr.contains("does not exist"),
        "expected missing-input diagnostic, got: {stderr}"
    );
}

#[test]
fn per_script_inputs_avoids_implicit_narrowing_and_keeps_deterministic_opt_in() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    // Mixed target: `generate-client` opts into per-script `inputs`, `typecheck` does not;
    // plus a non-deterministic scoped script (`gen-uncached`).
    seed_openapi_workspace(
        &root,
        r#"npm_workspace(
    name = "web",
    data = {"//backend:openapi": "openapi.json"},
    scripts = {
        "generate-client": {
            "kind": "build",
            "inputs": ["openapi-ts.config.mjs", "gen-client.mjs"],
            "output_dirs": ["src/client"],
            "deterministic": True,
        },
        "typecheck": {
            "kind": "build",
            "deterministic": True,
        },
    },
)

npm_workspace(
    name = "uncached",
    node_modules = "//frontend:web[env]",
    srcs = ["openapi-ts.config.mjs", "gen-client.mjs"],
    data = {"//backend:openapi": "openapi.json"},
    env = {"OUT_DIR": "src/client-uncached"},
    scripts = {
        "generate-client": {
            "kind": "build",
            "output_dirs": ["src/client-uncached"],
        },
    },
)
"#,
    );
    // For the mixed target test, make typecheck read ItemCard.mjs directly (without routed client).
    put(
        &root,
        "frontend/check-ui.mjs",
        "import { label } from './src/components/ItemCard.mjs'; if (!label()) process.exit(1);\n",
    );
    commit(&root);

    // Warm both scripts.
    let g1 = run_json(
        &root,
        "local",
        &["build", "//frontend:web[generate-client]"],
        0,
    );
    assert_eq!(
        action(&g1, "npm_workspace build //frontend:web generate-client")["cache"],
        "none"
    );
    let t1 = run_json(&root, "local", &["check", "//frontend:web"], 0);
    assert_eq!(
        action(&t1, "npm_workspace build //frontend:web typecheck")["cache"],
        "none"
    );

    // Edit unrelated UI file: scoped `generate-client` hits cache, unscoped `typecheck` reruns.
    put(
        &root,
        "frontend/src/components/ItemCard.mjs",
        "export const REQUIRED_FIELDS = ['id'];\nexport function label() { return 'UI edit'; }\n",
    );
    let g2 = run_json(
        &root,
        "local",
        &["build", "//frontend:web[generate-client]"],
        0,
    );
    assert_eq!(
        action(&g2, "npm_workspace build //frontend:web generate-client")["cache"],
        "local"
    );
    let t2 = run_json(&root, "local", &["check", "//frontend:web"], 0);
    assert_eq!(
        action(&t2, "npm_workspace build //frontend:web typecheck")["cache"],
        "none",
        "sibling script without `inputs` must not be implicitly narrowed"
    );

    // Scoped target WITHOUT `deterministic = True` never caches even with no edits.
    let u1 = run_json(&root, "local", &["build", "//frontend:uncached"], 0);
    assert_eq!(
        action(
            &u1,
            "npm_workspace build //frontend:uncached generate-client"
        )["cache"],
        "none"
    );
    let u2 = run_json(&root, "local", &["build", "//frontend:uncached"], 0);
    assert_eq!(
        action(
            &u2,
            "npm_workspace build //frontend:uncached generate-client"
        )["cache"],
        "none",
        "scoping must never implicitly enable caching"
    );
}

#[test]
fn rejects_unsafe_scoped_input_declarations_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    seed_openapi_workspace(&root, "");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            root.join("frontend/openapi-ts.config.mjs"),
            root.join("frontend/symlink.mjs"),
        )
        .unwrap();
        std::os::unix::fs::symlink(root.join("frontend/src"), root.join("frontend/symlink-dir"))
            .unwrap();
    }

    let bad_builds: Vec<(&str, &str)> = vec![
        (
            "path traversal",
            r#"npm_workspace(name="client", srcs=["../backend/schema.json"], scripts={"generate-client":{"kind":"build","output_dirs":["src/client"]}})"#,
        ),
        (
            "absolute path",
            r#"npm_workspace(name="client", srcs=["/etc/hosts"], scripts={"generate-client":{"kind":"build","output_dirs":["src/client"]}})"#,
        ),
        (
            "glob wildcard",
            r#"npm_workspace(name="client", srcs=["*.mjs"], scripts={"generate-client":{"kind":"build","output_dirs":["src/client"]}})"#,
        ),
        (
            "directory entry",
            r#"npm_workspace(name="client", srcs=["src"], scripts={"generate-client":{"kind":"build","output_dirs":["src/client"]}})"#,
        ),
        (
            "trailing slash directory",
            r#"npm_workspace(name="client", srcs=["src/"], scripts={"generate-client":{"kind":"build","output_dirs":["src/client"]}})"#,
        ),
        (
            "reserved node_modules",
            r#"npm_workspace(name="client", srcs=["node_modules/pkg/index.js"], scripts={"generate-client":{"kind":"build","output_dirs":["src/client"]}})"#,
        ),
        (
            "reserved .git",
            r#"npm_workspace(name="client", srcs=[".git/HEAD"], scripts={"generate-client":{"kind":"build","output_dirs":["src/client"]}})"#,
        ),
        #[cfg(unix)]
        (
            "symlink file",
            r#"npm_workspace(name="client", srcs=["symlink.mjs"], scripts={"generate-client":{"kind":"build","output_dirs":["src/client"]}})"#,
        ),
        #[cfg(unix)]
        (
            "symlink parent dir",
            r#"npm_workspace(name="client", srcs=["symlink-dir/components/ItemCard.mjs"], scripts={"generate-client":{"kind":"build","output_dirs":["src/client"]}})"#,
        ),
        (
            "duplicate entry",
            r#"npm_workspace(name="client", srcs=["gen-client.mjs", "gen-client.mjs"], scripts={"generate-client":{"kind":"build","output_dirs":["src/client"]}})"#,
        ),
        (
            "combining srcs and script inputs",
            r#"npm_workspace(name="client", srcs=["gen-client.mjs"], scripts={"generate-client":{"kind":"build","inputs":["gen-client.mjs"],"output_dirs":["src/client"]}})"#,
        ),
        (
            "srcs without scripts",
            r#"npm_workspace(name="client", srcs=["gen-client.mjs"])"#,
        ),
        (
            "unknown script key typo",
            r#"npm_workspace(name="client", scripts={"generate-client":{"kind":"build","input":["gen-client.mjs"],"output_dirs":["src/client"]}})"#,
        ),
        (
            "output overlaps input",
            r#"npm_workspace(name="client", srcs=["src/components/ItemCard.mjs"], scripts={"generate-client":{"kind":"build","output_dirs":["src"]}})"#,
        ),
        (
            "routed data collides with srcs",
            r#"npm_workspace(name="client", srcs=["openapi-ts.config.mjs"], data={"//backend:openapi":"openapi-ts.config.mjs"}, scripts={"generate-client":{"kind":"build","output_dirs":["src/client"]}})"#,
        ),
    ];

    for (case, build_text) in bad_builds {
        put(&root, "frontend/BUILD", build_text);
        let (rc, stdout, stderr) = run_status(&root, "local", &["build", "//frontend:client"]);
        assert_ne!(
            rc, 0,
            "unsafe case `{case}` must fail; stdout={stdout} stderr={stderr}"
        );
    }
}
