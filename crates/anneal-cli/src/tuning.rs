//! Read-only host hints for opt-in local development. Never run a clone
//! probe, create a store or change system settings during resolution.
use std::path::Path;

const GIB: u64 = 1 << 30;

#[derive(Clone, Copy)]
pub(crate) struct Host {
    cpus: usize,
    memory: Option<u64>,
    free: Option<u64>,
    wrapper: bool,
    ci: bool,
    mac: bool,
}

pub(crate) struct Advice {
    pub jobs: usize,
    pub machine: Option<usize>,
    pub incremental: bool,
    pub vendor: bool,
    pub reason: String,
}

impl Host {
    pub fn detect(root: &Path) -> Self {
        let local = root.join(".anneal/local");
        let dir = local.ancestors().find(|p| p.is_dir()).unwrap_or(root);
        Self {
            cpus: std::thread::available_parallelism().map_or(1, usize::from),
            memory: memory_limit(),
            free: cow_core::available_bytes(dir).ok(),
            wrapper: anneal_exec::resolve_wrapper_binary().is_some(),
            ci: std::env::var("CI").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
            mac: cfg!(target_os = "macos"),
        }
    }

    pub fn advise(self, agents: bool) -> Advice {
        // Use stable capacity rather than free RAM to keep shared budgets
        // consistent between agents launched at different times.
        let memory_jobs = self
            .memory
            .map_or(2, |b| (b.saturating_sub(2 * GIB) / (2 * GIB)) as usize);
        // Concurrent worktrees also run Cargo, cache lookups, and staging
        // outside the compiler pool. Reserve CPU capacity for those tasks.
        let available = self.cpus.saturating_sub(1);
        let (profile, cpu_jobs) = if agents {
            ("agents", available / 2)
        } else {
            ("auto", available)
        };
        let limit = cpu_jobs.min(memory_jobs).max(1);
        let room =
            self.free.is_some_and(|b| b >= 10 * GIB) && self.memory.is_some_and(|b| b >= 8 * GIB);
        let describe =
            |v: Option<u64>| v.map_or_else(|| "unknown".into(), |b| format!("{} GiB", b / GIB));
        Advice {
            jobs: limit,
            machine: self.wrapper.then_some(limit),
            incremental: room && !self.ci && self.wrapper,
            vendor: room && !self.ci && self.mac,
            reason: format!(
                "{profile}, {} CPUs, {} RAM, {} free, wrapper={}, CI={}",
                self.cpus,
                describe(self.memory),
                describe(self.free),
                self.wrapper,
                self.ci
            ),
        }
    }
}

#[cfg(target_os = "linux")]
fn memory_limit() -> Option<u64> {
    let host = std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| {
        s.lines().find_map(|line| {
            line.strip_prefix("MemTotal:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        })
    });
    // Include limits inherited from ancestors of a nested cgroup v2.
    let root = Path::new("/sys/fs/cgroup");
    let group = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|s| {
            let relative = s.lines().find_map(|line| line.strip_prefix("0::/"))?;
            Path::new(relative)
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
                .then(|| root.join(relative))
        })
        .unwrap_or_else(|| root.to_owned());
    group
        .ancestors()
        .take_while(|dir| dir.starts_with(root))
        .filter_map(|dir| {
            std::fs::read_to_string(dir.join("memory.max"))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()
        })
        .chain(host)
        .min()
}

#[cfg(target_os = "macos")]
fn memory_limit() -> Option<u64> {
    let mut bytes = 0u64;
    let mut size = std::mem::size_of_val(&bytes);
    // SAFETY: sysctl receives a writable u64 buffer of the supplied length
    // and no replacement value. hw.memsize is a read-only uint64_t.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            std::ptr::addr_of_mut!(bytes).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && size == 8).then_some(bytes)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn memory_limit() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_limits_and_fallbacks() {
        let good = Host {
            cpus: 12,
            memory: Some(16 * GIB),
            free: Some(12 * GIB),
            wrapper: true,
            ci: false,
            mac: true,
        };
        let normal = good.advise(false);
        assert!(normal.incremental && normal.vendor);
        assert_eq!(normal.machine, Some(7));
        let mac = Host {
            cpus: 14,
            memory: Some(48 * GIB),
            ..good
        };
        assert_eq!(mac.advise(false).machine, Some(13));
        assert_eq!(mac.advise(true).machine, Some(6));
        assert_eq!(mac.advise(true).jobs, 6);
        assert_eq!(Host { cpus: 1, ..mac }.advise(true).jobs, 1);
        assert_eq!(
            Host {
                memory: Some(6 * GIB),
                ..mac
            }
            .advise(true)
            .jobs,
            2
        );
        for host in [
            Host { free: None, ..good },
            Host {
                free: Some(GIB),
                ..good
            },
            Host {
                memory: Some(4 * GIB),
                ..good
            },
            Host {
                memory: None,
                ..good
            },
            Host { ci: true, ..good },
        ] {
            let a = host.advise(false);
            assert!(!a.incremental && !a.vendor);
        }
        let low = Host {
            cpus: 1,
            memory: Some(GIB),
            ..good
        }
        .advise(false);
        assert_eq!(low.jobs, 1);
        let standalone = Host {
            wrapper: false,
            ..good
        }
        .advise(false);
        assert!(!standalone.incremental && standalone.machine.is_none());
        assert!(!Host { mac: false, ..good }.advise(false).vendor);
    }
}
