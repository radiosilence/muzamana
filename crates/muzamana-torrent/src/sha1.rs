//! SHA-1, which BitTorrent checks pieces and names torrents with.
//!
//! Every byte a transfer moves is hashed at least once on each side. AWS-LC,
//! linked already for TLS, has vector implementations for CPUs without SHA
//! extensions, where the RustCrypto crate falls back to portable code: on an
//! Intel Coffee Lake that is 920 MB/s against 550 MB/s a core. With SHA
//! extensions the two are equal.

use aws_lc_rs::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY, digest};

/// The SHA-1 digest of `data`.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    digest(&SHA1_FOR_LEGACY_USE_ONLY, data)
        .as_ref()
        .try_into()
        .expect("a SHA-1 digest is 20 bytes")
}

/// SHA-1 of data that comes in parts, such as a piece's blocks where they
/// were received.
pub struct Sha1(Context);

impl Sha1 {
    pub fn new() -> Sha1 {
        Sha1(Context::new(&SHA1_FOR_LEGACY_USE_ONLY))
    }

    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    pub fn finish(self) -> [u8; 20] {
        self.0.finish().as_ref().try_into().expect("a SHA-1 digest is 20 bytes")
    }
}

impl Default for Sha1 {
    fn default() -> Sha1 {
        Sha1::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hex;

    #[test]
    fn matches_the_standard_vectors() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(hex(&sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        let million = vec![b'a'; 1_000_000];
        assert_eq!(hex(&sha1(&million)), "34aa973cd4c4daa4f61eeb2bdbad27316534016f");
    }

    #[test]
    fn parts_hash_as_the_whole() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i * 7) as u8).collect();
        let mut h = Sha1::new();
        for part in data.chunks(16_384) {
            h.update(part);
        }
        assert_eq!(h.finish(), sha1(&data));
    }
}
