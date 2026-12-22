//! Offline embedded documentation guide and explicit portable agent-skill installer.
//!
//! Works without a workspace, `anneal.toml`, `BUILD` files, or cache store.

use std::borrow::Borrow;
use std::cmp::Reverse;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde_json::json;

const MAX_HUMAN_MATCHES_PER_TOPIC: usize = 5;
const SKILL_NAME: &str = "anneal";

#[derive(Clone, Debug, Default, clap::Args)]
pub struct Args {
    /// Guide topic slug (omit to list all embedded topics).
    #[arg(value_name = "TOPIC", conflicts_with_all = ["search", "install_skill"])]
    pub topic: Option<String>,
    /// Search embedded guide topics for matching lines and sections.
    #[arg(long, value_name = "QUERY", conflicts_with = "install_skill")]
    pub search: Option<String>,
    /// Install the portable Anneal agent skill into DIR without overwriting existing files.
    #[arg(long, value_name = "DIR")]
    pub install_skill: Option<PathBuf>,
    /// Emit machine-readable version 1 JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Topic {
    pub(crate) id: &'static str,
    pub(crate) title: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) aliases: &'static [&'static str],
    pub(crate) source: &'static str,
    pub(crate) content: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SkillFile {
    pub(crate) rel_path: &'static str,
    pub(crate) content: &'static str,
}

const TOPICS: &[Topic] = &[
    Topic {
        id: "adoption",
        title: "Adopting Anneal",
        summary: "Start read-only, scaffold BUILD/BUILD.anneal with init, pin toolchains, and audit hygiene.",
        aliases: &["onboard", "onboarding", "init"],
        source: "docs/guide/adoption.md",
        content: include_str!("../../../docs/guide/adoption.md"),
    },
    Topic {
        id: "development",
        title: "Daily Development Workflow",
        summary: "Query the graph, plan edits, run targeted checks/tests, and inspect outputs or diffs.",
        aliases: &["dev", "workflow"],
        source: "docs/guide/development.md",
        content: include_str!("../../../docs/guide/development.md"),
    },
    Topic {
        id: "verification",
        title: "Verification and Handoff",
        summary: "Declare required suites, verify an edit, and investigate failures or stale results.",
        aliases: &["verify", "handoff", "audit"],
        source: "docs/guide/verification.md",
        content: include_str!("../../../docs/guide/verification.md"),
    },
    Topic {
        id: "generated-files",
        title: "Generated Files, Setup, and Materialization",
        summary: "Commit authoritative inputs, route outputs via deps/data, prepare ignored copies with setup, and stage manifests.",
        aliases: &["generated", "materialize", "setup", "stage"],
        source: "docs/guide/generated-files.md",
        content: include_str!("../../../docs/guide/generated-files.md"),
    },
    Topic {
        id: "worktrees",
        title: "Multiple Worktrees, Agents, and CI",
        summary: "Share stores across parallel agents with machine_jobs, isolate untrusted PRs, and shard CI tests.",
        aliases: &["agents", "ci", "sharding"],
        source: "docs/guide/worktrees.md",
        content: include_str!("../../../docs/guide/worktrees.md"),
    },
    Topic {
        id: "performance",
        title: "Performance, Settings, and Cache Retention",
        summary: "Configure developer profiles, Cargo test reuse, proc-macro auditing, and cache garbage collection.",
        aliases: &["perf", "settings", "cache", "tuning"],
        source: "docs/guide/performance.md",
        content: include_str!("../../../docs/guide/performance.md"),
    },
    Topic {
        id: "troubleshooting",
        title: "Troubleshooting",
        summary: "Diagnose pending native checks, sandbox denials, stale copies, BUILD collisions, and wrapper mismatches.",
        aliases: &["debug", "errors", "faq"],
        source: "docs/guide/troubleshooting.md",
        content: include_str!("../../../docs/guide/troubleshooting.md"),
    },
    Topic {
        id: "language-recipes",
        title: "Language and Ecosystem Recipes",
        summary: "Idiomatic patterns for Cargo, pnpm, Python/uv, Nickel, Protobuf/gRPC, fetch, and packaging rules.",
        aliases: &[
            "recipes", "languages", "rust", "cargo", "pnpm", "python", "nickel", "protobuf",
        ],
        source: "docs/guide/language-recipes.md",
        content: include_str!("../../../docs/guide/language-recipes.md"),
    },
    Topic {
        id: "anti-patterns",
        title: "Anti-Patterns",
        summary: "Avoid committing generated outputs, shallow drift tests, untrusted host execution, and partial verdicts.",
        aliases: &["antipatterns", "pitfalls", "mistakes"],
        source: "docs/guide/anti-patterns.md",
        content: include_str!("../../../docs/guide/anti-patterns.md"),
    },
];

