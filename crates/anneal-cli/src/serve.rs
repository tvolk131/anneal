//! `anneal cache serve`: built-in disk-backed HTTP remote cache server.
//!
//! Speaks the content-addressed protocol expected by `anneal_exec::RemoteCache`:
//!
//! - `GET | HEAD | PUT /[<namespace>/]blobs/<64-hex>`
//! - `GET | HEAD | PUT /[<namespace>/]actions/<64-hex>`
//! - `GET | HEAD | PUT /[<namespace>/]evidence/<64-hex>` (additive, backward compatible)
//! - `GET /healthz`
//!
//! Security, integrity, & durability invariants:
//! - Optional bearer token auth (`--bearer-token` or `ANNEAL_CACHE_SERVER_TOKEN`),
//!   compared in constant time and never logged or echoed.
//! - Optional `--read-only` mode (rejects `PUT` with `403 Forbidden`).
//! - Streaming disk I/O for `GET`, `HEAD`, and `PUT` (no full-blob RAM buffering).
//! - SHA-256 verification on **every** blob `PUT`, `GET`, and `HEAD` (opened
//!   with `O_NOFOLLOW`, rejecting symlinks/non-regular files). Corrupt on-disk
//!   blobs are never served as `200 OK`: in read-write mode they are safely
//!   purged under a per-shard inode-checked lock (`404` +
//!   `X-Anneal-Integrity: corrupt-purged`) so the next healthy `PUT` repairs
//!   them; in read-only mode they fail closed (`500` +
//!   `X-Anneal-Integrity: corrupt`).
//! - Conflict detection & durable quarantine across `/actions/<hex>` and
//!   `/evidence/<hex>` (`409 Conflict` + `X-Anneal-Quarantined: true` +
//!   `anneal-quarantine-v1` body). Quarantine always wins and survives restarts
//!   and `--max-bytes` LRU eviction.
//! - Optional `--max-bytes` oldest-first LRU disk eviction (never follows
//!   symlinks; never evicts `quarantine/`, `locks/`, or `assurance/`).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

use anneal_core::{Digest, DigestHasher};
use anneal_exec::RemoteCache;
use anneal_store::{
    detect_conflict, is_quarantine_error, parse_entry, quarantine_error, serialize_entry,
    serialize_quarantine, ActionCache, StoredResult,
};
use rustix::event::{poll, PollFd, PollFlags, Timespec};

use crate::cache::{format_bytes, parse_byte_size};

const MAX_BLOB_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ACTION_BYTES: u64 = 1024 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_CONCURRENT_CONNS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(30);

static TMP_NONCE: AtomicU64 = AtomicU64::new(0);

pub struct ServeOptions {
    pub bind: String,
    pub dir: PathBuf,
    pub bearer_token: Option<String>,
    pub read_only: bool,
    pub max_bytes: Option<String>,
}

struct ServerState {
    dir: PathBuf,
    bearer_token: Option<String>,
    read_only: bool,
    max_bytes: Option<u64>,
    evict_lock: Mutex<()>,
    action_caches: Mutex<HashMap<Option<String>, ActionCache>>,
    blob_locks: Box<[Mutex<()>; 256]>,
    evidence_locks: Box<[Mutex<()>; 256]>,
    active_conns: AtomicUsize,
}

fn new_shard_locks() -> Box<[Mutex<()>; 256]> {
    (0..256)
        .map(|_| Mutex::new(()))
        .collect::<Vec<_>>()
        .into_boxed_slice()
        .try_into()
        .expect("256 shard locks")
}

impl ServerState {
    fn new(
        dir: PathBuf,
        bearer_token: Option<String>,
        read_only: bool,
        max_bytes: Option<u64>,
    ) -> Self {
        ServerState {
            dir,
            bearer_token,
            read_only,
            max_bytes,
            evict_lock: Mutex::new(()),
            action_caches: Mutex::new(HashMap::new()),
            blob_locks: new_shard_locks(),
            evidence_locks: new_shard_locks(),
            active_conns: AtomicUsize::new(0),
        }
    }

    fn action_cache(&self, namespace: Option<&str>) -> io::Result<ActionCache> {
        let key = namespace.map(str::to_owned);
        let mut caches = self.action_caches.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = caches.get(&key) {
            return Ok(cache.clone());
        }
        let dir = match namespace {
            Some(ns) => self.dir.join("ns").join(ns).join("actions"),
            None => self.dir.join("default").join("actions"),
        };
        let cache = ActionCache::open(dir)?;
        caches.insert(key, cache.clone());
        Ok(cache)
    }

    fn blob_shard_lock(&self, digest: &Digest) -> &Mutex<()> {
        &self.blob_locks[usize::from(digest.as_bytes()[0])]
    }

    fn evidence_shard_lock(&self, digest: &Digest) -> &Mutex<()> {
        &self.evidence_locks[usize::from(digest.as_bytes()[0])]
    }
}

