//! Deterministic test action sharding (`anneal test --shard I/N [--timings FILE]`).
//!
//! Sharding is a pure function of the selected test action names, the 1-based
//! `I/N` shard specification, and an optional explicit timings JSON file. It
//! never reads per-workspace local history so every shard runner makes the
//! exact same assignment.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};

/// Maximum accepted size for a `--timings` JSON file (16 MiB).
const MAX_TIMINGS_BYTES: u64 = 16 * 1024 * 1024;

/// Select the subset of test action `names` belonging to shard `specification` (`I/N`).
///
/// - `specification` is 1-based (`1 <= I <= N`, `N >= 1`).
/// - `names` must not contain duplicates; assignment is invariant to input order.
/// - When `timings` is provided, it must be a JSON object mapping action names to
///   positive integer milliseconds. Tests missing from the map receive the median
///   of the matched tests' durations, or unit weight (`1`) if none match.
/// - Without `timings`, every test has unit weight (`1`), distributing tests evenly.
/// - Assignment uses deterministic LPT (longest processing time first) greedy
///   binning, breaking weight ties by action name ascending and shard load ties
///   by lowest shard index.
pub fn select(
    names: &[String],
    specification: &str,
    timings: Option<&Path>,
) -> Result<BTreeSet<String>, String> {
    let (index, total) = parse_spec(specification)?;

    let mut unique = BTreeSet::new();
    for name in names {
        if !unique.insert(name.as_str()) {
            return Err(format!("duplicate test action name {name:?}"));
        }
    }

    let timings_map = match timings {
        Some(path) => Some(load_timings(path)?),
        None => None,
    };

    if unique.is_empty() {
        return Ok(BTreeSet::new());
    }

    let mut weighted: Vec<(&str, u64)> = match &timings_map {
        Some(map) => {
            let mut known: Vec<u64> = unique
                .iter()
                .filter_map(|&name| map.get(name).copied())
                .collect();
            let fallback = median_or_unit(&mut known);
            unique
                .iter()
                .map(|&name| (name, map.get(name).copied().unwrap_or(fallback)))
                .collect()
        }
        None => unique.iter().map(|&name| (name, 1)).collect(),
    };

    // Strict total order: largest weight first, then action name ascending.
    weighted.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    // When `total >= weighted.len()`, every weight is positive so LPT assigns
    // item `k` (0-based) to shard `k + 1` and leaves shards above
    // `weighted.len()` empty. Handling this directly avoids O(total) memory
    // allocation on very large shard counts.
    if total >= weighted.len() as u64 {
        let mut selected = BTreeSet::new();
        if let Some((name, _)) = index
            .checked_sub(1)
            .and_then(|pos| usize::try_from(pos).ok())
            .and_then(|pos| weighted.get(pos))
        {
            selected.insert((*name).to_owned());
        }
        return Ok(selected);
    }

    // `1 <= index <= total < weighted.len() <= usize::MAX`.
    let shard_count = total as usize;
    let target_shard = (index - 1) as usize;

    // Min-heap of `(accumulated_load, zero_based_shard_index)`.
    let mut heap: BinaryHeap<Reverse<(u128, usize)>> =
        (0..shard_count).map(|s| Reverse((0u128, s))).collect();

    let mut selected = BTreeSet::new();
    for (name, weight) in weighted {
        let Reverse((load, shard_idx)) = heap.pop().expect("shard count is at least 1");
        if shard_idx == target_shard {
            selected.insert(name.to_owned());
        }
        heap.push(Reverse((
            load.saturating_add(u128::from(weight)),
            shard_idx,
        )));
    }

    Ok(selected)
}

pub(crate) fn parse_spec(specification: &str) -> Result<(u64, u64), String> {
    let Some((index_str, total_str)) = specification.split_once('/') else {
        return Err(format!(
            "invalid shard specification {specification:?}: expected I/N (1-based, e.g. 1/4)"
        ));
    };
    let index = parse_positive_u64(index_str, specification, "shard index")?;
    let total = parse_positive_u64(total_str, specification, "shard count")?;
    if index > total {
        return Err(format!(
            "invalid shard specification {specification:?}: shard index {index} exceeds shard count {total}"
        ));
    }
    Ok((index, total))
}