const SKILL_FILES: &[SkillFile] = &[
    SkillFile {
        rel_path: "SKILL.md",
        content: include_str!("../../../skills/anneal/SKILL.md"),
    },
    SkillFile {
        rel_path: "agents/openai.yaml",
        content: include_str!("../../../skills/anneal/agents/openai.yaml"),
    },
];

pub fn run(args: impl Borrow<Args>) -> Result<(), String> {
    let mut stdout = io::stdout().lock();
    run_to(args.borrow(), &mut stdout)
}

fn run_to(args: &Args, out: &mut impl Write) -> Result<(), String> {
    if let Some(dir) = args.install_skill.as_deref() {
        return install_skill(dir, args.json, out);
    }
    if let Some(query) = args.search.as_deref() {
        return search_topics(query, args.json, out);
    }
    if let Some(topic_name) = args.topic.as_deref() {
        return show_topic(topic_name, args.json, out);
    }
    list_topics(args.json, out)
}

fn list_topics(json_mode: bool, out: &mut impl Write) -> Result<(), String> {
    if json_mode {
        let topics: Vec<_> = TOPICS
            .iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "title": t.title,
                    "summary": t.summary,
                    "aliases": t.aliases,
                    "source": t.source,
                })
            })
            .collect();
        let skill_files: Vec<_> = SKILL_FILES.iter().map(|f| f.rel_path).collect();
        write_json(
            out,
            &json!({
                "version": 1,
                "ok": true,
                "mode": "list",
                "topics": topics,
                "skill": {
                    "name": SKILL_NAME,
                    "files": skill_files,
                },
            }),
        )
    } else {
        writeln_err(out, "Anneal offline guide\n")?;
        let width = TOPICS.iter().map(|t| t.id.len()).max().unwrap_or(0);
        for topic in TOPICS {
            writeln_err(
                out,
                &format!("  {:<width$}  {}", topic.id, topic.summary, width = width),
            )?;
        }
        writeln_err(
            out,
            concat!(
                "\nUsage:\n",
                "  anneal guide <topic>                Read a guide topic\n",
                "  anneal guide --search <query>       Search across all topics\n",
                "  anneal guide --install-skill <dir>  Install portable agent skill (never overwrites)\n",
                "  anneal rules [<kind>] [--examples]  Inspect live BUILD rule schemas"
            ),
        )
    }
}

fn show_topic(raw: &str, json_mode: bool, out: &mut impl Write) -> Result<(), String> {
    let topic = resolve_topic(raw).ok_or_else(|| {
        let available = TOPICS
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "unknown guide topic {raw:?}. Available topics: {available}. Run 'anneal guide' to list topics or 'anneal guide --search {raw}' to search."
        )
    })?;

    if json_mode {
        let headings = extract_headings(topic.content);
        write_json(
            out,
            &json!({
                "version": 1,
                "ok": true,
                "mode": "topic",
                "topic": {
                    "id": topic.id,
                    "title": topic.title,
                    "summary": topic.summary,
                    "aliases": topic.aliases,
                    "source": topic.source,
                    "headings": headings,
                    "content": topic.content,
                },
            }),
        )
    } else {
        out.write_all(topic.content.as_bytes())
            .map_err(|e| format!("writing guide output: {e}"))?;
        if !topic.content.ends_with('\n') {
            writeln_err(out, "")?;
        }
        Ok(())
    }
}

struct SearchHit {
    line: usize,
    section: String,
    snippet: String,
    score: u8,
}

struct TopicHits {
    topic: &'static Topic,
    topic_index: usize,
    best_score: u8,
    hits: Vec<SearchHit>,
}