pub fn serve(opts: ServeOptions) -> Result<i32, String> {
    let max_bytes = opts.max_bytes.as_deref().map(parse_byte_size).transpose()?;
    fs::create_dir_all(&opts.dir)
        .map_err(|e| format!("creating cache server dir `{}`: {e}", opts.dir.display()))?;

    let listener = TcpListener::bind(&opts.bind)
        .map_err(|e| format!("binding cache server on {}: {e}", opts.bind))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("reading bound address: {e}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("configuring listener: {e}"))?;

    let bearer_token = opts
        .bearer_token
        .or_else(|| std::env::var("ANNEAL_CACHE_SERVER_TOKEN").ok())
        .filter(|s| !s.trim().is_empty());

    println!(
        "anneal cache server listening on http://{addr} (dir: {}, auth: {}, mode: {}{})",
        opts.dir.display(),
        if bearer_token.is_some() {
            "bearer"
        } else {
            "none"
        },
        if opts.read_only {
            "read-only"
        } else {
            "read-write"
        },
        match max_bytes {
            Some(limit) => format!(", max-bytes: {}", format_bytes(limit)),
            None => String::new(),
        }
    );
    let _ = io::stdout().flush();

    let state = Arc::new(ServerState::new(
        opts.dir,
        bearer_token,
        opts.read_only,
        max_bytes,
    ));

    // Each blob request uses a fresh connection. Wake immediately on arrival
    // while keeping a bounded cancellation check when the listener is idle.
    let mut ready = [PollFd::new(&listener, PollFlags::IN)];
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 100_000_000,
    };
    while !anneal_exec::is_cancelled() {
        match listener.accept() {
            Ok((stream, _)) => {
                let prev = state.active_conns.fetch_add(1, Ordering::AcqRel);
                if prev >= MAX_CONCURRENT_CONNS {
                    state.active_conns.fetch_sub(1, Ordering::AcqRel);
                    let mut s = stream;
                    let _ = s.set_nonblocking(false);
                    let _ = write_simple(&mut s, 503, "Service Unavailable", "busy\n");
                    continue;
                }
                let st = Arc::clone(&state);
                thread::spawn(move || {
                    let _ = handle_connection(stream, &st);
                    st.active_conns.fetch_sub(1, Ordering::AcqRel);
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                match poll(&mut ready, Some(&timeout)) {
                    Ok(_) | Err(rustix::io::Errno::INTR) => {}
                    Err(e) => return Err(format!("waiting for cache connections: {e}")),
                }
            }
            Err(e) => {
                eprintln!("cache server accept error: {e}");
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    println!("anneal cache server shutting down");
    Ok(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObjectKind {
    Blob,
    Action,
    Evidence,
}

struct Route {
    namespace: Option<String>,
    kind: ObjectKind,
    digest: Digest,
}

fn parse_route(raw_path: &str) -> Result<Option<Route>, &'static str> {
    let path = raw_path.split('?').next().unwrap_or(raw_path);
    if path == "/healthz" {
        return Ok(None);
    }
    let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let (ns, kind_str, hex) = match segs.as_slice() {
        [k, h] => (None, *k, *h),
        [n, k, h] => {
            if !valid_namespace(n) {
                return Err("invalid namespace");
            }
            (Some((*n).to_owned()), *k, *h)
        }
        _ => return Err("unknown route"),
    };
    let kind = match kind_str {
        "blobs" => ObjectKind::Blob,
        "actions" => ObjectKind::Action,
        "evidence" => ObjectKind::Evidence,
        _ => return Err("unknown object kind"),
    };
    let digest = Digest::from_hex(hex).map_err(|_| "invalid hex digest")?;
    Ok(Some(Route {
        namespace: ns,
        kind,
        digest,
    }))
}

fn valid_namespace(ns: &str) -> bool {
    !ns.is_empty()
        && ns != "."
        && ns != ".."
        && ns
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn object_path(root: &Path, route: &Route) -> PathBuf {
    object_path_for(root, route.namespace.as_deref(), route.kind, &route.digest)
}

fn object_path_for(
    root: &Path,
    namespace: Option<&str>,
    kind: ObjectKind,
    digest: &Digest,
) -> PathBuf {
    let hex = digest.to_hex();
    let shard = &hex[..2];
    let kind_dir = match kind {
        ObjectKind::Blob => "blobs",
        ObjectKind::Action => "actions",
        ObjectKind::Evidence => "evidence",
    };
    match namespace {
        Some(ns) => root
            .join("ns")
            .join(ns)
            .join(kind_dir)
            .join(shard)
            .join(hex),
        None => root.join("default").join(kind_dir).join(shard).join(hex),
    }
}

fn action_entry_disk_path(root: &Path, namespace: Option<&str>, digest: &Digest) -> PathBuf {
    let hex = digest.to_hex();
    let (shard, rest) = hex.split_at(2);
    match namespace {
        Some(ns) => root
            .join("ns")
            .join(ns)
            .join("actions")
            .join(shard)
            .join(rest),
        None => root.join("default").join("actions").join(shard).join(rest),
    }
}

fn read_line_limited<R: BufRead>(reader: &mut R, max_len: usize) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut limited = reader.take((max_len + 1) as u64);
    let n = limited.read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP header line exceeds size limit",
        ));
    }
    let line = String::from_utf8(buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 HTTP header"))?;
    Ok(Some(line))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn handle_connection(mut stream: TcpStream, state: &ServerState) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let req_line = match read_line_limited(&mut reader, MAX_HEADER_LINE_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) => return Ok(()),
        Err(_) => return write_simple(&mut stream, 431, "Request Header Fields Too Large", ""),
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("/");

    let mut content_length: Option<u64> = None;
    let mut auth_header: Option<String> = None;
    let mut header_count = 0usize;
    loop {
        let line = match read_line_limited(&mut reader, MAX_HEADER_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(_) => {
                return write_simple(&mut stream, 431, "Request Header Fields Too Large", "");
            }
        };
        if line == "\r\n" || line == "\n" {
            break;
        }
        header_count += 1;
        if header_count > 128 {
            return write_simple(&mut stream, 431, "Request Header Fields Too Large", "");
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                let parsed = match v.trim().parse::<u64>() {
                    Ok(n) => n,
                    Err(_) => {
                        return write_simple(
                            &mut stream,
                            400,
                            "Bad Request",
                            "invalid Content-Length\n",
                        );
                    }
                };
                if let Some(prev) = content_length {
                    if prev != parsed {
                        return write_simple(
                            &mut stream,
                            400,
                            "Bad Request",
                            "conflicting Content-Length\n",
                        );
                    }
                }
                content_length = Some(parsed);
            } else if k.eq_ignore_ascii_case("transfer-encoding") {
                return write_simple(
                    &mut stream,
                    501,
                    "Not Implemented",
                    "Transfer-Encoding not supported\n",
                );
            } else if k.eq_ignore_ascii_case("authorization") {
                auth_header = Some(v.trim().to_owned());
            }
        }
    }

    let route = match parse_route(raw_path) {
        Ok(None) => return write_simple(&mut stream, 200, "OK", "ok\n"),
        Ok(Some(r)) => r,
        Err(msg) => return write_simple(&mut stream, 404, "Not Found", msg),
    };

    if let Some(expected_tok) = &state.bearer_token {
        let expected = format!("Bearer {expected_tok}");
        let authorized = auth_header
            .as_deref()
            .is_some_and(|got| constant_time_eq(got.as_bytes(), expected.as_bytes()));
        if !authorized {
            return write_simple(&mut stream, 401, "Unauthorized", "unauthorized\n");
        }
    }

    match route.kind {
        ObjectKind::Action => handle_action(
            method,
            &route,
            content_length,
            &mut reader,
            &mut stream,
            state,
        ),
        ObjectKind::Evidence => handle_evidence(
            method,
            &route,
            content_length,
            &mut reader,
            &mut stream,
            state,
        ),
        ObjectKind::Blob => handle_blob(
            method,
            &route,
            content_length,
            &mut reader,
            &mut stream,
            state,
        ),
    }
}

enum BlobDiskState {
    Verified { file: File, len: u64 },
    Missing,
    Corrupt { dev: u64, ino: u64 },
    InvalidType,
}

fn open_regular_nofollow(path: &Path) -> io::Result<Option<File>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    match opts.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "symlink refused",
        )),
        Err(e) => Err(e),
    }
}

fn inspect_blob_on_disk(path: &Path, expected: &Digest) -> io::Result<BlobDiskState> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BlobDiskState::Missing),
        Err(e) => return Err(e),
    };
    if !meta.is_file() {
        return Ok(BlobDiskState::InvalidType);
    }
    let dev = meta.dev();
    let ino = meta.ino();
    if meta.len() > MAX_BLOB_BYTES {
        return Ok(BlobDiskState::Corrupt { dev, ino });
    }
    let mut file = match open_regular_nofollow(path) {
        Ok(Some(f)) => f,
        Ok(None) => return Ok(BlobDiskState::Missing),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(BlobDiskState::InvalidType),
        Err(e) => return Err(e),
    };
    let fmeta = file.metadata()?;
    if !fmeta.is_file() {
        return Ok(BlobDiskState::InvalidType);
    }
    let fdev = fmeta.dev();
    let fino = fmeta.ino();
    let expected_len = fmeta.len();
    if expected_len > MAX_BLOB_BYTES {
        return Ok(BlobDiskState::Corrupt {
            dev: fdev,
            ino: fino,
        });
    }

    let mut hasher = DigestHasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_BLOB_BYTES {
            return Ok(BlobDiskState::Corrupt {
                dev: fdev,
                ino: fino,
            });
        }
        hasher.update(&buf[..n]);
    }
    if total != expected_len || hasher.finalize() != *expected {
        return Ok(BlobDiskState::Corrupt {
            dev: fdev,
            ino: fino,
        });
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(BlobDiskState::Verified { file, len: total })
}