fn parse_positive_u64(part: &str, specification: &str, label: &str) -> Result<u64, String> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "invalid shard specification {specification:?}: {label} must be a positive integer"
        ));
    }
    let value = part.parse::<u64>().map_err(|_| {
        format!("invalid shard specification {specification:?}: {label} {part:?} overflows u64")
    })?;
    if value == 0 {
        return Err(format!(
            "invalid shard specification {specification:?}: {label} must be at least 1"
        ));
    }
    Ok(value)
}

fn median_or_unit(known: &mut [u64]) -> u64 {
    if known.is_empty() {
        return 1;
    }
    known.sort_unstable();
    let mid = known.len() / 2;
    if known.len() % 2 == 1 {
        known[mid]
    } else {
        let low = known[mid - 1];
        let high = known[mid];
        low + (high - low) / 2
    }
}

struct TimingsMap(BTreeMap<String, u64>);

impl<'de> Deserialize<'de> for TimingsMap {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TimingsVisitor;

        impl<'de> Visitor<'de> for TimingsVisitor {
            type Value = TimingsMap;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a JSON object mapping action names to positive integer milliseconds",
                )
            }

            fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut map = BTreeMap::new();
                while let Some((key, value)) = access.next_entry::<String, u64>()? {
                    if value == 0 {
                        return Err(de::Error::custom(format!(
                            "timing for {key:?} must be a positive integer (got 0)"
                        )));
                    }
                    if map.insert(key.clone(), value).is_some() {
                        return Err(de::Error::custom(format!(
                            "duplicate timing entry for {key:?}"
                        )));
                    }
                }
                Ok(TimingsMap(map))
            }
        }

        deserializer.deserialize_map(TimingsVisitor)
    }
}

