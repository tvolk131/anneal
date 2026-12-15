//! Historical test-file coverage for native suggestions. Aggregate coverage
//! cannot identify a test. Never infer a test name from a source basename here.
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 64 << 20;
const MAX_PAIRS: usize = 64;

#[derive(Clone, Copy)]
pub(super) enum Format {
    Pytest,
    Lcov,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Coverage {
    pub report: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub matches: Vec<Link>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Link {
    pub source: String,
    pub test: String,
    pub lines: usize,
}

impl Coverage {
    // A partial mapping is still useful to show, but don't turn it into
    // a command that silently drops files from a multi-file change.
    pub fn targets(
        &self,
        changed: &[PathBuf],
        edited: &BTreeSet<String>,
        limit: usize,
    ) -> Option<Vec<String>> {
        for path in changed {
            let rel = path.to_str()?;
            if rel != self.report
                && !edited.contains(rel)
                && !self.matches.iter().any(|m| rel == m.source)
            {
                return None;
            }
        }
        let mut tests = edited.clone();
        tests.extend(self.matches.iter().map(|m| m.test.clone()));
        (tests.len() <= limit).then(|| tests.into_iter().collect())
    }
}

pub(super) fn find(
    dir: &Path,
    changed: &[PathBuf],
    line: Option<u32>,
    format: Format,
    valid_test: impl Fn(&str) -> bool,
) -> Option<Coverage> {
    if changed.is_empty() || changed.len() > MAX_PAIRS {
        return None;
    }
    let report = match format {
        Format::Pytest => "coverage.json",
        Format::Lcov => "coverage/lcov.info",
    };
    let sources: BTreeSet<_> = changed
        .iter()
        .filter_map(|p| p.to_str())
        .filter(|s| !s.chars().any(char::is_control) && *s != report)
        .collect();
    if sources.is_empty() {
        return None;
    }
    let path = dir.join(report);
    if !path.parent()?.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    let mut data = String::with_capacity(meta.len() as usize);
    fs::File::open(path)
        .ok()?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut data)
        .ok()?;
    if data.len() as u64 > MAX_BYTES {
        return None;
    }
    let mut hits = Hits {
        sources,
        line,
        pairs: BTreeMap::new(),
    };
    match format {
        Format::Pytest => hits.contexts(&data)?,
        Format::Lcov => hits.lcov(&data)?,
    }
    let mut matches = Vec::new();
    for ((source, test), lines) in hits.pairs {
        // A moved or unsupported test makes the old mapping unreliable.
        if !valid_test(test) {
            return None;
        }
        matches.push(Link {
            source: source.into(),
            test: test.into(),
            lines: lines.len(),
        });
    }
    (!matches.is_empty()).then_some(Coverage {
        report,
        line,
        matches,
    })
}

struct Hits<'a> {
    sources: BTreeSet<&'a str>,
    line: Option<u32>,
    pairs: BTreeMap<(&'a str, &'a str), BTreeSet<u32>>,
}

impl<'a> Hits<'a> {
    fn record(&mut self, source: &'a str, test: &'a str, number: u32) -> Option<()> {
        if number == 0 || self.line.is_some_and(|n| n != number) {
            return Some(());
        }
        // Paths become filter arguments. Accept only literal, portable paths.
        if test.len() > 1024
            || test.starts_with('@')
            || test.split('/').any(|part| {
                part.is_empty()
                    || part.starts_with(['-', '.'])
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b))
            })
        {
            return None;
        }
        let lines = self.pairs.entry((source, test)).or_default();
        lines.insert(number);
        (lines.len() <= 65536 && self.pairs.len() <= MAX_PAIRS).then_some(())
    }

    fn contexts(&mut self, data: &'a str) -> Option<()> {
        // coverage.py repeats contexts in function and class summaries.
        // Borrow the original bytes and decode only requested file contexts.
        #[derive(Deserialize)]
        struct Report<'a> {
            #[serde(borrow)]
            files: BTreeMap<&'a str, &'a RawValue>,
        }
        #[derive(Deserialize)]
        struct File<'a> {
            #[serde(borrow)]
            contexts: BTreeMap<u32, &'a RawValue>,
        }
        let report: Report = serde_json::from_str(data).ok()?;
        for (source, file) in report.files {
            if !self.sources.contains(source) {
                continue;
            }
            let file: File = serde_json::from_str(file.get()).ok()?;
            for (number, row) in file.contexts {
                if self.line.is_some_and(|n| n != number) {
                    continue;
                }
                // Parameter IDs can contain JSON escapes. Only the path before
                // the first pytest node separator is used to select a file.
                if row.get().len() > 1 << 20 {
                    return None;
                }
                let contexts: Vec<&RawValue> = serde_json::from_str(row.get()).ok()?;
                for ctx in contexts {
                    let name = ctx.get().strip_prefix('"')?.strip_suffix('"')?;
                    if let Some((test, _)) = name.split_once("::").filter(|(_, id)| !id.is_empty())
                    {
                        self.record(source, test, number)?;
                    }
                }
            }
        }
        Some(())
    }

    fn lcov(&mut self, data: &'a str) -> Option<()> {
        let (mut test, mut source) = (None, None);
        for row in data.lines() {
            if let Some(name) = row.strip_prefix("TN:") {
                if source.is_some() {
                    return None;
                }
                test = (!name.is_empty()).then_some(name);
            } else if let Some(file) = row.strip_prefix("SF:") {
                if source.replace(file).is_some() {
                    return None;
                }
            } else if row == "end_of_record" {
                source.take()?;
                test = None;
            } else if let (Some(test), Some(file), Some(entry)) =
                (test, source, row.strip_prefix("DA:"))
            {
                if self.sources.contains(file) {
                    let mut cols = entry.split(',');
                    let number = cols.next()?.parse().ok()?;
                    if cols.next()?.parse::<u64>().ok()? > 0 {
                        self.record(file, test, number)?;
                    }
                }
            }
        }
        source.is_none().then_some(())
    }
}
