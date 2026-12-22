//! Real one-request mirrors ensure repeated source preparation is offline.
use anneal_action::Action;
use anneal_analysis::{demanded_actions, Analyzer};
use anneal_core::{Configuration, Digest, Label, Platform};
use anneal_exec::LocalExecutor;
use anneal_loader::load_package;
use anneal_rules::builtin_rules;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::Path,
    process::Command,
};

fn mirror(commit: &str, body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/archive/{commit}.tar.gz",
        listener.local_addr().unwrap()
    );
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        for line in BufReader::new(&stream).lines() {
            if line.unwrap().is_empty() {
                break;
            }
        }
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(&body).unwrap();
    });
    url
}

fn repository(files: &[(&str, &str)]) -> String {
    let tmp = tempfile::tempdir().unwrap();
    for (path, body) in files {
        let path = tmp.path().join("release").join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    let tar = Command::new("tar")
        .current_dir(tmp.path())
        .env("COPYFILE_DISABLE", "1")
        .args(["czf", "-", "release"])
        .output()
        .unwrap();
    assert!(tar.status.success());
    let pin = Digest::of(&tar.stdout).to_hex();
    let url = mirror("v1", tar.stdout);
    format!(r#"http_archive(name="upstream",url="{url}",sha256="{pin}",strip_prefix="release")"#)
}

fn analyze(
    root: &Path,
    exec: &LocalExecutor,
    build: &str,
    target: &str,
) -> Result<Vec<Action>, String> {
    fs::write(root.join("BUILD"), build).unwrap();
    let rules = builtin_rules();
    let cfg = Configuration::new(Platform::new("host", "host"), Default::default());
    let graph = load_package(root, "", &rules).map_err(|e| e.to_string())?;
    let label = Label::parse(target).unwrap();
    let result = Analyzer::new(&graph, &rules, &cfg, root, exec.cas())
        .with_executor(exec)
        .analyze(&label)
        .map_err(|e| e.to_string())?;
    Ok(demanded_actions(&result, &label, false))
}

const MANIFEST: &str = "[package]\nname='server'\nversion='1.0.0'\nedition='2021'\n";
const LOCK: &str = "version = 4\n[[package]]\nname='server'\nversion='1.0.0'\n";
#[test]
fn upstream_binary_changes_on_repin_and_recovers_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    fs::write(root.join("Cargo.toml"), "invalid local manifest").unwrap();
    let build = |version: &str| {
        let repo = repository(&[
            ("services/api/Cargo.toml", MANIFEST),
            ("services/api/Cargo.lock", LOCK),
            (
                "services/api/src/main.rs",
                &format!(r#"fn main() {{println!("{version}")}}"#),
            ),
            ("services/api/BUILD", "fail('untrusted BUILD executed')"),
            ("services/api/anneal.toml", "invalid config"),
            ("src/main.rs", "compile_error!(\"wrong package\");"),
        ]);
        format!("{repo}\ncargo_workspace(name='app',src='//:upstream',subdir='services/api')\n")
    };
    let first = build("one");
    let second = build("two");
    let mut digests = Vec::new();
    for (decl, hit) in [
        (&first, false),
        (&first, true),
        (&second, false),
        (&first, true),
    ] {
        let actions = analyze(root, &exec, decl, "//:app[bin:server]").unwrap();
        let index = actions
            .iter()
            .position(|a| a.name().starts_with("cargo_workspace build"))
            .unwrap();
        let results = exec.execute_graph(&actions).unwrap();
        assert!(results.iter().all(|r| r.success()), "{results:?}");
        assert_eq!(results[index].cache_hit, hit);
        digests.push(results[index].outputs.clone());
        assert!(!root.join("services").exists());
        assert!(!root.join("Cargo.lock").exists());
    }
    assert_ne!(digests[0], digests[2]);
    assert_eq!(digests[0], digests[3]);
}

#[test]
fn never_fall_back_to_local_files_or_prepare_arbitrary_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    fs::write(root.join("Cargo.lock"), LOCK).unwrap();
    let repo = repository(&[("Cargo.toml", MANIFEST), ("src/main.rs", "fn main(){}")]);
    for (build,expected) in [
        (format!("{repo}\ncargo_workspace(name='app',src='//:upstream')"),"Cargo.lock"),
        ("cargo_workspace(name='app',subdir='foo')".into(),"subdir requires src"),
        ("cargo_workspace(name='app',src='//:app',subdir='../escape')".into(),"clean relative"),
        ("genrule(name='bad',cmd='false',out_dirs=['dir'])\ncargo_workspace(name='app',src='//:bad')".into(),"not a pinned archive"),
    ] {
        let e=analyze(root,&exec,&build,"//:app").unwrap_err();
        assert!(e.contains(expected),"{e}");
    }
}

#[test]
fn python_and_node_packages_use_their_own_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let repo=repository(&[
        ("py/pyproject.toml","[project]\nname='demo'\nversion='1.0.0'\nrequires-python='>=3.10'\n"),
        ("py/uv.lock","version=1\nrevision=3\nrequires-python='>=3.10'\n[[package]]\nname='demo'\nversion='1.0.0'\nsource={virtual='.'}\n"),
        ("py/main.py","open('result','w').write('python')"),
        ("js/package.json", r#"{"name":"demo","version":"1.0.0","scripts":{"build":"node index.js"}}"#),
        ("js/package-lock.json", r#"{"name":"demo","version":"1.0.0","lockfileVersion":3,"packages":{"":{"name":"demo","version":"1.0.0"}}}"#),
        ("js/pnpm-lock.yaml","lockfileVersion: '9.0'\nsettings:\n  autoInstallPeers: true\n  excludeLinksFromLockfile: false\nimporters:\n  .: {}\n"),
        ("js/index.js","require('fs').writeFileSync('result','node')"),
    ]);
    let build = format!(
        r#"{repo}
python_workspace(name="py",src="//:upstream",subdir="py",srcs=["main.py"],generate=["main.py"],outs=["result"])
npm_workspace(name="npm",src="//:upstream",subdir="js",scripts={{"build":{{"kind":"build","outputs":["result"]}}}})
pnpm_workspace(name="pnpm",src="//:upstream",subdir="js",scripts={{"build":{{"kind":"build","outputs":["result"]}}}})
"#
    );
    for (target, expected) in [
        ("//:py", "python"),
        ("//:npm[build]", "node"),
        ("//:pnpm[build]", "node"),
    ] {
        let actions = analyze(root, &exec, &build, target).unwrap();
        let results = exec.execute_graph(&actions).unwrap();
        assert!(results.iter().all(|r| r.success()), "{target} {results:?}");
        assert!(
            results.iter().any(|r| r
                .outputs
                .values()
                .any(|d| *d == Digest::of(expected.as_bytes()))),
            "{target} {results:?}"
        );
    }
}

#[test]
fn only_the_selected_transformed_files_reach_the_compiler() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let repo = repository(&[
        ("app/Cargo.toml", MANIFEST),
        ("app/src/main.rs", "compile_error!(\"patch me\");\n"),
    ]);
    fs::write(root.join("app.lock"), LOCK).unwrap();
    let build = format!(
        r#"{repo}
subtree(name="selected",src="//:upstream",subdir="app")
overlay_tree(name="locked",src="//:selected",files={{"Cargo.lock":"app.lock"}})
patch_tree(name="patched",src="//:locked",patches=["change.diff"])
cargo_workspace(name="app",src="//:patched")
"#
    );
    for change in ["first", "second", "first"] {
        let body = format!("fn main() {{ println!(\"{change}\"); }}\n");
        fs::write(root.join("change.diff"),format!("--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n-compile_error!(\"patch me\");\n+{body}")).unwrap();
        let actions = analyze(root, &exec, &build, "//:app").unwrap();
        let action = actions
            .iter()
            .find(|a| a.name().starts_with("cargo_workspace build"))
            .unwrap();
        assert_eq!(
            action.inputs()["src/main.rs"].source,
            anneal_action::InputSource::Blob(Digest::of(body.as_bytes()))
        );
        assert!(!root.join("src").exists());
        assert!(!root.join("Cargo.lock").exists());
    }
}