fn search_topics(raw_query: &str, json_mode: bool, out: &mut impl Write) -> Result<(), String> {
    let query = raw_query.trim();
    if query.is_empty() {
        return Err("search query must not be empty".to_owned());
    }
    let phrase = query.to_ascii_lowercase();
    let terms: Vec<&str> = phrase.split_whitespace().collect();

    let mut results = Vec::new();
    for (topic_index, topic) in TOPICS.iter().enumerate() {
        let mut hits = collect_topic_hits(topic, &phrase, &terms);
        if hits.is_empty() {
            continue;
        }
        hits.sort_by_key(|h| (Reverse(h.score), h.line));
        let best_score = hits.iter().map(|h| h.score).max().unwrap_or(0);
        results.push(TopicHits {
            topic,
            topic_index,
            best_score,
            hits,
        });
    }

    results.sort_by_key(|r| (Reverse(r.best_score), Reverse(r.hits.len()), r.topic_index));
    let total_matches: usize = results.iter().map(|r| r.hits.len()).sum();

    if json_mode {
        let topics_json: Vec<_> = results
            .iter()
            .map(|r| {
                let matches: Vec<_> = r
                    .hits
                    .iter()
                    .map(|h| {
                        json!({
                            "line": h.line,
                            "section": h.section,
                            "snippet": h.snippet,
                        })
                    })
                    .collect();
                json!({
                    "id": r.topic.id,
                    "title": r.topic.title,
                    "summary": r.topic.summary,
                    "source": r.topic.source,
                    "match_count": r.hits.len(),
                    "matches": matches,
                })
            })
            .collect();
        return write_json(
            out,
            &json!({
                "version": 1,
                "ok": true,
                "mode": "search",
                "query": query,
                "total_matches": total_matches,
                "topics": topics_json,
            }),
        );
    }

    if results.is_empty() {
        return writeln_err(
            out,
            &format!("No guide matches for {query:?}. Run 'anneal guide' to list all topics."),
        );
    }

    writeln_err(
        out,
        &format!(
            "Matches for {query:?} ({total_matches} {} across {} {}):",
            if total_matches == 1 {
                "match"
            } else {
                "matches"
            },
            results.len(),
            if results.len() == 1 {
                "topic"
            } else {
                "topics"
            },
        ),
    )?;
    for group in &results {
        writeln_err(
            out,
            &format!("\n{} — {}", group.topic.id, group.topic.title),
        )?;
        for hit in group.hits.iter().take(MAX_HUMAN_MATCHES_PER_TOPIC) {
            writeln_err(
                out,
                &format!("  L{} [{}]: {}", hit.line, hit.section, hit.snippet),
            )?;
        }
        if group.hits.len() > MAX_HUMAN_MATCHES_PER_TOPIC {
            let remaining = group.hits.len() - MAX_HUMAN_MATCHES_PER_TOPIC;
            writeln_err(
                out,
                &format!(
                    "  ... {remaining} more {} (run 'anneal guide {}' for the full topic)",
                    if remaining == 1 { "match" } else { "matches" },
                    group.topic.id,
                ),
            )?;
        }
    }
    writeln_err(out, "\nRun 'anneal guide <topic>' to read a full topic.")
}

fn collect_topic_hits(topic: &Topic, phrase: &str, terms: &[&str]) -> Vec<SearchHit> {
    let mut hits = Vec::new();
    let mut current_section = topic.title.to_owned();
    let mut fence: Option<(char, usize)> = None;

    for (idx, line) in topic.content.lines().enumerate() {
        let trimmed = line.trim();
        update_code_fence(trimmed, &mut fence);
        if fence.is_none() {
            if let Some(heading) = parse_heading(trimmed) {
                current_section = heading.to_owned();
            }
        }
        if trimmed.is_empty() {
            continue;
        }

        let lower_line = trimmed.to_ascii_lowercase();
        let score = if lower_line.contains(phrase) {
            3
        } else if terms.len() > 1 && terms.iter().all(|term| lower_line.contains(term)) {
            2
        } else if terms.len() > 1 && terms.iter().any(|term| lower_line.contains(term)) {
            let combined = format!(
                "{} {} {}",
                topic.id,
                current_section.to_ascii_lowercase(),
                lower_line
            );
            if terms.iter().all(|term| combined.contains(term)) {
                1
            } else {
                0
            }
        } else {
            0
        };

        if score > 0 {
            hits.push(SearchHit {
                line: idx + 1,
                section: current_section.clone(),
                snippet: trimmed.to_owned(),
                score,
            });
        }
    }

    if hits.is_empty() {
        let meta = format!(
            "{} {} {} {}",
            topic.id,
            topic.title.to_ascii_lowercase(),
            topic.summary.to_ascii_lowercase(),
            topic.aliases.join(" "),
        );
        if meta.contains(phrase) || terms.iter().all(|term| meta.contains(term)) {
            hits.push(SearchHit {
                line: 1,
                section: topic.title.to_owned(),
                snippet: topic.summary.to_owned(),
                score: 2,
            });
        }
    }

    hits
}

