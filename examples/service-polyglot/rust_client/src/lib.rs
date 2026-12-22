use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

pub fn request(sock: &str, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = UnixStream::connect(sock).expect("connect to kv service socket");
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(raw.as_bytes()).expect("write request");
    let mut resp = String::new();
    stream.read_to_string(&mut resp).expect("read response");
    let (head, resp_body) = resp.split_once("\r\n\r\n").expect("valid http response");
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, resp_body.to_owned())
}

#[cfg(test)]
mod tests {
    use super::request;

    #[test]
    fn unit_reads_seeded_fixture() {
        let sock = std::env::var("KV_SOCKET").expect("KV_SOCKET exported by //server:kv");
        assert_eq!(
            request(&sock, "GET", "/kv/welcome", ""),
            (200, "hello-from-fixture".to_owned())
        );
    }
}