/// Safely remove a verified-corrupt regular file only if the path still points
/// to the exact same `(dev, ino)` inode we verified. Never removes a concurrent
/// `PUT`'s freshly renamed replacement and never touches symlinks or dirs.
fn purge_corrupt_regular_file(lock: &Mutex<()>, path: &Path, dev: u64, ino: u64) -> bool {
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.dev() != dev || meta.ino() != ino {
        return false;
    }
    fs::remove_file(path).is_ok()
}

fn handle_blob(
    method: &str,
    route: &Route,
    content_length: Option<u64>,
    reader: &mut BufReader<TcpStream>,
    stream: &mut TcpStream,
    state: &ServerState,
) -> io::Result<()> {
    let path = object_path(&state.dir, route);
    let hex = route.digest.to_hex();
    match method {
        "HEAD" => match inspect_blob_on_disk(&path, &route.digest) {
            Ok(BlobDiskState::Verified { len, .. }) => {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nETag: \"{hex}\"\r\nX-Anneal-Blob-Verified: sha256\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(header.as_bytes())?;
                stream.flush()
            }
            Ok(BlobDiskState::Missing) => write_simple(stream, 404, "Not Found", ""),
            Ok(BlobDiskState::Corrupt { dev, ino }) => {
                if state.read_only {
                    write_with_header(
                        stream,
                        500,
                        "Internal Server Error",
                        "X-Anneal-Integrity: corrupt\r\n",
                        "",
                    )
                } else {
                    purge_corrupt_regular_file(
                        state.blob_shard_lock(&route.digest),
                        &path,
                        dev,
                        ino,
                    );
                    write_with_header(
                        stream,
                        404,
                        "Not Found",
                        "X-Anneal-Integrity: corrupt-purged\r\n",
                        "",
                    )
                }
            }
            Ok(BlobDiskState::InvalidType) | Err(_) => {
                write_simple(stream, 500, "Internal Server Error", "")
            }
        },
        "GET" => match inspect_blob_on_disk(&path, &route.digest) {
            Ok(BlobDiskState::Verified { mut file, len }) => {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nETag: \"{hex}\"\r\nX-Anneal-Blob-Verified: sha256\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(header.as_bytes())?;
                let mut hasher = DigestHasher::new();
                let mut limited = (&mut file).take(len);
                let mut buf = [0u8; 64 * 1024];
                let mut sent: u64 = 0;
                loop {
                    let n = limited.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    stream.write_all(&buf[..n])?;
                    sent += n as u64;
                }
                if sent != len || hasher.finalize() != route.digest {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "blob mutated during GET stream",
                    ));
                }
                stream.flush()
            }
            Ok(BlobDiskState::Missing) => write_simple(stream, 404, "Not Found", ""),
            Ok(BlobDiskState::Corrupt { dev, ino }) => {
                if state.read_only {
                    write_with_header(
                        stream,
                        500,
                        "Internal Server Error",
                        "X-Anneal-Integrity: corrupt\r\n",
                        "stored blob failed SHA-256 verification\n",
                    )
                } else {
                    purge_corrupt_regular_file(
                        state.blob_shard_lock(&route.digest),
                        &path,
                        dev,
                        ino,
                    );
                    write_with_header(
                        stream,
                        404,
                        "Not Found",
                        "X-Anneal-Integrity: corrupt-purged\r\n",
                        "corrupt blob detected and purged\n",
                    )
                }
            }
            Ok(BlobDiskState::InvalidType) | Err(_) => {
                write_simple(stream, 500, "Internal Server Error", "")
            }
        },
        "PUT" => {
            if state.read_only {
                return write_simple(stream, 403, "Forbidden", "read-only cache\n");
            }
            let Some(len) = content_length else {
                return write_simple(stream, 411, "Length Required", "missing Content-Length\n");
            };
            if len > MAX_BLOB_BYTES {
                return write_simple(stream, 413, "Payload Too Large", "payload too large\n");
            }
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let nonce = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
            let tmp = path.with_file_name(format!(".tmp.{}.{nonce}", std::process::id()));

            let write_res = (|| -> io::Result<Digest> {
                let mut out = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
                let mut hasher = DigestHasher::new();
                let mut limited = reader.take(len);
                let mut buf = [0u8; 64 * 1024];
                let mut written: u64 = 0;
                loop {
                    let n = limited.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    written += n as u64;
                    hasher.update(&buf[..n]);
                    out.write_all(&buf[..n])?;
                }
                if written != len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated PUT body",
                    ));
                }
                out.flush()?;
                Ok(hasher.finalize())
            })();

            let actual = match write_res {
                Ok(d) => d,
                Err(_) => {
                    let _ = fs::remove_file(&tmp);
                    return write_simple(stream, 400, "Bad Request", "incomplete body\n");
                }
            };

            if actual != route.digest {
                let _ = fs::remove_file(&tmp);
                return write_simple(stream, 400, "Bad Request", "blob SHA-256 digest mismatch\n");
            }

            {
                let _guard = state
                    .blob_shard_lock(&route.digest)
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                match fs::symlink_metadata(&path) {
                    Ok(meta) if !meta.is_file() => {
                        let _ = fs::remove_file(&tmp);
                        return write_simple(stream, 500, "Internal Server Error", "");
                    }
                    Ok(_) | Err(_) => {}
                }
                // Atomic rename replaces any existing corrupt regular file with
                // the freshly verified blob.
                if fs::rename(&tmp, &path).is_err() {
                    let _ = fs::remove_file(&tmp);
                    return write_simple(stream, 500, "Internal Server Error", "");
                }
            }

            if let Some(budget) = state.max_bytes {
                let _ = evict_if_over_budget(state, budget);
            }

            write_with_header(stream, 200, "OK", "X-Anneal-Blob-Verified: sha256\r\n", "")
        }
        _ => write_simple(stream, 405, "Method Not Allowed", ""),
    }
}

enum EvidenceDiskState {
    Valid {
        text: String,
        result: StoredResult,
        replicates: u32,
        has_signature: bool,
    },
    Missing,
    Corrupt {
        dev: u64,
        ino: u64,
    },
    InvalidType,
}

