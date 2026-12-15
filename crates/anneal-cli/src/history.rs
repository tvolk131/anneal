//! Small worktree-local records. Writers hold the workspace lock. Readers
//! (including standalone explain) may open the last complete record at any time.
use std::fs;
use std::io::{self, Write};
use std::path::Path;

pub fn save(
    path: &Path,
    previous: Option<&[u8]>,
    record: &impl serde::Serialize,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(record)?;
    if previous == Some(bytes.as_slice()) {
        return Ok(());
    }
    let dir = path.parent().expect("history file has a parent directory");
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&bytes)?;
    tmp.persist(path)?;
    Ok(())
}
