// SPDX-License-Identifier: GPL-2.0

//! ChaCha20, Poly1305 and SHA-256: RustCrypto's, with the traits they're
//! called by - and finish_unpadded(), the kernel's Poly1305 finish, which the
//! crate has only by value.

pub use chacha20::ChaCha20;
pub use chacha20::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
pub use poly1305::{Block, Poly1305};
pub use poly1305::universal_hash::{KeyInit, UniversalHash};
pub use sha2::{Digest, Sha256};

pub trait FinishUnpadded {
    fn finish_unpadded(&mut self, data: &[u8]) -> poly1305::Tag;
}

impl FinishUnpadded for Poly1305 {
    fn finish_unpadded(&mut self, data: &[u8]) -> poly1305::Tag {
        self.clone().compute_unpadded(data)
    }
}
