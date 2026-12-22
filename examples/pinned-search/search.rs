//! Small line protocol for exercising the pinned library through a real process.
use aho_corasick::AhoCorasick;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;

fn main() -> io::Result<()> {
    let socket = PathBuf::from(std::env::var_os("ANNEAL_SERVICE_SOCK").unwrap());
    let search = AhoCorasick::new(["apple", "pear", "plum"]).unwrap();
    let listener = UnixListener::bind(socket)?;
    for client in listener.incoming() {
        let mut client = client?;
        let mut line = String::new();
        if BufReader::new(&client).read_line(&mut line)? != 0 {
            writeln!(client, "{}", search.find_iter(&line).count())?;
        }
    }
    Ok(())
}
