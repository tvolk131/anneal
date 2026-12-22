//! Test timing reports share a single set of observations with --write-timings.
use serde_json::Value;
use std::process::Command;

#[test]
fn verbose_test_timings_cover_executed_actions_and_preserve_json_and_shard_records() {
    for (label, count) in [("//:a", 1), ("//...", 2)] {
        for json in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            // Distinct commands force both actions to execute. Identical
            // commands can coalesce into one execution and a local hit.
            std::fs::write(
                tmp.path().join("BUILD"),
                r#"
genrule(name = "gen", outs = ["data.txt"], cmd = "echo hi > $(OUTS)", deterministic = True)
command_test(name = "a", deps = ["//:gen"], cmd = "test -s $(SRCS)", deterministic = True)
command_test(name = "b", deps = ["//:gen"], cmd = "test -f $(SRCS)", deterministic = True)
"#,
            )
            .unwrap();
            let run = |args: &[&str]| {
                let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
                    .current_dir(tmp.path())
                    .env("ANNEAL_STORE_DIR", "local")
                    .env_remove("ANNEAL_REMOTE_CACHE")
                    .args(["test", label])
                    .args(args)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                String::from_utf8(out.stdout).unwrap()
            };
            let mut args = vec!["-v", "--write-timings", "times.json"];
            if json {
                args.push("--json");
            }
            let output = run(&args);
            let saved: Value =
                serde_json::from_slice(&std::fs::read(tmp.path().join("times.json")).unwrap())
                    .unwrap();
            assert_eq!(saved.as_object().unwrap().len(), count);
            assert!(saved["command_test //:a"].as_u64().unwrap() > 0);
            if json {
                assert_eq!(serde_json::from_str::<Value>(&output).unwrap()["ok"], true);
            } else {
                assert!(output.contains("timing  genrule //:gen"));
                assert_eq!(output.matches("timing  command_test").count(), count);
                for phase in [
                    "materialize",
                    "restore",
                    "run",
                    "capture",
                    "save",
                    "teardown",
                ] {
                    assert!(output.contains(&format!("  {phase} ")), "{output}");
                }
                let cached = run(&["-v"]);
                assert!(cached.contains("timing  load and analyze"));
                assert_eq!(cached.matches("timing  ").count(), 1);
                assert!(!run(&[]).contains("timing  "));
            }
        }
    }
}
