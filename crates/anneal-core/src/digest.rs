//! Content digests — the identity of every artifact (§1.5 content-addressing).

use std::fmt;

use sha2::{Digest as _, Sha256, Sha512};

/// A content address: the SHA-256 of some bytes.
///
/// Content-addressing is the single mechanism behind caching, deduplication, and
/// reproducibility (§1.5), so this is the most pervasive vocabulary type. The inner
/// bytes are private. Hash content with [`Digest::of`] or decode an expected
/// address from its hex or fixed-width binary representation. Either wire
/// format still requires verification against the actual content.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Digest([u8; 32]);

impl Digest {
    /// The content address of `bytes`.
    pub fn of(bytes: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let out = hasher.finalize();
        let mut buf = [0u8; 32];
        buf.copy_from_slice(&out);
        Digest(buf)
    }

    /// Decode the fixed-width SHA-256 field of a binary manifest.
    /// Like [`Self::from_hex`], this parses an address without hashing its
    /// representation. The array type enforces the encoded length.
    pub fn from_sha256_bytes(encoded: [u8; 32]) -> Self {
        Self(encoded)
    }

    /// Parse a 64-character lowercase/uppercase hex string.
    pub fn from_hex(s: &str) -> Result<Self, DigestParseError> {
        if s.len() != 64 {
            return Err(DigestParseError::BadLength(s.len()));
        }
        let bytes = s.as_bytes();
        let mut buf = [0u8; 32];
        for (i, slot) in buf.iter_mut().enumerate() {
            let hi = hex_nibble(bytes[2 * i])?;
            let lo = hex_nibble(bytes[2 * i + 1])?;
            *slot = (hi << 4) | lo;
        }
        Ok(Digest(buf))
    }

    /// The 64-character lowercase hex representation.
    pub fn to_hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for b in &self.0 {
            // Two lowercase hex digits per byte.
            const HEX: &[u8; 16] = b"0123456789abcdef";
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 0xf) as usize] as char);
        }
        s
    }

    /// The raw 32 hash bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Incremental SHA-256 hasher that produces a [`Digest`] without buffering an
/// entire stream in memory.
#[derive(Default)]
pub struct DigestHasher(Sha256);

impl DigestHasher {
    /// Start a fresh SHA-256 hash stream.
    pub fn new() -> Self {
        DigestHasher(Sha256::new())
    }

    /// Feed a chunk of bytes into the hasher.
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    /// Consume the hasher and return the resulting [`Digest`].
    pub fn finalize(self) -> Digest {
        let out = self.0.finalize();
        let mut buf = [0u8; 32];
        buf.copy_from_slice(&out);
        Digest(buf)
    }
}

fn hex_nibble(c: u8) -> Result<u8, DigestParseError> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        other => Err(DigestParseError::BadChar(other as char)),
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Short form keeps logs readable; full form is available via Display.
        write!(f, "Digest({}…)", &self.to_hex()[..12])
    }
}

/// Failure parsing a [`Digest`] from hex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigestParseError {
    /// Expected 64 hex characters; found this many.
    BadLength(usize),
    /// Encountered a non-hex character.
    BadChar(char),
}

/// A SHA-512 digest, used for Subresource Integrity (`sha512-<base64>`) fixed-output
/// pins such as npm / `pnpm-lock.yaml` package tarballs.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Sha512Digest([u8; 64]);

impl Sha512Digest {
    /// Compute the SHA-512 digest of `bytes`.
    pub fn of(bytes: &[u8]) -> Self {
        let mut hasher = Sha512::new();
        hasher.update(bytes);
        let out = hasher.finalize();
        let mut buf = [0u8; 64];
        buf.copy_from_slice(&out);
        Sha512Digest(buf)
    }

    /// Parse an SRI string of the form `sha512-<standard-base64>`.
    pub fn from_sri(s: &str) -> Result<Self, String> {
        let b64 = s
            .strip_prefix("sha512-")
            .ok_or_else(|| format!("expected `sha512-...` SRI integrity, got {s:?}"))?;
        let decoded = decode_base64(b64)?;
        if decoded.len() != 64 {
            return Err(format!(
                "sha512 SRI decoded to {} bytes, expected 64",
                decoded.len()
            ));
        }
        let mut buf = [0u8; 64];
        buf.copy_from_slice(&decoded);
        Ok(Sha512Digest(buf))
    }

    pub fn as_bytes(&self) -> &[u8; 64] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        let mut s = String::with_capacity(128);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for b in &self.0 {
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 0xf) as usize] as char);
        }
        s
    }
}

impl fmt::Display for Sha512Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Sha512Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sha512Digest({}…)", &self.to_hex()[..12])
    }
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !bytes.len().is_multiple_of(4) {
        return Err(format!("invalid base64 length {}", bytes.len()));
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.as_chunks::<4>().0 {
        let v0 = b64_val(chunk[0])?;
        let v1 = b64_val(chunk[1])?;
        out.push((v0 << 2) | (v1 >> 4));
        if chunk[2] != b'=' {
            let v2 = b64_val(chunk[2])?;
            out.push((v1 << 4) | (v2 >> 2));
            if chunk[3] != b'=' {
                let v3 = b64_val(chunk[3])?;
                out.push((v2 << 6) | v3);
            }
        } else if chunk[3] != b'=' {
            return Err("invalid base64 padding".to_owned());
        }
    }
    Ok(out)
}

fn b64_val(b: u8) -> Result<u8, String> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        other => Err(format!("invalid base64 byte {other:#x}")),
    }
}

impl fmt::Display for DigestParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DigestParseError::BadLength(n) => {
                write!(f, "expected 64 hex characters, found {n}")
            }
            DigestParseError::BadChar(c) => write!(f, "invalid hex character {c:?}"),
        }
    }
}

impl std::error::Error for DigestParseError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn of_is_stable_and_distinguishing() {
        assert_eq!(Digest::of(b"hello"), Digest::of(b"hello"));
        assert_ne!(Digest::of(b"hello"), Digest::of(b"world"));
    }

    #[test]
    fn known_vector() {
        // SHA-256 of the empty string.
        assert_eq!(
            Digest::of(b"").to_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn hex_round_trip() {
        let d = Digest::of(b"some content");
        assert_eq!(Digest::from_hex(&d.to_hex()).unwrap(), d);
        assert_eq!(Digest::from_sha256_bytes(*d.as_bytes()), d);
    }

    #[test]
    fn from_hex_rejects_bad_input() {
        assert_eq!(Digest::from_hex("abc"), Err(DigestParseError::BadLength(3)));
        let mut bad = "a".repeat(64);
        bad.replace_range(0..1, "z");
        assert_eq!(Digest::from_hex(&bad), Err(DigestParseError::BadChar('z')));
    }

    #[test]
    fn sha512_sri_round_trips_and_matches_of() {
        let expected = Sha512Digest::of(b"hello");
        let sri = "sha512-m3HSJL1i83hdltRq0+o9czGb+8KJDKra4t/3JRlnPKcjI8PZm6XBHXx6zG4UuMXaDEZjR1wuXDre9G9zvN7AQw==";
        let parsed = Sha512Digest::from_sri(sri).unwrap();
        assert_eq!(parsed, expected);
        assert!(Sha512Digest::from_sri("sha256-abc").is_err());
        assert!(Sha512Digest::from_sri("sha512-notvalid").is_err());
    }
}
