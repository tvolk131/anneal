#[path = "../src/guide.rs"]
mod guide;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use serde_json::Value;

#[derive(Parser)]
struct TestCli {
    #[command(subcommand)]
    command: TestCommand,
}

#[derive(Subcommand)]
enum TestCommand {
    Guide(guide::Args),
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn parse_guide(args: &[&str]) -> Result<guide::Args, clap::Error> {
    let mut argv = vec!["anneal", "guide"];
    argv.extend_from_slice(args);
    let parsed = TestCli::try_parse_from(argv)?;
    let TestCommand::Guide(guide_args) = parsed.command;
    Ok(guide_args)
}

#[test]
fn cli_grammar_matches_main_wiring_and_enforces_conflicts() {
    let list = parse_guide(&[]).unwrap();
    assert!(list.topic.is_none() && list.search.is_none() && list.install_skill.is_none());
    assert!(!list.json);

    let topic = parse_guide(&["verification", "--json"]).unwrap();
    assert_eq!(topic.topic.as_deref(), Some("verification"));
    assert!(topic.json);

    let search = parse_guide(&["--search", "native checks", "--json"]).unwrap();
    assert_eq!(search.search.as_deref(), Some("native checks"));
    assert!(search.json);

    let install = parse_guide(&["--install-skill", "/tmp/skills", "--json"]).unwrap();
    assert_eq!(
        install.install_skill.as_deref(),
        Some(Path::new("/tmp/skills"))
    );
    assert!(install.json);

    assert!(parse_guide(&["verification", "--search", "audit"]).is_err());
    assert!(parse_guide(&["verification", "--install-skill", "/tmp/skills"]).is_err());
    assert!(parse_guide(&["--search", "audit", "--install-skill", "/tmp/skills"]).is_err());

    // Compile-time check that guide::run accepts both owned Args and &Args.
    let _call_owned = |a: guide::Args| guide::run(a);
    let _call_borrowed = |a: &guide::Args| guide::run(a);
}

#[test]
fn embedded_topics_match_docs_guide_files_one_to_one() {
    let docs_dir = repo_root().join("docs/guide");
    let mut disk_files = BTreeMap::new();
    for entry in fs::read_dir(&docs_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|s| s.to_str()) == Some("md") {
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            let content = fs::read_to_string(&path).unwrap();
            disk_files.insert(name, content);
        }
    }

    let topics = guide::all_topics();
    let expected_ids = [
        "adoption",
        "development",
        "verification",
        "generated-files",
        "worktrees",
        "performance",
        "troubleshooting",
        "language-recipes",
        "anti-patterns",
    ];
    let actual_ids: Vec<&str> = topics.iter().map(|t| t.id).collect();
    assert_eq!(actual_ids, expected_ids);

    let mut seen_names = BTreeSet::new();
    let mut registered_files = BTreeSet::new();
    for topic in topics {
        assert!(
            seen_names.insert(topic.id),
            "duplicate topic id {}",
            topic.id
        );
        for alias in topic.aliases {
            assert!(
                seen_names.insert(alias),
                "alias {alias} collides with another topic or alias"
            );
        }
        let expected_filename = format!("{}.md", topic.id);
        assert_eq!(topic.source, format!("docs/guide/{expected_filename}"));
        let disk_content = disk_files
            .get(&expected_filename)
            .unwrap_or_else(|| panic!("missing on-disk guide file {expected_filename}"));
        assert_eq!(
            topic.content, disk_content,
            "embedded drift in {expected_filename}"
        );
        assert!(
            topic.content.starts_with(&format!("# {}\n", topic.title)),
            "topic {} H1 must match title {:?}",
            topic.id,
            topic.title
        );
        registered_files.insert(expected_filename);
    }

    let disk_names: BTreeSet<String> = disk_files.keys().cloned().collect();
    assert_eq!(
        disk_names, registered_files,
        "docs/guide/*.md must match embedded TOPICS exactly"
    );
}