fn inspect_evidence_on_disk(path: &Path, expected_key: &Digest) -> io::Result<EvidenceDiskState> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(EvidenceDiskState::Missing),
        Err(e) => return Err(e),
    };
    if !meta.is_file() {
        return Ok(EvidenceDiskState::InvalidType);
    }
    let dev = meta.dev();
    let ino = meta.ino();
    if meta.len() > MAX_ACTION_BYTES {
        return Ok(EvidenceDiskState::Corrupt { dev, ino });
    }
    let file = match open_regular_nofollow(path) {
        Ok(Some(f)) => f,
        Ok(None) => return Ok(EvidenceDiskState::Missing),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            return Ok(EvidenceDiskState::InvalidType)
        }
        Err(e) => return Err(e),
    };
    let fmeta = file.metadata()?;
    if !fmeta.is_file() {
        return Ok(EvidenceDiskState::InvalidType);
    }
    let fdev = fmeta.dev();
    let fino = fmeta.ino();
    let mut bytes = Vec::new();
    let read = file.take(MAX_ACTION_BYTES + 1).read_to_end(&mut bytes)?;
    if (read as u64) > MAX_ACTION_BYTES {
        return Ok(EvidenceDiskState::Corrupt {
            dev: fdev,
            ino: fino,
        });
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(EvidenceDiskState::Corrupt {
            dev: fdev,
            ino: fino,
        });
    };
    match RemoteCache::validate_evidence_document(&text, expected_key) {
        Ok((result, replicates, has_signature)) => Ok(EvidenceDiskState::Valid {
            text,
            result,
            replicates,
            has_signature,
        }),
        Err(_) => Ok(EvidenceDiskState::Corrupt {
            dev: fdev,
            ino: fino,
        }),
    }
}

fn remove_evidence_best_effort(state: &ServerState, namespace: Option<&str>, key: &Digest) {
    if state.read_only {
        return;
    }
    let path = object_path_for(&state.dir, namespace, ObjectKind::Evidence, key);
    let _guard = state
        .evidence_shard_lock(key)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.is_file() {
            let _ = fs::remove_file(&path);
        }
    }
}

