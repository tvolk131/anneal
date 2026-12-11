//! `anneal cache serve`: built-in disk-backed HTTP remote cache server.
//!
//! Speaks the exact content-addressed protocol expected by
//! `anneal_exec::RemoteCache`:
//!
//! - `GET | HEAD | PUT /[<namespace>/]blobs/<64-hex>`
//! - `GET | HEAD | PUT /[<namespace>/]actions/<64-hex>`
//! - `GET /healthz`
//!
//! Security & durability invariants:
//! - Optional bearer token auth (`--bearer-token` or `ANNEAL_CACHE_SERVER_TOKEN`).
//! - Optional `--read-only` mode (rejects `PUT` with `403 Forbidden`).
//! - Streaming disk I/O for both `GET` and `PUT` (no full-blob RAM buffering).
//! - SHA-256 verification on every blob `PUT` before atomic rename into place.
//! - Optional `--max-bytes` oldest-first LRU disk eviction.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

use anneal_core::{Digest, DigestHasher};

use crate::cache::{format_bytes, parse_byte_size};

const MAX_BLOB_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_ACTION_BYTES: u64 = 1024 * 1024;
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
    active_conns: AtomicUsize,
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

    let state = Arc::new(ServerState {
        dir: opts.dir,
        bearer_token,
        read_only: opts.read_only,
        max_bytes,
        evict_lock: Mutex::new(()),
        active_conns: AtomicUsize::new(0),
    });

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
                thread::sleep(Duration::from_millis(20));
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
    let hex = route.digest.to_hex();
    let shard = &hex[..2];
    let kind_dir = match route.kind {
        ObjectKind::Blob => "blobs",
        ObjectKind::Action => "actions",
    };
    match &route.namespace {
        Some(ns) => root
            .join("ns")
            .join(ns)
            .join(kind_dir)
            .join(shard)
            .join(hex),
        None => root.join("default").join(kind_dir).join(shard).join(hex),
    }
}

fn handle_connection(mut stream: TcpStream, state: &ServerState) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line)? == 0 {
        return Ok(());
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("/");

    let mut content_length: Option<u64> = None;
    let mut auth_header: Option<String> = None;
    let mut header_count = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        header_count += 1;
        if header_count > 128 {
            return write_simple(&mut stream, 431, "Request Header Fields Too Large", "");
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<u64>().ok();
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
        if auth_header.as_deref() != Some(expected.as_str()) {
            return write_simple(&mut stream, 401, "Unauthorized", "unauthorized\n");
        }
    }

    let path = object_path(&state.dir, &route);
    match method {
        "HEAD" => match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    meta.len()
                );
                stream.write_all(header.as_bytes())?;
                stream.flush()
            }
            _ => write_simple(&mut stream, 404, "Not Found", ""),
        },
        "GET" => match File::open(&path) {
            Ok(mut file) => {
                let len = file.metadata()?.len();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(header.as_bytes())?;
                io::copy(&mut file, &mut stream)?;
                stream.flush()
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                write_simple(&mut stream, 404, "Not Found", "")
            }
            Err(_) => write_simple(&mut stream, 500, "Internal Server Error", ""),
        },
        "PUT" => {
            if state.read_only {
                return write_simple(&mut stream, 403, "Forbidden", "read-only cache\n");
            }
            let Some(len) = content_length else {
                return write_simple(
                    &mut stream,
                    411,
                    "Length Required",
                    "missing Content-Length\n",
                );
            };
            let max_len = match route.kind {
                ObjectKind::Blob => MAX_BLOB_BYTES,
                ObjectKind::Action => MAX_ACTION_BYTES,
            };
            if len > max_len {
                return write_simple(&mut stream, 413, "Payload Too Large", "payload too large\n");
            }
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let nonce = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
            let tmp = path.with_file_name(format!(".tmp.{}.{nonce}", std::process::id()));

            let write_res = (|| -> io::Result<Digest> {
                let mut out = File::create(&tmp)?;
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
                    if route.kind == ObjectKind::Blob {
                        hasher.update(&buf[..n]);
                    }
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
                    return write_simple(&mut stream, 400, "Bad Request", "incomplete body\n");
                }
            };

            if route.kind == ObjectKind::Blob && actual != route.digest {
                let _ = fs::remove_file(&tmp);
                return write_simple(
                    &mut stream,
                    400,
                    "Bad Request",
                    "blob SHA-256 digest mismatch\n",
                );
            }

            if fs::rename(&tmp, &path).is_err() {
                let _ = fs::remove_file(&tmp);
                if !path.exists() {
                    return write_simple(&mut stream, 500, "Internal Server Error", "");
                }
            }

            if let Some(budget) = state.max_bytes {
                let _ = evict_if_over_budget(state, budget);
            }

            write_simple(&mut stream, 200, "OK", "")
        }
        _ => write_simple(&mut stream, 405, "Method Not Allowed", ""),
    }
}

fn write_simple(stream: &mut TcpStream, code: u16, reason: &str, body: &str) -> io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

/// Oldest-first LRU eviction across all stored objects when total size exceeds `budget`.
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
        if fs::remove_file(&path).is_ok() {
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
        if name.to_string_lossy().starts_with(".tmp.") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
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
    use super::{parse_route, valid_namespace, ObjectKind};
    use anneal_core::Digest;

    #[test]
    fn route_parser_handles_default_namespaced_healthz_and_rejects_traversal() {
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

        assert!(parse_route(&format!("/../blobs/{hex}")).is_err());
        assert!(parse_route("/blobs/not-a-digest").is_err());
        assert!(!valid_namespace(".."));
        assert!(!valid_namespace("a/b"));
    }
}