#[test]
fn list_and_topic_modes_work_in_text_and_json_with_aliases() {
    let list_text = guide::render(&parse_guide(&[]).unwrap()).unwrap();
    for topic in guide::all_topics() {
        assert!(
            list_text.contains(topic.id),
            "list output missing {}",
            topic.id
        );
    }

    let list_json: Value =
        serde_json::from_str(&guide::render(&parse_guide(&["--json"]).unwrap()).unwrap()).unwrap();
    assert_eq!(list_json["version"], 1);
    assert_eq!(list_json["ok"], true);
    assert_eq!(list_json["mode"], "list");
    assert_eq!(
        list_json["topics"].as_array().unwrap().len(),
        guide::all_topics().len()
    );
    assert_eq!(list_json["skill"]["name"], "anneal");

    // Canonical lookup + alias / casing / separator normalization.
    let canonical = guide::render(&parse_guide(&["language-recipes"]).unwrap()).unwrap();
    let via_alias = guide::render(&parse_guide(&["recipes"]).unwrap()).unwrap();
    let via_caps = guide::render(&parse_guide(&["Language_Recipes"]).unwrap()).unwrap();
    assert_eq!(canonical, via_alias);
    assert_eq!(canonical, via_caps);

    let topic_json: Value = serde_json::from_str(
        &guide::render(&parse_guide(&["generated_files", "--json"]).unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(topic_json["version"], 1);
    assert_eq!(topic_json["ok"], true);
    assert_eq!(topic_json["mode"], "topic");
    assert_eq!(topic_json["topic"]["id"], "generated-files");
    assert!(topic_json["topic"]["content"]
        .as_str()
        .unwrap()
        .contains("anneal setup"));

    // Headings must ignore `# comments` inside fenced shell/TOML code blocks.
    for topic in guide::all_topics() {
        let json: Value = serde_json::from_str(
            &guide::render(&parse_guide(&[topic.id, "--json"]).unwrap()).unwrap(),
        )
        .unwrap();
        let headings = json["topic"]["headings"].as_array().unwrap();
        assert!(!headings.is_empty(), "{} should expose headings", topic.id);
        for h in headings {
            let text = h.as_str().unwrap();
            assert!(
                !text.starts_with("or:") && !text.starts_with("allow_"),
                "code block comment leaked into headings for {}: {text:?}",
                topic.id
            );
        }
    }

    let err = guide::render(&parse_guide(&["does-not-exist"]).unwrap()).unwrap_err();
    assert!(err.contains("unknown guide topic"));
    assert!(err.contains("adoption"));
    assert!(err.contains("--search"));
}

#[test]
fn search_ranks_matches_and_handles_empty_or_missing_queries() {
    let err = guide::render(&parse_guide(&["--search", "   "]).unwrap()).unwrap_err();
    assert!(err.contains("empty"));

    let empty_json: Value = serde_json::from_str(
        &guide::render(&parse_guide(&["--search", "zzz_nonexistent_token_999", "--json"]).unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(empty_json["version"], 1);
    assert_eq!(empty_json["ok"], true);
    assert_eq!(empty_json["mode"], "search");
    assert_eq!(empty_json["total_matches"], 0);
    assert!(empty_json["topics"].as_array().unwrap().is_empty());

    let empty_text =
        guide::render(&parse_guide(&["--search", "zzz_nonexistent_token_999"]).unwrap()).unwrap();
    assert!(empty_text.contains("No guide matches"));

    // Multi-word query across verification & troubleshooting.
    let native_json: Value = serde_json::from_str(
        &guide::render(&parse_guide(&["--search", "with-native", "--json"]).unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(native_json["ok"], true);
    assert!(native_json["total_matches"].as_u64().unwrap() > 0);
    let topic_ids: Vec<&str> = native_json["topics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert!(topic_ids.contains(&"verification"));
    assert!(topic_ids.contains(&"anti-patterns"));

    // Verify line numbers reported by search actually point to matching lines.
    for topic_obj in native_json["topics"].as_array().unwrap() {
        let id = topic_obj["id"].as_str().unwrap();
        let content = guide::all_topics()
            .iter()
            .find(|t| t.id == id)
            .unwrap()
            .content;
        let lines: Vec<&str> = content.lines().collect();
        for m in topic_obj["matches"].as_array().unwrap() {
            let line_no = m["line"].as_u64().unwrap() as usize;
            let snippet = m["snippet"].as_str().unwrap();
            assert_eq!(lines[line_no - 1].trim(), snippet);
            assert!(snippet.to_ascii_lowercase().contains("with-native"));
        }
    }

    // Section-assisted multi-term query.
    let audit_text = guide::render(&parse_guide(&["--search", "anneal audit"]).unwrap()).unwrap();
    assert!(audit_text.contains("verification") || audit_text.contains("adoption"));
}

#[test]
fn install_skill_writes_portable_files_and_refuses_to_overwrite() {
    let tmp = tempfile::tempdir().unwrap();
    let skills_root = tmp.path().join("my-skills");

    // 1. Install into a parent skills directory (creates <dir>/anneal/...).
    let out = guide::render(
        &parse_guide(&["--install-skill", skills_root.to_str().unwrap(), "--json"]).unwrap(),
    )
    .unwrap();
    let parsed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(parsed["version"], 1);
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["mode"], "install_skill");
    assert_eq!(parsed["skill"], "anneal");

    let installed_dir = skills_root.join("anneal");
    assert_eq!(parsed["directory"], installed_dir.display().to_string());
    for file in guide::embedded_skill_files() {
        let disk = repo_root().join("skills/anneal").join(file.rel_path);
        let installed = installed_dir.join(file.rel_path);
        assert!(
            installed.is_file(),
            "missing installed file {}",
            installed.display()
        );
        assert_eq!(
            fs::read_to_string(&installed).unwrap(),
            fs::read_to_string(&disk).unwrap(),
            "installed {} should match canonical repo copy",
            file.rel_path
        );
    }

    // 2. Re-running against the same directory must refuse to overwrite.
    let err =
        guide::render(&parse_guide(&["--install-skill", skills_root.to_str().unwrap()]).unwrap())
            .unwrap_err();
    assert!(err.contains("refusing to overwrite"));

    // 3. Installing directly into a path ending in `anneal` avoids anneal/anneal nesting.
    let direct_dir = tmp.path().join("custom/anneal");
    let text_out =
        guide::render(&parse_guide(&["--install-skill", direct_dir.to_str().unwrap()]).unwrap())
            .unwrap();
    assert!(text_out.contains(&direct_dir.display().to_string()));
    assert!(direct_dir.join("SKILL.md").is_file());
    assert!(!direct_dir.join("anneal").exists());

    // 4. Preflight prevents partial writes when a second file already exists.
    let partial_root = tmp.path().join("partial");
    let existing_yaml = partial_root.join("anneal/agents/openai.yaml");
    fs::create_dir_all(existing_yaml.parent().unwrap()).unwrap();
    fs::write(&existing_yaml, "custom: keep-me\n").unwrap();

    let err =
        guide::render(&parse_guide(&["--install-skill", partial_root.to_str().unwrap()]).unwrap())
            .unwrap_err();
    assert!(err.contains("refusing to overwrite"));
    assert!(
        !partial_root.join("anneal/SKILL.md").exists(),
        "preflight must abort before creating SKILL.md"
    );
    assert_eq!(
        fs::read_to_string(&existing_yaml).unwrap(),
        "custom: keep-me\n"
    );

    // 5. Reject regular file at destination and empty path.
    let file_dest = tmp.path().join("not-a-dir");
    fs::write(&file_dest, "plain file").unwrap();
    let err =
        guide::render(&parse_guide(&["--install-skill", file_dest.to_str().unwrap()]).unwrap())
            .unwrap_err();
    assert!(err.contains("not a directory"));

    let empty_args = guide::Args {
        install_skill: Some(PathBuf::new()),
        ..Default::default()
    };
    assert!(guide::render(&empty_args).is_err());
}

#[cfg(unix)]
#[test]
fn install_skill_refuses_symlinks_and_dangling_targets() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();

    // Symlinked destination root.
    let real_dir = tmp.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let link_root = tmp.path().join("link-root");
    symlink(&real_dir, &link_root).unwrap();
    let err =
        guide::render(&parse_guide(&["--install-skill", link_root.to_str().unwrap()]).unwrap())
            .unwrap_err();
    assert!(err.contains("symlink"));
    assert!(!real_dir.join("anneal").exists());

    // Dangling symlink at SKILL.md must never be followed or overwritten.
    let dangling_root = tmp.path().join("dangling");
    let dangling_skill = dangling_root.join("anneal");
    fs::create_dir_all(&dangling_skill).unwrap();
    let escaped_target = tmp.path().join("escaped.md");
    symlink(&escaped_target, dangling_skill.join("SKILL.md")).unwrap();
    let err =
        guide::render(&parse_guide(&["--install-skill", dangling_root.to_str().unwrap()]).unwrap())
            .unwrap_err();
    assert!(err.contains("refusing to overwrite"));
    assert!(!escaped_target.exists());

    // Symlinked subdirectory (`agents`).
    let sub_root = tmp.path().join("sublink");
    let sub_skill = sub_root.join("anneal");
    fs::create_dir_all(&sub_skill).unwrap();
    let external_agents = tmp.path().join("external-agents");
    fs::create_dir(&external_agents).unwrap();
    symlink(&external_agents, sub_skill.join("agents")).unwrap();
    let err =
        guide::render(&parse_guide(&["--install-skill", sub_root.to_str().unwrap()]).unwrap())
            .unwrap_err();
    assert!(err.contains("symlink"));
    assert!(!sub_skill.join("SKILL.md").exists());
    assert!(!external_agents.join("openai.yaml").exists());
}

#[test]
fn portable_skill_satisfies_skill_creator_conventions_and_routes_valid_topics() {
    let skill_md = fs::read_to_string(repo_root().join("skills/anneal/SKILL.md")).unwrap();
    assert!(skill_md.starts_with("---\n"));
    let rest = &skill_md["---\n".len()..];
    let end = rest.find("\n---\n").expect("closing frontmatter delimiter");
    let frontmatter = &rest[..end];
    let body = &rest[end + "\n---\n".len()..];

    let mut name = None;
    let mut description = None;
    for line in frontmatter.lines() {
        let (key, val) = line.split_once(':').expect("key: value frontmatter line");
        let key = key.trim();
        let val = val.trim();
        match key {
            "name" => name = Some(val),
            "description" => description = Some(val),
            other => panic!("unexpected frontmatter key {other:?}"),
        }
    }

    let name = name.expect("frontmatter name");
    assert_eq!(name, "anneal");
    assert!(name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));

    let description = description.expect("frontmatter description");
    assert!(!description.is_empty());
    assert!(description.len() <= 1024);
    assert!(!description.contains('<') && !description.contains('>'));
    assert!(!description.contains("[TODO:"));
    assert!(!body.contains("[TODO:"));

    // Every topic mentioned in SKILL.md's routing list must be a real topic.
    for topic in guide::all_topics() {
        assert!(
            body.contains(&format!("`{}`", topic.id)),
            "SKILL.md should route to embedded topic `{}`",
            topic.id
        );
    }

    // Validate agents/openai.yaml interface constraints.
    let openai_yaml =
        fs::read_to_string(repo_root().join("skills/anneal/agents/openai.yaml")).unwrap();
    assert!(openai_yaml.contains("display_name: \"Anneal\""));
    let short_desc = openai_yaml
        .lines()
        .find_map(|l| l.trim().strip_prefix("short_description: "))
        .expect("short_description");
    assert!(short_desc.starts_with('"') && short_desc.ends_with('"'));
    let short_desc_inner = &short_desc[1..short_desc.len() - 1];
    assert!(
        (25..=64).contains(&short_desc_inner.len()),
        "short_description length {} must be 25..=64",
        short_desc_inner.len()
    );
    let default_prompt = openai_yaml
        .lines()
        .find_map(|l| l.trim().strip_prefix("default_prompt: "))
        .expect("default_prompt");
    assert!(default_prompt.contains("$anneal"));
}

#[test]
fn canonical_docs_and_skill_cover_required_safety_and_workflow_invariants() {
    let topic = |id: &str| {
        guide::all_topics()
            .iter()
            .find(|t| t.id == id)
            .unwrap()
            .content
            .to_ascii_lowercase()
    };

    let verification = topic("verification");
    assert!(verification.contains("plain `anneal verify` fails"));
    assert!(verification.contains("--with-native"));
    assert!(verification.contains("untrusted"));
    assert!(verification.contains("anneal audit"));

    let generated = topic("generated-files");
    assert!(generated.contains("authoritative inputs"));
    assert!(generated.contains("never commit reproducible generated outputs"));
    assert!(generated.contains("anneal setup"));

    let anti_patterns = topic("anti-patterns");
    assert!(anti_patterns.contains("reproducible generated outputs"));
    assert!(anti_patterns.contains("behavioral tests"));
    assert!(anti_patterns.contains("untrusted"));
    assert!(anti_patterns.contains("pending"));

    let skill = fs::read_to_string(repo_root().join("skills/anneal/SKILL.md"))
        .unwrap()
        .to_ascii_lowercase();
    assert!(skill.contains("authoritative inputs"));
    assert!(skill.contains("untrusted"));
    assert!(skill.contains("--with-native"));
    assert!(skill.contains("anneal audit"));
    assert!(skill.contains("behavioral tests"));
}

#[test]
fn cli_binary_runs_offline_in_broken_workspace_without_touching_dot_anneal() {
    use std::process::Command;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("anneal.toml"), "broken [").unwrap();
    fs::write(root.join("BUILD"), "syntax error (").unwrap();

    let run = |args: &[&str], expected_code: i32| {
        let output = Command::new(env!("CARGO_BIN_EXE_anneal"))
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(expected_code), "{output:?}");
        output
    };

    let list = run(&["guide", "--json"], 0);
    let list_json: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list_json["version"], 1);
    assert_eq!(list_json["ok"], true);
    assert_eq!(list_json["mode"], "list");

    let topic = run(&["guide", "verification", "--json"], 0);
    let topic_json: Value = serde_json::from_slice(&topic.stdout).unwrap();
    assert_eq!(topic_json["ok"], true);
    assert_eq!(topic_json["topic"]["id"], "verification");

    let search = run(&["guide", "--search", "with-native", "--json"], 0);
    let search_json: Value = serde_json::from_slice(&search.stdout).unwrap();
    assert_eq!(search_json["ok"], true);
    assert!(search_json["total_matches"].as_u64().unwrap() > 0);

    let missing = run(&["guide", "no-such-topic", "--json"], 2);
    let missing_json: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(missing_json["version"], 1);
    assert_eq!(missing_json["ok"], false);
    assert!(missing_json["error"]["message"]
        .as_str()
        .unwrap()
        .contains("unknown guide topic"));

    let skill_target = root.join("exported-skills");
    let install = run(
        &[
            "guide",
            "--install-skill",
            skill_target.to_str().unwrap(),
            "--json",
        ],
        0,
    );
    let install_json: Value = serde_json::from_slice(&install.stdout).unwrap();
    assert_eq!(install_json["ok"], true);
    assert!(skill_target.join("anneal/SKILL.md").is_file());

    // Second install refuses to overwrite and emits structured JSON error with exit code 2.
    let second = run(
        &[
            "guide",
            "--install-skill",
            skill_target.to_str().unwrap(),
            "--json",
        ],
        2,
    );
    let second_json: Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(second_json["ok"], false);
    assert!(second_json["error"]["message"]
        .as_str()
        .unwrap()
        .contains("refusing to overwrite"));

    assert!(!root.join(".anneal").exists());
}