fn handle_action(
    method: &str,
    route: &Route,
    content_length: Option<u64>,
    reader: &mut BufReader<TcpStream>,
    stream: &mut TcpStream,
    state: &ServerState,
) -> io::Result<()> {
    let Ok(cache) = state.action_cache(route.namespace.as_deref()) else {
        return write_simple(stream, 500, "Internal Server Error", "");
    };
    let ev_path = object_path_for(
        &state.dir,
        route.namespace.as_deref(),
        ObjectKind::Evidence,
        &route.digest,
    );
    let action_path = action_entry_disk_path(&state.dir, route.namespace.as_deref(), &route.digest);
    match method {
        "HEAD" => match cache.is_quarantined(&route.digest) {
            Ok(true) => {
                remove_evidence_best_effort(state, route.namespace.as_deref(), &route.digest);
                write_quarantined(stream, "")
            }
            Ok(false) => match cache.lookup(&route.digest) {
                Ok(Some(stored)) => {
                    let body = serialize_entry(&stored);
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    stream.write_all(header.as_bytes())?;
                    stream.flush()
                }
                Ok(None) => {
                    if fs::symlink_metadata(&action_path).is_ok_and(|m| m.is_file()) {
                        if state.read_only {
                            write_with_header(
                                stream,
                                500,
                                "Internal Server Error",
                                "X-Anneal-Integrity: corrupt\r\n",
                                "",
                            )
                        } else {
                            let _ = cache.remove_entry(&route.digest);
                            write_with_header(
                                stream,
                                404,
                                "Not Found",
                                "X-Anneal-Integrity: corrupt-purged\r\n",
                                "",
                            )
                        }
                    } else {
                        write_simple(stream, 404, "Not Found", "")
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    if state.read_only {
                        write_with_header(
                            stream,
                            500,
                            "Internal Server Error",
                            "X-Anneal-Integrity: corrupt\r\n",
                            "",
                        )
                    } else {
                        let _ = cache.remove_entry(&route.digest);
                        write_with_header(
                            stream,
                            404,
                            "Not Found",
                            "X-Anneal-Integrity: corrupt-purged\r\n",
                            "",
                        )
                    }
                }
                Err(_) => write_simple(stream, 500, "Internal Server Error", ""),
            },
            Err(_) => write_simple(stream, 500, "Internal Server Error", ""),
        },
        "GET" => match cache.is_quarantined(&route.digest) {
            Ok(true) => {
                remove_evidence_best_effort(state, route.namespace.as_deref(), &route.digest);
                let body = cache
                    .quarantine_record(&route.digest)
                    .ok()
                    .flatten()
                    .map(|rec| serialize_quarantine(&rec))
                    .unwrap_or_else(|| {
                        format!("action cache key {} is quarantined\n", route.digest)
                    });
                write_quarantined(stream, &body)
            }
            Ok(false) => match cache.lookup(&route.digest) {
                Ok(Some(stored)) => {
                    let body = serialize_entry(&stored);
                    let extra = match inspect_evidence_on_disk(&ev_path, &route.digest) {
                        Ok(EvidenceDiskState::Valid { .. }) => {
                            "X-Anneal-Evidence-Available: true\r\n"
                        }
                        _ => "",
                    };
                    write_with_header(stream, 200, "OK", extra, &body)
                }
                Ok(None) => {
                    if fs::symlink_metadata(&action_path).is_ok_and(|m| m.is_file()) {
                        if state.read_only {
                            write_with_header(
                                stream,
                                500,
                                "Internal Server Error",
                                "X-Anneal-Integrity: corrupt\r\n",
                                "corrupt action entry on disk\n",
                            )
                        } else {
                            let _ = cache.remove_entry(&route.digest);
                            write_with_header(
                                stream,
                                404,
                                "Not Found",
                                "X-Anneal-Integrity: corrupt-purged\r\n",
                                "corrupt action entry detected and purged\n",
                            )
                        }
                    } else {
                        write_simple(stream, 404, "Not Found", "")
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    if state.read_only {
                        write_with_header(
                            stream,
                            500,
                            "Internal Server Error",
                            "X-Anneal-Integrity: corrupt\r\n",
                            "corrupt action entry on disk\n",
                        )
                    } else {
                        let _ = cache.remove_entry(&route.digest);
                        write_with_header(
                            stream,
                            404,
                            "Not Found",
                            "X-Anneal-Integrity: corrupt-purged\r\n",
                            "corrupt action entry detected and purged\n",
                        )
                    }
                }
                Err(_) => write_simple(stream, 500, "Internal Server Error", ""),
            },
            Err(_) => write_simple(stream, 500, "Internal Server Error", ""),
        },
        "PUT" => {
            if state.read_only {
                return write_simple(stream, 403, "Forbidden", "read-only cache\n");
            }
            let Some(len) = content_length else {
                return write_simple(stream, 411, "Length Required", "missing Content-Length\n");
            };
            if len > MAX_ACTION_BYTES {
                return write_simple(stream, 413, "Payload Too Large", "payload too large\n");
            }
            let mut buf = Vec::with_capacity(len as usize);
            let read = reader.take(len).read_to_end(&mut buf)?;
            if read as u64 != len {
                return write_simple(stream, 400, "Bad Request", "incomplete body\n");
            }
            let Ok(text) = String::from_utf8(buf) else {
                return write_simple(stream, 400, "Bad Request", "non-UTF-8 action entry\n");
            };
            let Ok(stored) = parse_entry(&text) else {
                return write_simple(stream, 400, "Bad Request", "malformed action cache entry\n");
            };

            // If a non-quarantined active entry on disk is corrupt/unparseable,
            // purge it before inserting so healthy PUTs repair it. Quarantine
            // records are never touched.
            if matches!(cache.is_quarantined(&route.digest), Ok(false))
                && matches!(
                    cache.lookup(&route.digest),
                    Err(ref e) if e.kind() == io::ErrorKind::InvalidData
                )
            {
                let _ = cache.remove_entry(&route.digest);
            }

            // Cross-check against existing evidence before/after insert so
            // divergent action vs evidence publications also quarantine cleanly.
            if matches!(cache.is_quarantined(&route.digest), Ok(false)) {
                if let Ok(EvidenceDiskState::Valid {
                    result: ev_result, ..
                }) = inspect_evidence_on_disk(&ev_path, &route.digest)
                {
                    if let Some(reason) = detect_conflict(&ev_result, &stored) {
                        remove_evidence_best_effort(
                            state,
                            route.namespace.as_deref(),
                            &route.digest,
                        );
                        if let Ok(rec) =
                            cache.quarantine(&route.digest, &ev_result, &stored, reason)
                        {
                            return write_quarantined(stream, &serialize_quarantine(&rec));
                        }
                        return write_simple(stream, 500, "Internal Server Error", "");
                    }
                }
            }

            match cache.insert(&route.digest, &stored) {
                Ok(()) => {
                    if let Some(budget) = state.max_bytes {
                        let _ = evict_if_over_budget(state, budget);
                    }
                    write_simple(stream, 200, "OK", "")
                }
                Err(e) if is_quarantine_error(&e) => {
                    remove_evidence_best_effort(state, route.namespace.as_deref(), &route.digest);
                    let body = quarantine_error(&e)
                        .and_then(|ce| ce.record.as_ref())
                        .map(serialize_quarantine)
                        .or_else(|| {
                            cache
                                .quarantine_record(&route.digest)
                                .ok()
                                .flatten()
                                .map(|rec| serialize_quarantine(&rec))
                        })
                        .unwrap_or_else(|| format!("{e}\n"));
                    write_quarantined(stream, &body)
                }
                Err(_) => write_simple(stream, 500, "Internal Server Error", ""),
            }
        }
        _ => write_simple(stream, 405, "Method Not Allowed", ""),
    }
}

fn handle_evidence(
    method: &str,
    route: &Route,
    content_length: Option<u64>,
    reader: &mut BufReader<TcpStream>,
    stream: &mut TcpStream,
    state: &ServerState,
) -> io::Result<()> {
    let Ok(cache) = state.action_cache(route.namespace.as_deref()) else {
        return write_simple(stream, 500, "Internal Server Error", "");
    };
    let path = object_path(&state.dir, route);

    match cache.is_quarantined(&route.digest) {
        Ok(true) => {
            remove_evidence_best_effort(state, route.namespace.as_deref(), &route.digest);
            if method == "HEAD" {
                return write_quarantined(stream, "");
            }
            let body = cache
                .quarantine_record(&route.digest)
                .ok()
                .flatten()
                .map(|rec| serialize_quarantine(&rec))
                .unwrap_or_else(|| format!("action cache key {} is quarantined\n", route.digest));
            return write_quarantined(stream, &body);
        }
        Ok(false) => {}
        Err(_) => return write_simple(stream, 500, "Internal Server Error", ""),
    }

    match method {
        "HEAD" => match inspect_evidence_on_disk(&path, &route.digest) {
            Ok(EvidenceDiskState::Valid { text, .. }) => {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Anneal-Evidence-Verified: format\r\nConnection: close\r\n\r\n",
                    text.len()
                );
                stream.write_all(header.as_bytes())?;
                stream.flush()
            }
            Ok(EvidenceDiskState::Missing) => write_simple(stream, 404, "Not Found", ""),
            Ok(EvidenceDiskState::Corrupt { dev, ino }) => {
                if state.read_only {
                    write_with_header(
                        stream,
                        500,
                        "Internal Server Error",
                        "X-Anneal-Integrity: corrupt\r\n",
                        "",
                    )
                } else {
                    purge_corrupt_regular_file(
                        state.evidence_shard_lock(&route.digest),
                        &path,
                        dev,
                        ino,
                    );
                    write_with_header(
                        stream,
                        404,
                        "Not Found",
                        "X-Anneal-Integrity: corrupt-purged\r\n",
                        "",
                    )
                }
            }
            Ok(EvidenceDiskState::InvalidType) | Err(_) => {
                write_simple(stream, 500, "Internal Server Error", "")
            }
        },
        "GET" => match inspect_evidence_on_disk(&path, &route.digest) {
            Ok(EvidenceDiskState::Valid { text, result, .. }) => {
                // Re-check quarantine and active entry compatibility before serving.
                if cache.is_quarantined(&route.digest).unwrap_or(true) {
                    remove_evidence_best_effort(state, route.namespace.as_deref(), &route.digest);
                    let body = cache
                        .quarantine_record(&route.digest)
                        .ok()
                        .flatten()
                        .map(|rec| serialize_quarantine(&rec))
                        .unwrap_or_else(|| {
                            format!("action cache key {} is quarantined\n", route.digest)
                        });
                    return write_quarantined(stream, &body);
                }
                if let Ok(Some(active)) = cache.lookup(&route.digest) {
                    if let Some(reason) = detect_conflict(&active, &result) {
                        if !state.read_only {
                            remove_evidence_best_effort(
                                state,
                                route.namespace.as_deref(),
                                &route.digest,
                            );
                            if let Ok(rec) =
                                cache.quarantine(&route.digest, &active, &result, reason)
                            {
                                return write_quarantined(stream, &serialize_quarantine(&rec));
                            }
                        }
                        return write_simple(
                            stream,
                            409,
                            "Conflict",
                            "evidence conflicts with active action entry\n",
                        );
                    }
                }
                write_with_header(
                    stream,
                    200,
                    "OK",
                    "Content-Type: text/plain; charset=utf-8\r\nX-Anneal-Evidence-Verified: format\r\n",
                    &text,
                )
            }
            Ok(EvidenceDiskState::Missing) => write_simple(stream, 404, "Not Found", ""),
            Ok(EvidenceDiskState::Corrupt { dev, ino }) => {
                if state.read_only {
                    write_with_header(
                        stream,
                        500,
                        "Internal Server Error",
                        "X-Anneal-Integrity: corrupt\r\n",
                        "corrupt evidence record on disk\n",
                    )
                } else {
                    purge_corrupt_regular_file(
                        state.evidence_shard_lock(&route.digest),
                        &path,
                        dev,
                        ino,
                    );
                    write_with_header(
                        stream,
                        404,
                        "Not Found",
                        "X-Anneal-Integrity: corrupt-purged\r\n",
                        "corrupt evidence record detected and purged\n",
                    )
                }
            }
            Ok(EvidenceDiskState::InvalidType) | Err(_) => {
                write_simple(stream, 500, "Internal Server Error", "")
            }
        },
        "PUT" => {
            if state.read_only {
                return write_simple(stream, 403, "Forbidden", "read-only cache\n");
            }
            let Some(len) = content_length else {
                return write_simple(stream, 411, "Length Required", "missing Content-Length\n");
            };
            if len > MAX_ACTION_BYTES {
                return write_simple(stream, 413, "Payload Too Large", "payload too large\n");
            }
            let mut buf = Vec::with_capacity(len as usize);
            let read = reader.take(len).read_to_end(&mut buf)?;
            if read as u64 != len {
                return write_simple(stream, 400, "Bad Request", "incomplete body\n");
            }
            let Ok(text) = String::from_utf8(buf) else {
                return write_simple(stream, 400, "Bad Request", "non-UTF-8 evidence record\n");
            };
            let (ev_result, ev_replicates, ev_signed) =
                match RemoteCache::validate_evidence_document(&text, &route.digest) {
                    Ok(v) => v,
                    Err(msg) => {
                        return write_simple(
                            stream,
                            400,
                            "Bad Request",
                            &format!("invalid remote evidence: {msg}\n"),
                        );
                    }
                };

            let _guard = state
                .evidence_shard_lock(&route.digest)
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            if cache.is_quarantined(&route.digest).unwrap_or(true) {
                let body = cache
                    .quarantine_record(&route.digest)
                    .ok()
                    .flatten()
                    .map(|rec| serialize_quarantine(&rec))
                    .unwrap_or_else(|| {
                        format!("action cache key {} is quarantined\n", route.digest)
                    });
                return write_quarantined(stream, &body);
            }

            // Conflict check against active action entry.
            if let Ok(Some(active)) = cache.lookup(&route.digest) {
                if let Some(reason) = detect_conflict(&active, &ev_result) {
                    if let Ok(meta) = fs::symlink_metadata(&path) {
                        if meta.is_file() {
                            let _ = fs::remove_file(&path);
                        }
                    }
                    if let Ok(rec) = cache.quarantine(&route.digest, &active, &ev_result, reason) {
                        return write_quarantined(stream, &serialize_quarantine(&rec));
                    }
                    return write_simple(stream, 500, "Internal Server Error", "");
                }
            }

            // Conflict & downgrade check against existing evidence record.
            match inspect_evidence_on_disk(&path, &route.digest) {
                Ok(EvidenceDiskState::Valid {
                    result: existing_result,
                    replicates: existing_replicates,
                    has_signature: existing_signed,
                    ..
                }) => {
                    if let Some(reason) = detect_conflict(&existing_result, &ev_result) {
                        if let Ok(meta) = fs::symlink_metadata(&path) {
                            if meta.is_file() {
                                let _ = fs::remove_file(&path);
                            }
                        }
                        if let Ok(rec) =
                            cache.quarantine(&route.digest, &existing_result, &ev_result, reason)
                        {
                            return write_quarantined(stream, &serialize_quarantine(&rec));
                        }
                        return write_simple(stream, 500, "Internal Server Error", "");
                    }
                    // Never downgrade signed evidence to unsigned, or higher replicates to lower.
                    let should_replace = (ev_signed && !existing_signed)
                        || (ev_signed == existing_signed && ev_replicates >= existing_replicates);
                    if !should_replace {
                        return write_simple(stream, 200, "OK", "");
                    }
                }
                Ok(EvidenceDiskState::InvalidType) => {
                    return write_simple(stream, 500, "Internal Server Error", "");
                }
                Ok(EvidenceDiskState::Missing) | Ok(EvidenceDiskState::Corrupt { .. }) => {}
                Err(_) => return write_simple(stream, 500, "Internal Server Error", ""),
            }

            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let nonce = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
            let tmp = path.with_file_name(format!(".tmp.{}.{nonce}", std::process::id()));
            let write_ok = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .and_then(|mut f| {
                    f.write_all(text.as_bytes())?;
                    f.flush()
                });
            if write_ok.is_err() || fs::rename(&tmp, &path).is_err() {
                let _ = fs::remove_file(&tmp);
                return write_simple(stream, 500, "Internal Server Error", "");
            }

            // Post-write quarantine double-check closes any concurrent race with
            // a conflicting action PUT.
            if cache.is_quarantined(&route.digest).unwrap_or(true) {
                let _ = fs::remove_file(&path);
                let body = cache
                    .quarantine_record(&route.digest)
                    .ok()
                    .flatten()
                    .map(|rec| serialize_quarantine(&rec))
                    .unwrap_or_else(|| {
                        format!("action cache key {} is quarantined\n", route.digest)
                    });
                return write_quarantined(stream, &body);
            }

            if let Some(budget) = state.max_bytes {
                let _ = evict_if_over_budget(state, budget);
            }
            write_simple(stream, 200, "OK", "")
        }
        _ => write_simple(stream, 405, "Method Not Allowed", ""),
    }
}

fn write_quarantined(stream: &mut TcpStream, body: &str) -> io::Result<()> {
    let resp = format!(
        "HTTP/1.1 409 Conflict\r\nX-Anneal-Quarantined: true\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn write_with_header(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    extra_headers: &str,
    body: &str,
) -> io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn write_simple(stream: &mut TcpStream, code: u16, reason: &str, body: &str) -> io::Result<()> {
    write_with_header(stream, code, reason, "", body)
}

/// Oldest-first LRU eviction across all stored objects when total size exceeds `budget`.
/// Durable quarantine records, assurance records, and shard lock files are never evicted.
fn evict_if_over_budget(state: &ServerState, budget: u64) -> io::Result<()> {
    let Ok(_guard) = state.evict_lock.try_lock() else {
        return Ok(());
    };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    collect_files(&state.dir, &mut files)?;
    let mut total: u64 = files.iter().map(|(_, sz, _)| *sz).sum();
    if total <= budget {
        return Ok(());
    }
    files.sort_by_key(|(_, _, mtime)| *mtime);
    for (path, sz, _) in files {
        if total <= budget {
            break;
        }
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) && fs::remove_file(&path).is_ok()
        {
            total = total.saturating_sub(sz);
        }
    }
    Ok(())
}

fn collect_files(dir: &Path, out: &mut Vec<(PathBuf, u64, SystemTime)>) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with(".tmp.")
            || name_str == "quarantine"
            || name_str == "locks"
            || name_str == "assurance"
        {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_files(&path, out)?;
        } else if meta.is_file() {
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            out.push((path, meta.len(), mtime));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    use anneal_action::{action_digest, Action};
    use anneal_core::Digest;
    use anneal_exec::{RemoteCache, RemoteCacheConfig};
    use anneal_store::{
        parse_quarantine, serialize_entry, ActionCache, CacheTier, EnforcementGrade, Provenance,
        Store, StoredResult,
    };

    use super::{
        evict_if_over_budget, handle_connection, object_path_for, parse_route, valid_namespace,
        ObjectKind, ServerState,
    };

    struct LoopbackServer {
        base_url: String,
        state: Arc<ServerState>,
        shutdown: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl LoopbackServer {
        fn start(dir: PathBuf, max_bytes: Option<u64>) -> Self {
            Self::start_with_opts(dir, None, false, max_bytes)
        }

        fn start_with_opts(
            dir: PathBuf,
            bearer_token: Option<String>,
            read_only: bool,
            max_bytes: Option<u64>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();

            let state = Arc::new(ServerState::new(dir, bearer_token, read_only, max_bytes));
            let shutdown = Arc::new(AtomicBool::new(false));
            let st = Arc::clone(&state);
            let sd = Arc::clone(&shutdown);

            let handle = thread::spawn(move || {
                while !sd.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let st = Arc::clone(&st);
                            thread::spawn(move || {
                                let _ = handle_connection(stream, &st);
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            LoopbackServer {
                base_url: format!("http://{addr}"),
                state,
                shutdown,
                handle: Some(handle),
            }
        }
    }

    impl Drop for LoopbackServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn http_agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .http_status_as_error(false)
            .build()
            .into()
    }

    fn entry(payload: &[u8], tier: CacheTier) -> StoredResult {
        StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::from([("out".to_owned(), Digest::of(payload))]),
            provenance: Some(Provenance {
                platform: "linux-x86_64".to_owned(),
                grade: EnforcementGrade::Enforced,
                tier,
                warm_state: false,
            }),
        }
    }

    #[test]
    fn route_parser_handles_default_namespaced_evidence_healthz_and_rejects_traversal() {
        let hex = Digest::of(b"hi").to_hex();
        assert!(parse_route("/healthz").unwrap().is_none());

        let r1 = parse_route(&format!("/blobs/{hex}")).unwrap().unwrap();
        assert_eq!(r1.namespace, None);
        assert_eq!(r1.kind, ObjectKind::Blob);

        let r2 = parse_route(&format!("/my-repo/actions/{hex}"))
            .unwrap()
            .unwrap();
        assert_eq!(r2.namespace.as_deref(), Some("my-repo"));
        assert_eq!(r2.kind, ObjectKind::Action);

        let r3 = parse_route(&format!("/my-repo/evidence/{hex}"))
            .unwrap()
            .unwrap();
        assert_eq!(r3.namespace.as_deref(), Some("my-repo"));
        assert_eq!(r3.kind, ObjectKind::Evidence);

        assert!(parse_route(&format!("/../blobs/{hex}")).is_err());
        assert!(parse_route("/blobs/not-a-digest").is_err());
        assert!(!valid_namespace(".."));
        assert!(!valid_namespace("a/b"));
    }

    #[test]
    #[cfg_attr(
        all(target_os = "macos", not(feature = "loopback-tests")),
        ignore = "Seatbelt denies TCP listeners. Native CI runs this test."
    )]
    fn server_verifies_blobs_on_get_and_head_and_repairs_corrupt_disk_copies() {
        let tmp = tempfile::tempdir().unwrap();
        let server_dir = tmp.path().join("cache-server");
        let server = LoopbackServer::start(server_dir.clone(), None);
        let agent = http_agent();

        let payload = b"honest-blob-bytes";
        let digest = Digest::of(payload);
        let url = format!("{}/blobs/{}", server.base_url, digest.to_hex());

        // Upload clean blob.
        let put_resp = agent.put(&url).send(&payload[..]).unwrap();
        assert_eq!(put_resp.status(), 200);
        assert_eq!(
            put_resp
                .headers()
                .get("x-anneal-blob-verified")
                .and_then(|v| v.to_str().ok()),
            Some("sha256")
        );

        // Verified HEAD and GET succeed with verification header.
        let head_ok = agent.head(&url).call().unwrap();
        assert_eq!(head_ok.status(), 200);
        assert_eq!(
            head_ok
                .headers()
                .get("x-anneal-blob-verified")
                .and_then(|v| v.to_str().ok()),
            Some("sha256")
        );
        let mut get_ok = agent.get(&url).call().unwrap();
        assert_eq!(get_ok.status(), 200);
        assert_eq!(get_ok.body_mut().read_to_vec().unwrap(), payload);

        // Tamper with the blob directly on server disk!
        let disk_path = object_path_for(&server_dir, None, ObjectKind::Blob, &digest);
        fs::write(&disk_path, b"CORRUPTED-ON-DISK").unwrap();

        // GET must NOT return 200; it detects corruption, purges the corrupt file, and returns 404.
        let get_corrupt = agent.get(&url).call().unwrap();
        assert_eq!(get_corrupt.status(), 404);
        assert_eq!(
            get_corrupt
                .headers()
                .get("x-anneal-integrity")
                .and_then(|v| v.to_str().ok()),
            Some("corrupt-purged")
        );
        assert!(!disk_path.exists(), "corrupt blob must be purged on GET");

        // Re-upload clean blob, tamper again, and prove HEAD also detects & purges!
        assert_eq!(agent.put(&url).send(&payload[..]).unwrap().status(), 200);
        fs::write(&disk_path, b"CORRUPTED-AGAIN!!").unwrap();
        let head_corrupt = agent.head(&url).call().unwrap();
        assert_eq!(head_corrupt.status(), 404);
        assert_eq!(
            head_corrupt
                .headers()
                .get("x-anneal-integrity")
                .and_then(|v| v.to_str().ok()),
            Some("corrupt-purged")
        );
        assert!(!disk_path.exists(), "corrupt blob must be purged on HEAD");

        // Re-upload repairs cleanly; subsequent GET returns original verified bytes.
        assert_eq!(agent.put(&url).send(&payload[..]).unwrap().status(), 200);
        let mut repaired = agent.get(&url).call().unwrap();
        assert_eq!(repaired.status(), 200);
        assert_eq!(repaired.body_mut().read_to_vec().unwrap(), payload);

        // In read-only mode, a tampered blob fails closed with 500 and is NOT served as 200.
        drop(server);
        fs::write(&disk_path, b"CORRUPT-READONLY!").unwrap();
        let ro_server = LoopbackServer::start_with_opts(server_dir, None, true, None);
        let ro_url = format!("{}/blobs/{}", ro_server.base_url, digest.to_hex());
        let ro_get = agent.get(&ro_url).call().unwrap();
        assert_eq!(ro_get.status(), 500);
        assert_eq!(
            ro_get
                .headers()
                .get("x-anneal-integrity")
                .and_then(|v| v.to_str().ok()),
            Some("corrupt")
        );
        assert_eq!(agent.head(&ro_url).call().unwrap().status(), 500);
    }

    #[test]
    #[cfg_attr(
        all(target_os = "macos", not(feature = "loopback-tests")),
        ignore = "Seatbelt denies TCP listeners. Native CI runs this test."
    )]
    fn server_conflict_quarantine_denies_get_head_put_and_survives_eviction_and_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let server_dir = tmp.path().join("cache-server");
        let server = LoopbackServer::start(server_dir.clone(), None);
        let agent = http_agent();

        let key = Digest::of(b"server-conflict-key");
        let url = format!("{}/actions/{}", server.base_url, key.to_hex());
        let other_ns_url = format!("{}/other-ns/actions/{}", server.base_url, key.to_hex());

        let e1 = entry(b"alpha", CacheTier::Promotable);
        let e1_local_prov = entry(b"alpha", CacheTier::Local);
        let e2 = entry(b"beta", CacheTier::Promotable);

        // Initial PUT succeeds; GET and HEAD return 200.
        assert_eq!(
            agent
                .put(&url)
                .send(serialize_entry(&e1).as_bytes())
                .unwrap()
                .status(),
            200
        );
        assert_eq!(agent.get(&url).call().unwrap().status(), 200);
        assert_eq!(agent.head(&url).call().unwrap().status(), 200);

        // Identical output with different provenance succeeds (no conflict).
        assert_eq!(
            agent
                .put(&url)
                .send(serialize_entry(&e1_local_prov).as_bytes())
                .unwrap()
                .status(),
            200
        );

        // Conflicting output triggers 409 Conflict with X-Anneal-Quarantined: true + QuarantineRecord.
        let mut conflict = agent
            .put(&url)
            .send(serialize_entry(&e2).as_bytes())
            .unwrap();
        assert_eq!(conflict.status(), 409);
        assert_eq!(
            conflict
                .headers()
                .get("x-anneal-quarantined")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
        let body = conflict.body_mut().read_to_string().unwrap();
        let rec = parse_quarantine(&body).unwrap();
        assert_eq!(rec.key, key);
        assert_eq!(rec.existing.outputs["out"], Digest::of(b"alpha"));
        assert_eq!(rec.conflicting.outputs["out"], Digest::of(b"beta"));

        // Subsequent GET, HEAD, and PUT (even with original e1) all return 409 Conflict.
        let get_q = agent.get(&url).call().unwrap();
        assert_eq!(get_q.status(), 409);
        assert_eq!(
            get_q
                .headers()
                .get("x-anneal-quarantined")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
        let head_q = agent.head(&url).call().unwrap();
        assert_eq!(head_q.status(), 409);
        assert_eq!(
            agent
                .put(&url)
                .send(serialize_entry(&e1).as_bytes())
                .unwrap()
                .status(),
            409
        );

        // Namespace isolation: another namespace is unaffected.
        assert_eq!(
            agent
                .put(&other_ns_url)
                .send(serialize_entry(&e1).as_bytes())
                .unwrap()
                .status(),
            200
        );

        // Aggressive LRU eviction (budget = 0) must evict normal entries but preserve quarantine!
        evict_if_over_budget(&server.state, 0).unwrap();
        assert_eq!(agent.get(&other_ns_url).call().unwrap().status(), 404);
        assert_eq!(agent.get(&url).call().unwrap().status(), 409);

        // Server restart against the same directory preserves durable quarantine.
        drop(server);
        let restarted = LoopbackServer::start(server_dir, None);
        let restarted_url = format!("{}/actions/{}", restarted.base_url, key.to_hex());
        let mut resp = agent.get(&restarted_url).call().unwrap();
        assert_eq!(resp.status(), 409);
        let persisted = parse_quarantine(&resp.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(persisted, rec);
        assert_eq!(agent.head(&restarted_url).call().unwrap().status(), 409);
        assert_eq!(
            agent
                .put(&restarted_url)
                .send(serialize_entry(&e1).as_bytes())
                .unwrap()
                .status(),
            409
        );
    }

    #[test]
    #[cfg_attr(
        all(target_os = "macos", not(feature = "loopback-tests")),
        ignore = "Seatbelt denies TCP listeners. Native CI runs this test."
    )]
    fn server_concurrent_differing_puts_quarantine_without_races() {
        let tmp = tempfile::tempdir().unwrap();
        let server = LoopbackServer::start(tmp.path().join("cache-server"), None);
        let key = Digest::of(b"server-concurrent-conflict");
        let url = format!("{}/actions/{}", server.base_url, key.to_hex());
        let body_a = serialize_entry(&entry(b"concurrent-a", CacheTier::Promotable));
        let body_b = serialize_entry(&entry(b"concurrent-b", CacheTier::Promotable));

        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let statuses: Vec<u16> = thread::scope(|scope| {
            let mut handles = Vec::new();
            for idx in 0..threads {
                let url = url.clone();
                let body = if idx % 2 == 0 {
                    body_a.clone()
                } else {
                    body_b.clone()
                };
                let barrier = Arc::clone(&barrier);
                handles.push(scope.spawn(move || {
                    let agent = http_agent();
                    barrier.wait();
                    agent
                        .put(&url)
                        .send(body.as_bytes())
                        .unwrap()
                        .status()
                        .as_u16()
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        assert!(
            statuses.contains(&200),
            "first writer must succeed: {statuses:?}"
        );
        assert!(
            statuses.contains(&409),
            "conflicting writers must get 409: {statuses:?}"
        );

        let agent = http_agent();
        let mut resp = agent.get(&url).call().unwrap();
        assert_eq!(resp.status(), 409);
        let rec = parse_quarantine(&resp.body_mut().read_to_string().unwrap()).unwrap();
        let pair = (rec.existing.outputs["out"], rec.conflicting.outputs["out"]);
        assert!(
            pair == (Digest::of(b"concurrent-a"), Digest::of(b"concurrent-b"))
                || pair == (Digest::of(b"concurrent-b"), Digest::of(b"concurrent-a"))
        );
    }

    #[test]
    #[cfg_attr(
        all(target_os = "macos", not(feature = "loopback-tests")),
        ignore = "Seatbelt denies TCP listeners. Native CI runs this test."
    )]
    fn remote_cache_client_and_serve_propagate_conflict_quarantine_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let server = LoopbackServer::start(tmp.path().join("cache-server"), None);

        let action = Action::builder("gen", ["./tool"])
            .output("out", "out.txt")
            .build();
        let key = action_digest(&action);

        let store_a = Store::open(tmp.path().join("ws-a/.anneal")).unwrap();
        let d_a = store_a.cas().put(b"output-from-a").unwrap();
        let r_a = entry(b"output-from-a", CacheTier::Promotable);
        assert_eq!(r_a.outputs["out"], d_a);
        let client_a = RemoteCache::new(RemoteCacheConfig::new(&server.base_url))
            .with_local_actions(store_a.actions().clone());
        assert!(client_a
            .upload_action(&key, &action, &r_a, store_a.cas())
            .unwrap());

        let store_b = Store::open(tmp.path().join("ws-b/.anneal")).unwrap();
        let _d_b = store_b.cas().put(b"output-from-b").unwrap();
        let r_b = entry(b"output-from-b", CacheTier::Promotable);
        let client_b = RemoteCache::new(RemoteCacheConfig::new(&server.base_url))
            .with_local_actions(store_b.actions().clone());
        let err = client_b
            .upload_action(&key, &action, &r_b, store_b.cas())
            .unwrap_err();
        assert!(err.contains(&key.to_hex()), "got: {err}");
        assert!(store_b.actions().is_quarantined(&key).unwrap());

        // Fresh consumer C hits 409 on fetch, downloads no blobs, and mirrors quarantine locally.
        let store_c = Store::open(tmp.path().join("ws-c/.anneal")).unwrap();
        let client_c = RemoteCache::new(RemoteCacheConfig::new(&server.base_url))
            .with_local_actions(store_c.actions().clone());
        let fetch_err = client_c
            .fetch_action(&key, &action, store_c.cas(), false)
            .unwrap_err();
        assert!(fetch_err.contains(&key.to_hex()), "got: {fetch_err}");
        assert!(!store_c.cas().has(&d_a));
        assert!(store_c.actions().is_quarantined(&key).unwrap());

        // Consumer C survives local ActionCache reopen and still denies remote upload/fetch.
        let reopened_c = ActionCache::open(store_c.store_root().join("actions")).unwrap();
        assert!(reopened_c.is_quarantined(&key).unwrap());
    }
}
