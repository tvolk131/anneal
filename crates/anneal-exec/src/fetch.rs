//! Native fixed-output downloads (§FOD).
//!
//! The executor fetches pinned blobs in-process over a pure-Rust stack (ureq →
//! rustls/ring) with Mozilla's root store compiled in (webpki-roots). No curl,
//! no sandbox, no host trust configuration — no `SSL_CERT_FILE`, no
//! `/etc/ssl`, no OS keychain — so a fetch behaves identically on every
//! machine, including ones with no Nix store at all. This is the Buck2/Bazel
//! shape: downloading a pinned artifact is kernel infrastructure, not an inner
//! tool to wrap.
//!
//! Trust: the sha256 pin carries the entire integrity guarantee
//! (`run_fixed_output` verifies before the result is used, failing closed), so
//! TLS contributes availability and privacy only. A root store as fresh as the
//! anneal release is therefore sufficient — a stale root can produce a clear
//! availability failure, never wrong bytes.
//!
//! The executor process keeps the user's environment (unlike the scrubbed
//! sandbox), so standard proxy variables work here — a fix, incidentally, for
//! proxied environments where the sandboxed-curl fetch could never connect.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anneal_cas::Cas;
use anneal_core::Digest;

/// Process-wide pooled HTTP/TLS agent so hundreds of concurrent FOD crate/npm
/// downloads reuse keep-alive connections and TLS sessions instead of building
/// a fresh TLS context per blob.
fn shared_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(600)))
            .build()
            .into()
    })
}

/// Transport attempts per URL (curl's `--retry 3` equivalent). Definitive
/// HTTP failures (4xx) do not retry; transport errors and 5xx/429 back off
/// linearly.
const ATTEMPTS: u32 = 3;

/// Per-attempt backoff base. Attempt `n` (1-based) sleeps `n × BACKOFF` after
/// a retryable failure.
const BACKOFF: Duration = Duration::from_millis(250);

/// Hard ceiling on a fetched blob (a `.crate` is typically well under 50 MiB;
/// this guards against a pathological response, not a real artifact).
const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

// Cargo's default sparse registry (current and older Cargo) and legacy git index.
const CRATES_IO_CACHES: [&str; 3] = [
    "index.crates.io-1949cf8c6b5b557f",
    "index.crates.io-6f17d22bba15001f",
    "github.com-1ecc6299db9ec823",
];

/// Only map the canonical URLs emitted by cargo_workspace to a single filename.
fn crate_filename(url: &str) -> Option<&str> {
    let (name, file) = url
        .strip_prefix("https://static.crates.io/crates/")?
        .split_once('/')?;
    let version = file
        .strip_prefix(name)?
        .strip_prefix('-')?
        .strip_suffix(".crate")?;
    let valid = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
    (!name.is_empty()
        && name.bytes().all(valid)
        && !version.is_empty()
        && version
            .bytes()
            .all(|b| valid(b) || matches!(b, b'.' | b'+')))
    .then_some(file)
}

/// A host archive is only a candidate. Copy and verify in one pass, so Cargo
/// can replace or remove it independently. Every miss falls through to HTTP.
pub(crate) fn import_crate(cas: &Cas, url: &str, pin: &Digest) -> bool {
    let Some(file) = crate_filename(url) else {
        return false;
    };
    let home = std::env::var_os("CARGO_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".cargo")));
    home.is_some_and(|p| import_archive(cas, &p, file, pin))
}

fn import_archive(cas: &Cas, home: &Path, file: &str, pin: &Digest) -> bool {
    let cache = home.join("registry/cache");
    CRATES_IO_CACHES.iter().any(|index| {
        let path = cache.join(index).join(file);
        if !path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= MAX_BYTES)
        {
            return false;
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let Ok(archive) = options.open(path) else {
            return false;
        };
        archive.metadata().is_ok_and(|m| m.is_file())
            && cas.put_verified_reader(pin, archive, MAX_BYTES).is_ok()
    })
}

/// Why a download definitively failed (after retries, where applicable).
#[derive(Debug)]
pub struct FetchError {
    url: String,
    attempts: u32,
    last: String,
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "fetching {} failed after {} attempt(s): {}",
            self.url, self.attempts, self.last
        )
    }
}