fn install_skill(dir: &Path, json_mode: bool, out: &mut impl Write) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Err("--install-skill requires a non-empty directory path".to_owned());
    }

    check_dir_slot(dir, "skill destination")?;
    let skill_dir = if dir.file_name() == Some(OsStr::new(SKILL_NAME)) {
        dir.to_path_buf()
    } else {
        dir.join(SKILL_NAME)
    };
    if skill_dir != dir {
        check_dir_slot(&skill_dir, "skill directory")?;
    }

    // Preflight every subdirectory and destination file before mutating the filesystem
    // so an existing file or symlink never leaves a partial installation behind.
    let mut destinations = Vec::with_capacity(SKILL_FILES.len());
    for file in SKILL_FILES {
        let rel = Path::new(file.rel_path);
        if let Some(parent) = rel.parent() {
            let mut cursor = skill_dir.clone();
            for component in parent.components() {
                cursor.push(component.as_os_str());
                check_dir_slot(&cursor, "skill subdirectory")?;
            }
        }
        let dest = skill_dir.join(rel);
        match fs::symlink_metadata(&dest) {
            Ok(_) => {
                return Err(format!(
                    "refusing to overwrite existing path {}; remove or move it before installing",
                    dest.display()
                ));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!("checking {}: {err}", dest.display()));
            }
        }
        destinations.push((dest, file.content));
    }

    fs::create_dir_all(&skill_dir)
        .map_err(|e| format!("creating skill directory {}: {e}", skill_dir.display()))?;

    let mut written = Vec::with_capacity(destinations.len());
    for (dest, content) in destinations {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("creating directory {}: {e}", parent.display()))?;
        }
        let mut handle = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(|e| {
                if e.kind() == ErrorKind::AlreadyExists {
                    format!(
                        "refusing to overwrite existing path {}; remove or move it before installing",
                        dest.display()
                    )
                } else {
                    format!("creating {}: {e}", dest.display())
                }
            })?;
        handle
            .write_all(content.as_bytes())
            .map_err(|e| format!("writing {}: {e}", dest.display()))?;
        written.push(dest);
    }

    if json_mode {
        let files: Vec<String> = written.iter().map(|p| p.display().to_string()).collect();
        write_json(
            out,
            &json!({
                "version": 1,
                "ok": true,
                "mode": "install_skill",
                "skill": SKILL_NAME,
                "directory": skill_dir.display().to_string(),
                "files": files,
            }),
        )
    } else {
        writeln_err(
            out,
            &format!("Installed Anneal skill to {}:", skill_dir.display()),
        )?;
        for path in &written {
            writeln_err(out, &format!("  {}", path.display()))?;
        }
        Ok(())
    }
}

fn check_dir_slot(path: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to install skill through symlink {label} {}",
                    path.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "{label} {} already exists and is not a directory",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("checking {label} {}: {err}", path.display())),
    }
}

fn resolve_topic(raw: &str) -> Option<&'static Topic> {
    let normalized = normalize_slug(raw);
    if normalized.is_empty() {
        return None;
    }
    TOPICS
        .iter()
        .find(|t| t.id == normalized || t.aliases.iter().any(|alias| *alias == normalized))
}

fn normalize_slug(raw: &str) -> String {
    raw.split(|c: char| c.is_whitespace() || c == '_' || c == '-')
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join("-")
}

fn extract_headings(markdown: &str) -> Vec<String> {
    let mut headings = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for line in markdown.lines() {
        let trimmed = line.trim();
        update_code_fence(trimmed, &mut fence);
        if fence.is_none() {
            if let Some(heading) = parse_heading(trimmed) {
                headings.push(heading.to_owned());
            }
        }
    }
    headings
}

fn update_code_fence(trimmed: &str, fence: &mut Option<(char, usize)>) {
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return;
    };
    if first != '`' && first != '~' {
        return;
    }
    let count = 1 + chars.take_while(|&c| c == first).count();
    if count < 3 {
        return;
    }
    match *fence {
        None => *fence = Some((first, count)),
        Some((open_char, open_len)) => {
            let rest = trimmed[count..].trim();
            if first == open_char && count >= open_len && rest.is_empty() {
                *fence = None;
            }
        }
    }
}

fn parse_heading(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=3).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
        let text = trimmed[hashes + 1..].trim();
        if !text.is_empty() {
            return Some(text);
        }
    }
    None
}

fn write_json(out: &mut impl Write, value: &serde_json::Value) -> Result<(), String> {
    writeln_err(out, &value.to_string())
}

fn writeln_err(out: &mut impl Write, line: &str) -> Result<(), String> {
    writeln!(out, "{line}").map_err(|e| format!("writing guide output: {e}"))
}

#[cfg(test)]
pub(crate) fn render(args: &Args) -> Result<String, String> {
    let mut buf = Vec::new();
    run_to(args, &mut buf)?;
    String::from_utf8(buf).map_err(|e| format!("guide output was not valid UTF-8: {e}"))
}

#[cfg(test)]
pub(crate) fn all_topics() -> &'static [Topic] {
    TOPICS
}

#[cfg(test)]
pub(crate) fn embedded_skill_files() -> &'static [SkillFile] {
    SKILL_FILES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_helpers_and_topic_resolution_work() {
        assert!(!all_topics().is_empty());
        assert!(!embedded_skill_files().is_empty());
        assert_eq!(
            resolve_topic("recipes").map(|t| t.id),
            Some("language-recipes")
        );
        assert_eq!(
            resolve_topic("Generated_Files").map(|t| t.id),
            Some("generated-files")
        );
        let out = render(&Args::default()).unwrap();
        assert!(out.contains("adoption"));
        assert!(out.contains("anti-patterns"));
    }
}