fn load_timings(path: &Path) -> Result<BTreeMap<String, u64>, String> {
    let file =
        File::open(path).map_err(|e| format!("opening timings file `{}`: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("inspecting timings file `{}`: {e}", path.display()))?;
    if meta.is_dir() {
        return Err(format!(
            "reading timings file `{}`: path is a directory",
            path.display()
        ));
    }
    if meta.is_file() && meta.len() > MAX_TIMINGS_BYTES {
        return Err(format!(
            "timings file `{}` is too large ({} bytes, maximum is {MAX_TIMINGS_BYTES} bytes)",
            path.display(),
            meta.len()
        ));
    }
    let mut buf = Vec::new();
    file.take(MAX_TIMINGS_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("reading timings file `{}`: {e}", path.display()))?;
    if (buf.len() as u64) > MAX_TIMINGS_BYTES {
        return Err(format!(
            "timings file `{}` exceeds maximum size of {MAX_TIMINGS_BYTES} bytes",
            path.display()
        ));
    }
    let parsed: TimingsMap = serde_json::from_slice(&buf)
        .map_err(|e| format!("parsing timings file `{}`: {e}", path.display()))?;
    Ok(parsed.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir};

    fn names(slice: &[&str]) -> Vec<String> {
        slice.iter().map(|s| (*s).to_owned()).collect()
    }

    fn write_temp_json(content: &str) -> NamedTempFile {
        let mut f = NamedTempFile::new().expect("create temp timings file");
        f.write_all(content.as_bytes()).expect("write timings");
        f.flush().expect("flush timings");
        f
    }

    #[test]
    fn coverage_disjoint_and_even_without_timings() {
        for count in 0..=17 {
            let all: Vec<String> = (0..count).map(|i| format!("test //pkg:t{i:02}")).collect();
            let expected: BTreeSet<String> = all.iter().cloned().collect();
            for total in 1..=6 {
                let mut union = BTreeSet::new();
                let mut sizes = Vec::new();
                for idx in 1..=total {
                    let spec = format!("{idx}/{total}");
                    let got = select(&all, &spec, None).expect("valid shard");
                    sizes.push(got.len());
                    for item in got {
                        assert!(
                            union.insert(item.clone()),
                            "duplicate assignment of {item} for count={count}, spec={spec}"
                        );
                    }
                }
                assert_eq!(
                    union, expected,
                    "incomplete coverage for count={count}, total={total}"
                );
                let min = *sizes.iter().min().unwrap();
                let max = *sizes.iter().max().unwrap();
                assert!(
                    max - min <= 1,
                    "uneven distribution without timings for count={count}, total={total}: {sizes:?}"
                );
            }
        }
    }

    #[test]
    fn coverage_and_disjoint_with_timings() {
        let all = names(&["a", "b", "c", "d", "e", "f", "unknown_1", "unknown_2"]);
        let file = write_temp_json(
            r#"{
                "a": 5000,
                "b": 3000,
                "c": 1500,
                "d": 900,
                "e": 400,
                "f": 100,
                "unrelated_extra": 99999
            }"#,
        );
        let expected: BTreeSet<String> = all.iter().cloned().collect();
        for total in [1, 2, 3, 4, 8, 12] {
            let mut union = BTreeSet::new();
            for idx in 1..=total {
                let got = select(&all, &format!("{idx}/{total}"), Some(file.path()))
                    .expect("valid shard");
                for item in got {
                    assert!(
                        union.insert(item),
                        "overlap across shards for total={total}"
                    );
                }
            }
            assert_eq!(union, expected);
        }
    }

    #[test]
    fn order_invariance_with_and_without_timings() {
        let ordered = names(&["alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta"]);
        let reversed: Vec<String> = ordered.iter().rev().cloned().collect();
        let interleaved = names(&["delta", "alpha", "zeta", "beta", "eta", "gamma", "epsilon"]);
        let file = write_temp_json(
            r#"{
                "alpha": 1000,
                "beta": 500,
                "gamma": 500,
                "delta": 250,
                "epsilon": 250
            }"#,
        );

        for timings in [None, Some(file.path())] {
            for total in 1..=5 {
                for idx in 1..=total {
                    let spec = format!("{idx}/{total}");
                    let a = select(&ordered, &spec, timings).unwrap();
                    let b = select(&reversed, &spec, timings).unwrap();
                    let c = select(&interleaved, &spec, timings).unwrap();
                    assert_eq!(a, b, "reversed order changed shard {spec}");
                    assert_eq!(a, c, "interleaved order changed shard {spec}");
                }
            }
        }
    }

    #[test]
    fn lpt_load_balance_improves_makespan() {
        let all = names(&["t1", "t2", "t3", "t4", "t5", "t6"]);
        // LPT order: t1(1000), t2(900), t3(500), t4(400), t5(400), t6(300)
        // 3 shards:
        //   t1(1000) -> s1(1000)
        //   t2(900)  -> s2(900)
        //   t3(500)  -> s3(500)
        //   t4(400)  -> s3(900)
        //   t5(400)  -> s2(1300)
        //   t6(300)  -> s3(1200)
        // Loads: s1=1000, s2=1300, s3=1200 (makespan 1300 vs 3500 total; ideal ~1167).
        let file = write_temp_json(
            r#"{"t1": 1000, "t2": 900, "t3": 500, "t4": 400, "t5": 400, "t6": 300}"#,
        );
        let s1 = select(&all, "1/3", Some(file.path())).unwrap();
        let s2 = select(&all, "2/3", Some(file.path())).unwrap();
        let s3 = select(&all, "3/3", Some(file.path())).unwrap();

        assert_eq!(s1, BTreeSet::from(["t1".to_owned()]));
        assert_eq!(s2, BTreeSet::from(["t2".to_owned(), "t5".to_owned()]));
        assert_eq!(
            s3,
            BTreeSet::from(["t3".to_owned(), "t4".to_owned(), "t6".to_owned()])
        );
    }

    #[test]
    fn unknown_tests_use_median_or_unit() {
        // Known selected durations: [200, 600, 600, 1000] -> median = 600.
        // With median 600: order is a(1000), b(600), c(600), u(600), d(200).
        //   a(1000)->s1(1000), b(600)->s2(600), c(600)->s2(1200),
        //   u(600)->s1(1600), d(200)->s2(1400).
        // If `u` had used unit weight 1 instead, `d` would go to s1 and `u` to s1 too.
        let all = names(&["a", "b", "c", "d", "u"]);
        let file = write_temp_json(r#"{"a": 1000, "b": 600, "c": 600, "d": 200}"#);
        let s1 = select(&all, "1/2", Some(file.path())).unwrap();
        let s2 = select(&all, "2/2", Some(file.path())).unwrap();
        assert_eq!(s1, BTreeSet::from(["a".to_owned(), "u".to_owned()]));
        assert_eq!(
            s2,
            BTreeSet::from(["b".to_owned(), "c".to_owned(), "d".to_owned()])
        );

        // Empty timings map or no matching names falls back to unit weight (even split).
        let empty = write_temp_json("{}");
        let disjoint = write_temp_json(r#"{"other": 9000}"#);
        let five = names(&["a", "b", "c", "d", "e"]);
        for path in [empty.path(), disjoint.path()] {
            let p1 = select(&five, "1/2", Some(path)).unwrap();
            let p2 = select(&five, "2/2", Some(path)).unwrap();
            assert_eq!(p1.len(), 3);
            assert_eq!(p2.len(), 2);
            assert_eq!(p1, select(&five, "1/2", None).unwrap());
            assert_eq!(p2, select(&five, "2/2", None).unwrap());
        }
    }

    #[test]
    fn malicious_numbers_and_large_shard_counts() {
        // Huge shard count must not allocate O(total) memory.
        let all = names(&["b", "a", "c"]);
        let huge = u64::MAX;
        assert_eq!(
            select(&all, &format!("1/{huge}"), None).unwrap(),
            BTreeSet::from(["a".to_owned()])
        );
        assert_eq!(
            select(&all, &format!("3/{huge}"), None).unwrap(),
            BTreeSet::from(["c".to_owned()])
        );
        assert!(select(&all, &format!("4/{huge}"), None).unwrap().is_empty());
        assert!(select(&all, &format!("{huge}/{huge}"), None)
            .unwrap()
            .is_empty());

        // `u64::MAX` timings must not overflow median or accumulated shard load.
        let four = names(&["a", "b", "c", "u"]);
        let max = u64::MAX;
        let file = write_temp_json(&format!(r#"{{"a": {max}, "b": {max}, "c": {max}}}"#));
        let s1 = select(&four, "1/2", Some(file.path())).unwrap();
        let s2 = select(&four, "2/2", Some(file.path())).unwrap();
        assert_eq!(s1.len(), 2);
        assert_eq!(s2.len(), 2);
        assert!(s1.is_disjoint(&s2));
    }

    #[test]
    fn rejects_invalid_specifications_and_duplicates() {
        let all = names(&["a", "b"]);
        for bad in [
            "",
            "1",
            "/",
            "1/",
            "/2",
            "1/2/3",
            "0/2",
            "1/0",
            "0/0",
            "3/2",
            "-1/2",
            "1/-2",
            "+1/2",
            "1/+2",
            " 1/2",
            "1/2 ",
            "1 / 2",
            "a/b",
            "1/18446744073709551616",
            "18446744073709551616/18446744073709551616",
        ] {
            assert!(
                select(&all, bad, None).is_err(),
                "expected error for spec {bad:?}"
            );
        }

        let dups = names(&["a", "b", "a"]);
        let err = select(&dups, "1/1", None).unwrap_err();
        assert!(err.contains("duplicate"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_malformed_and_oversized_timings() {
        let all = names(&["a", "b"]);

        for bad_json in [
            "",
            "[]",
            "null",
            "42",
            "\"str\"",
            r#"{"a": 0}"#,
            r#"{"a": -1}"#,
            r#"{"a": 1.5}"#,
            r#"{"a": 1.0}"#,
            r#"{"a": 1e3}"#,
            r#"{"a": 18446744073709551616}"#,
            r#"{"a": "100"}"#,
            r#"{"a": null}"#,
            r#"{"a": true}"#,
            r#"{"a": []}"#,
            r#"{"a": {}}"#,
            r#"{"a": 10, "a": 20}"#,
            r#"{"a": 10} trailing"#,
            r#"{"unrelated": 0}"#,
        ] {
            let file = write_temp_json(bad_json);
            assert!(
                select(&all, "1/2", Some(file.path())).is_err(),
                "expected error for timings JSON {bad_json:?}"
            );
            // Must still validate timings when names is empty or shard is 1/1.
            assert!(
                select(&[], "1/1", Some(file.path())).is_err(),
                "expected error on empty names for timings JSON {bad_json:?}"
            );
        }

        // Missing file and directory path.
        let dir = TempDir::new().expect("temp dir");
        assert!(select(&all, "1/2", Some(dir.path())).is_err());
        assert!(select(&all, "1/2", Some(&dir.path().join("missing.json"))).is_err());

        // Oversized regular file (> MAX_TIMINGS_BYTES).
        let oversized = NamedTempFile::new().expect("temp oversized file");
        oversized
            .as_file()
            .set_len(MAX_TIMINGS_BYTES + 1)
            .expect("set sparse length");
        let err = select(&all, "1/2", Some(oversized.path())).unwrap_err();
        assert!(
            err.contains("too large") || err.contains("maximum"),
            "{err}"
        );

        // Infinite non-regular stream must also be bounded.
        #[cfg(unix)]
        {
            let err = select(&all, "1/2", Some(Path::new("/dev/zero"))).unwrap_err();
            assert!(err.contains("maximum"), "{err}");
        }
    }
}
