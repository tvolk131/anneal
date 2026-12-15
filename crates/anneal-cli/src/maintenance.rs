//! Opt-in, best-effort retention before a build takes the normal workspace lock.

use std::time::Duration;

use anneal_store::{MaintenancePolicy, Store};

use crate::cache::parse_byte_size;

const TEST_MAX_BYTES: &str = "ANNEAL_AUTO_GC_TEST_MAX_BYTES";
const MAX_BYTES: &str = "ANNEAL_AUTO_GC_MAX_BYTES";
const MAX_AGE: &str = "ANNEAL_AUTO_GC_MAX_AGE_DAYS";
const WARM_AGE: &str = "ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS";

pub fn maybe_maintain(store: &Store, policy: &Result<MaintenancePolicy, String>) {
    match policy {
        Err(err) => eprintln!("warning: skipping automatic cache maintenance: {err}"),
        Ok(policy) => {
            if let Err(err) = store.try_maintain(policy) {
                eprintln!("warning: automatic cache maintenance failed: {err}");
            }
        }
    }
}

pub fn parse_policy(
    env: impl Fn(&str) -> Result<Option<String>, String>,
) -> Result<MaintenancePolicy, String> {
    let age = |name: &str| {
        env(name)?
            .map(|value| {
                value
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|&days| days > 0)
                    .and_then(|days| days.checked_mul(86_400))
                    .map(Duration::from_secs)
                    .ok_or_else(|| format!("{name} must be a positive number of whole days"))
            })
            .transpose()
    };
    let size = |name| {
        env(name)?
            .map(|value| {
                let bytes = parse_byte_size(&value).map_err(|e| format!("{name}: {e}"))?;
                if bytes == 0 {
                    return Err(format!("{name} must be positive"));
                }
                Ok(bytes)
            })
            .transpose()
    };
    Ok(MaintenancePolicy {
        max_bytes: size(MAX_BYTES)?,
        test_max_bytes: size(TEST_MAX_BYTES)?,
        max_age: age(MAX_AGE)?,
        warm_max_age: age(WARM_AGE)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_is_opt_in_and_limits_are_independent() {
        assert_eq!(
            parse_policy(|_| Ok(None)).unwrap(),
            MaintenancePolicy::default()
        );
        let policy = parse_policy(|name| {
            Ok(match name {
                MAX_BYTES => Some("2GiB".into()),
                WARM_AGE => Some("7".into()),
                _ => None,
            })
        })
        .unwrap();
        assert_eq!(policy.max_bytes, Some(2 << 30));
        assert_eq!(policy.max_age, None);
        assert_eq!(policy.warm_max_age, Some(Duration::from_secs(7 * 86_400)));
    }

    #[test]
    fn invalid_limit_disables_the_entire_pass() {
        for (name, invalid) in [
            (MAX_BYTES, "0"),
            (TEST_MAX_BYTES, "0"),
            (MAX_BYTES, "1GBB"),
            (MAX_AGE, "0"),
            (WARM_AGE, "-2"),
            (MAX_AGE, "18446744073709551615"),
            (WARM_AGE, ""),
        ] {
            let result =
                parse_policy(|key| Ok(Some(if key == name { invalid } else { "7" }.into())));
            assert!(result.unwrap_err().contains(name));
        }
    }
}
