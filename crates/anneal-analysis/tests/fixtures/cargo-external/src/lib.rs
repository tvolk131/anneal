use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Deserialize, Serialize)]
struct Entry {
    name: String,
}

pub fn report() -> String {
    let revision = include!(concat!(env!("OUT_DIR"), "/revision.rs"));
    let entry: Entry = toml::from_str(include_str!("../entry.toml")).unwrap();
    assert!(Regex::new("^[a-z]+$").unwrap().is_match(&entry.name));
    let digest: String = Sha256::digest(entry.name.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!(
        "{revision}:{}:{digest}",
        serde_json::to_string(&entry).unwrap()
    )
}
