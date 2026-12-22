//! Historical test-file coverage for native suggestions. Aggregate coverage
//! cannot identify a test. Never infer a test name from a source basename here.
use serde::{de, Serialize};
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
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
        if let Some(lines) = self.pairs.get_mut(&(source, test)) {
            lines.insert(number);
            return (lines.len() <= 65536).then_some(());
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
        if self.pairs.len() >= MAX_PAIRS {
            return None;
        }
        let mut lines = BTreeSet::new();
        lines.insert(number);
        self.pairs.insert((source, test), lines);
        Some(())
    }

    fn contexts(&mut self, data: &'a str) -> Option<()> {
        // coverage.py repeats contexts in function and class summaries.
        // Stream `files` and `contexts` in place so untouched files and
        // non-matching lines are skipped without building intermediate maps.
        struct ContextsSeed<'b, 'a> {
            hits: &'b mut Hits<'a>,
            source: &'a str,
        }
        impl<'de: 'a, 'a> de::DeserializeSeed<'de> for ContextsSeed<'_, 'a> {
            type Value = ();
            fn deserialize<D: de::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<(), D::Error> {
                deserializer.deserialize_map(self)
            }
        }
        impl<'de: 'a, 'a> de::Visitor<'de> for ContextsSeed<'_, 'a> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of line numbers to context arrays")
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                while let Some(key) = map.next_key::<&'de str>()? {
                    let number: u32 = key.parse().map_err(de::Error::custom)?;
                    if self.hits.line.is_some_and(|n| n != number) {
                        let _ = map.next_value::<de::IgnoredAny>()?;
                        continue;
                    }
                    let row = map.next_value::<&'de RawValue>()?;
                    // Parameter IDs can contain JSON escapes. Only the path before
                    // the first pytest node separator is used to select a file.
                    if row.get().len() > 1 << 20 {
                        return Err(de::Error::custom("context row too large"));
                    }
                    let contexts: Vec<&'de RawValue> =
                        serde_json::from_str(row.get()).map_err(de::Error::custom)?;
                    for ctx in contexts {
                        let name = ctx
                            .get()
                            .strip_prefix('"')
                            .and_then(|s| s.strip_suffix('"'))
                            .ok_or_else(|| de::Error::custom("expected string context"))?;
                        if let Some((test, _)) =
                            name.split_once("::").filter(|(_, id)| !id.is_empty())
                        {
                            self.hits
                                .record(self.source, test, number)
                                .ok_or_else(|| de::Error::custom("invalid coverage record"))?;
                        }
                    }
                }
                Ok(())
            }
        }

        struct FileSeed<'b, 'a> {
            hits: &'b mut Hits<'a>,
            source: &'a str,
        }
        impl<'de: 'a, 'a> de::DeserializeSeed<'de> for FileSeed<'_, 'a> {
            type Value = ();
            fn deserialize<D: de::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<(), D::Error> {
                deserializer.deserialize_map(self)
            }
        }
        impl<'de: 'a, 'a> de::Visitor<'de> for FileSeed<'_, 'a> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a coverage.json file entry")
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                let mut seen_contexts = false;
                while let Some(key) = map.next_key::<&'de str>()? {
                    if key == "contexts" {
                        seen_contexts = true;
                        map.next_value_seed(ContextsSeed {
                            hits: self.hits,
                            source: self.source,
                        })?;
                    } else {
                        let _ = map.next_value::<de::IgnoredAny>()?;
                    }
                }
                if !seen_contexts {
                    return Err(de::Error::missing_field("contexts"));
                }
                Ok(())
            }
        }

        struct FilesSeed<'b, 'a>(&'b mut Hits<'a>);
        impl<'de: 'a, 'a> de::DeserializeSeed<'de> for FilesSeed<'_, 'a> {
            type Value = ();
            fn deserialize<D: de::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<(), D::Error> {
                deserializer.deserialize_map(self)
            }
        }
        impl<'de: 'a, 'a> de::Visitor<'de> for FilesSeed<'_, 'a> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of files")
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                while let Some(source) = map.next_key::<&'de str>()? {
                    if self.0.sources.contains(source) {
                        map.next_value_seed(FileSeed {
                            hits: self.0,
                            source,
                        })?;
                    } else {
                        let _ = map.next_value::<de::IgnoredAny>()?;
                    }
                }
                Ok(())
            }
        }

        struct ReportSeed<'b, 'a>(&'b mut Hits<'a>);
        impl<'de: 'a, 'a> de::DeserializeSeed<'de> for ReportSeed<'_, 'a> {
            type Value = ();
            fn deserialize<D: de::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<(), D::Error> {
                deserializer.deserialize_map(self)
            }
        }
        impl<'de: 'a, 'a> de::Visitor<'de> for ReportSeed<'_, 'a> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a coverage.json report")
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                let mut seen_files = false;
                while let Some(key) = map.next_key::<&'de str>()? {
                    if key == "files" {
                        seen_files = true;
                        map.next_value_seed(FilesSeed(self.0))?;
                    } else {
                        let _ = map.next_value::<de::IgnoredAny>()?;
                    }
                }
                if !seen_files {
                    return Err(de::Error::missing_field("files"));
                }
                Ok(())
            }
        }

        let mut de = serde_json::Deserializer::from_str(data);
        de::DeserializeSeed::deserialize(ReportSeed(self), &mut de).ok()?;
        de.end().ok()
    }

    fn lcov(&mut self, data: &'a str) -> Option<()> {
        let (mut test, mut source, mut wanted) = (None, None, false);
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
                wanted = self.sources.contains(file);
            } else if row == "end_of_record" {
                source.take()?;
                test = None;
                wanted = false;
            } else if wanted {
                if let (Some(test), Some(file), Some(entry)) =
                    (test, source, row.strip_prefix("DA:"))
                {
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
