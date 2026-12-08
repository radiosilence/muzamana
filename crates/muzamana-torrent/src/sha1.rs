//! SHA-1, which BitTorrent checks pieces and names torrents with.
//!
//! Every byte a transfer moves is hashed at least once on each side. AWS-LC,
//! linked already for TLS, has vector implementations for CPUs without SHA
//! extensions, where the RustCrypto crate falls back to portable code: on an
//! Intel Coffee Lake that is 920 MB/s against 550 MB/s a core. With SHA
//! extensions the two are equal.

use aws_lc_rs::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};

/// The SHA-1 digest of `data`.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    digest(&SHA1_FOR_LEGACY_USE_ONLY, data)
        .as_ref()
        .try_into()
        .expect("a SHA-1 digest is 20 bytes")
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
}
