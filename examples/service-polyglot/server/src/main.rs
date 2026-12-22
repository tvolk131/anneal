use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let sock = args
        .windows(2)
        .find(|w| w[0] == "--sock")
        .map(|w| w[1].clone())
        .expect("usage: kv-server --sock <path>");
    let state_dir = std::env::var("ANNEAL_SERVICE_STATE_DIR")
        .map(PathBuf::from)
        .expect("ANNEAL_SERVICE_STATE_DIR must be set");
    std::fs::create_dir_all(&state_dir).expect("create state dir");

    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).expect("bind unix socket");
    let mut store: BTreeMap<String, String> = BTreeMap::new();

    for incoming in listener.incoming() {
        let Ok(mut stream) = incoming else {
            continue;
        };
        handle(&mut stream, &mut store);
    }
}

fn handle(stream: &mut UnixStream, store: &mut BTreeMap<String, String>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end;
    loop {
        let Ok(n) = stream.read(&mut chunk) else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
    }

    while buf.len() < header_end + content_len {
        let Ok(n) = stream.read(&mut chunk) else {
            return;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).into_owned();

    let (status, reason, resp_body) = match (method, path) {
        ("GET", "/healthz") => (200, "OK", "ok".to_owned()),
        ("GET", p) if p.starts_with("/kv/") => {
            let key = &p[4..];
            match store.get(key) {
                Some(v) => (200, "OK", v.clone()),
                None => (404, "Not Found", "missing".to_owned()),
            }
        }
        ("POST", p) if p.starts_with("/kv/") => {
            let key = p[4..].to_owned();
            store.insert(key, body);
            (200, "OK", "stored".to_owned())
        }
        _ => (404, "Not Found", "not-found".to_owned()),
    };

    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
        resp_body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}
