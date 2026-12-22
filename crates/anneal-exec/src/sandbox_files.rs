//! Host-side opens of files named by a tool running inside a sandbox.
//! Walk from the trusted working directory using pinned directory descriptors.
//! Never follow a tool-created link or truncate a file through a hard link.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Component, Path};

use rustix::fs::{mkdirat, open, openat, unlinkat, AtFlags, Mode, OFlags};
use rustix::io::Errno;

pub(crate) struct Directory(OwnedFd);

impl Directory {
    pub(crate) fn beneath(root: &Path, rel: &Path, create: bool) -> io::Result<Self> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut dir = open(root, flags, Mode::empty())?;
        for component in rel.components() {
            let Component::Normal(name) = component else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            dir = match openat(&dir, name, flags, Mode::empty()) {
                Err(Errno::NOENT) if create => {
                    match mkdirat(&dir, name, Mode::from_raw_mode(0o755)) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(e) => return Err(e.into()),
                    }
                    openat(&dir, name, flags, Mode::empty())?
                }
                other => other?,
            };
        }
        Ok(Self(dir))
    }

    fn entry(name: &OsStr) -> io::Result<&OsStr> {
        Path::new(name)
            .file_name()
            .filter(|n| *n == name)
            .ok_or_else(|| io::ErrorKind::InvalidInput.into())
    }

    pub(crate) fn read(&self, name: &OsStr) -> io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = File::from(openat(&self.0, Self::entry(name)?, flags, Mode::empty())?);
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("source is not a regular file"));
        }
        Ok(file)
    }

    pub(crate) fn replace(&self, name: &OsStr) -> io::Result<File> {
        let name = Self::entry(name)?;
        match unlinkat(&self.0, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(e) => return Err(e.into()),
        }
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        Ok(openat(&self.0, name, flags, Mode::from_raw_mode(0o600))?.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::symlink;

    #[test]
    fn replacing_a_dependency_file_does_not_modify_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Directory::beneath(tmp.path(), Path::new("target/deps"), true).unwrap();
        let output = tmp.path().join("target/deps/lib.d");
        let original = tmp.path().join("existing");
        fs::write(&original, "existing").unwrap();
        symlink(&original, &output).unwrap();
        assert!(dir.read("lib.d".as_ref()).is_err());
        for name in ["", "../existing", "x/y", ".", "..", "/absolute", "x/"] {
            assert!(dir.replace(name.as_ref()).is_err());
        }
        dir.replace("lib.d".as_ref())
            .unwrap()
            .write_all(b"new")
            .unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"new");
        fs::remove_file(&output).unwrap();
        fs::hard_link(&original, &output).unwrap();
        dir.replace("lib.d".as_ref())
            .unwrap()
            .write_all(b"new")
            .unwrap();
        assert_eq!(fs::read(&original).unwrap(), b"existing");
    }

    #[test]
    fn refuses_linked_ancestors_and_keeps_an_open_directory_pinned() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let dir = Directory::beneath(cwd, Path::new("target"), true).unwrap();
        fs::rename(cwd.join("target"), cwd.join("saved")).unwrap();
        symlink(cwd, cwd.join("target")).unwrap();
        assert!(Directory::beneath(cwd, Path::new("target/debug"), true).is_err());
        assert!(Directory::beneath(cwd, Path::new("saved/.."), false).is_err());
        dir.replace("lib.d".as_ref()).unwrap();
        assert!(!cwd.join("lib.d").exists());
        assert!(cwd.join("saved/lib.d").is_file());
    }
}