impl std::error::Error for FetchError {}

/// Download `url` fully into memory. Follows redirects (ureq's default), and
/// retries transport-level failures up to [`ATTEMPTS`] times. Verification
/// against the pin is the caller's job — this function only moves bytes.
pub(crate) fn download(url: &str) -> Result<Vec<u8>, FetchError> {
    let agent = shared_agent();

    let mut last = String::new();
    let mut attempts = 0;
    for attempt in 1..=ATTEMPTS {
        attempts = attempt;
        match try_download(agent, url) {
            Ok(bytes) => return Ok(bytes),
            Err(Retry::No(error)) => {
                return Err(FetchError {
                    url: url.to_owned(),
                    attempts: attempt,
                    last: error,
                });
            }
            Err(Retry::Yes(error)) => {
                last = error;
                if attempt < ATTEMPTS {
                    std::thread::sleep(BACKOFF * attempt);
                }
            }
        }
    }
    Err(FetchError {
        url: url.to_owned(),
        attempts,
        last,
    })
}

/// A single attempt's failure, classified for the retry loop.
enum Retry {
    /// Transient (transport error, 5xx, 429): try again.
    Yes(String),
    /// Definitive (4xx): the artifact is not there; retrying cannot help.
    No(String),
}

fn try_download(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, Retry> {
    let mut response = agent.get(url).call().map_err(|error| match &error {
        ureq::Error::StatusCode(code) if *code == 429 || *code >= 500 => {
            Retry::Yes(error.to_string())
        }
        ureq::Error::StatusCode(_) => Retry::No(error.to_string()),
        _ => Retry::Yes(error.to_string()),
    })?;
    response
        .body_mut()
        .with_config()
        .limit(MAX_BYTES)
        .read_to_vec()
        .map_err(|error| Retry::Yes(format!("reading response body: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_canonical_crate_urls_map_to_filenames() {
        assert_eq!(
            crate_filename("https://static.crates.io/crates/foo-bar/foo-bar-1.2.3+abc.crate"),
            Some("foo-bar-1.2.3+abc.crate")
        );
        for suffix in [
            "../..-x.crate",
            "a/b-1.crate",
            "a/a-../x.crate",
            "a/a-1%2f2.crate",
            "a/a-1.crate?query",
            "a/a-.crate",
            "/-1.crate",
        ] {
            assert!(crate_filename(&format!("https://static.crates.io/crates/{suffix}")).is_none());
        }
        assert!(crate_filename("https://other.example/crates/foo/foo-1.crate").is_none());
    }

    #[test]
    fn bad_archive_is_a_miss_and_does_not_mask_a_valid_legacy_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let cache = tmp.path().join("registry/cache");
        let file = "foo-1.crate";
        let pin = Digest::of(b"verified");
        let import = || import_archive(&cas, tmp.path(), file, &pin);
        for index in CRATES_IO_CACHES {
            std::fs::create_dir_all(cache.join(index)).unwrap();
        }
        std::fs::write(cache.join(CRATES_IO_CACHES[0]).join(file), b"corrupt").unwrap();
        assert!(!import());
        assert!(!cas.has(&pin));
        assert!(!cas.has(&Digest::of(b"corrupt")));
        #[cfg(unix)]
        {
            let other = tmp.path().join("other");
            std::fs::write(&other, b"verified").unwrap();
            std::os::unix::fs::symlink(other, cache.join(CRATES_IO_CACHES[1]).join(file)).unwrap();
            assert!(!import());
        }
        std::fs::write(cache.join(CRATES_IO_CACHES[2]).join(file), b"verified").unwrap();
        assert!(import());
        assert_eq!(cas.get(&pin).unwrap().unwrap(), b"verified");
    }
}
