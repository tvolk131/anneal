"""Prepare pinned Hermit sources for Anneal's empty /sys sandbox."""

import hashlib
from pathlib import Path
import sys
import tarfile


def prepare(root: Path, archive: Path) -> None:
    # The dependency and its checksum come from the verified Hermit lockfile.
    lock = root / "Cargo.lock"
    text = lock.read_text()
    package = 'name = "reverie-process"\nversion = "0.5.0"\n'
    registry = 'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    entry = package + registry + f'checksum = "{digest}"\n'
    if text.count(entry) != 1:
        raise SystemExit("reverie-process 0.5.0 checksum does not match Hermit's lockfile")
    with tarfile.open(archive, "r:gz") as src:
        src.extractall(root, filter="data")
    source = root / "reverie-process-0.5.0/src/container.rs"
    code = source.read_text()
    old = 'self.mount(Mount::sysfs("/sys"));'
    # Upstream hides host network interfaces by overmounting /sys. In a sealed
    # Anneal guest it is absent already. Retain both namespaces and loopback.
    new = '''self.namespace |= Namespace::MOUNT;
            if std::path::Path::new("/sys").try_exists().expect("checking /sys") {
                self.mount(Mount::sysfs("/sys"));
            }'''
    if code.count(old) != 1:
        raise SystemExit("unexpected Reverie network namespace setup")
    source.write_text(code.replace(old, new))
    with (root / "Cargo.toml").open("a") as manifest:
        manifest.write('\n[patch.crates-io]\nreverie-process = { path = "reverie-process-0.5.0" }\n')
    lock.write_text(text.replace(entry, package))


if __name__ == "__main__":
    prepare(Path(sys.argv[1]), Path(sys.argv[2]))
