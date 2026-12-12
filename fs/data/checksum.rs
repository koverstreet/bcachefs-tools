// SPDX-License-Identifier: GPL-2.0

//! Checksums and encryption - data/checksum.c, in Rust - and the key they're
//! under.
//!
//! A checksum is computed by a CsumState, over its data's pieces in order - a
//! buffer, or a bio's chunks: a crc's seed, xxhash's state, or a Poly1305
//! MAC's, an encryption type's checksum. Encryption is ChaCha20 under the
//! filesystem's key: its own inverse. The MAC is keyed by ChaCha20 under the
//! same key, from the nonce with NONCE_POLY set. The primitives are the
//! kernel's lib/crypto, xxhash and crcs - in userspace include/'s, the crypto
//! RustCrypto's, which the kernel's is called as.
//!
//! A nonce is four little-endian words, on-disk format: decrypting takes the
//! nonce the data was encrypted with. The top bits of the last are its
//! domain, what's encrypted with it, so that btree nodes, journal entries and
//! extents never share one; the first counts ChaCha20 blocks, which add()
//! advances. A domain's nonce is made where its structure is: bset::nonce()
//! in btree/read.rs, jset::nonce() in journal/read.rs, extent_nonce() in
//! data/ptrs.rs. C has its own in data/checksum.h: BCH_NONCE_*, nonce_add().
//!
//! The key is in the superblock's crypt section, encrypted under the user's
//! key unless no passphrase was ever set - the user's derived from the
//! passphrase by scrypt, its parameters in the section. At mount it's
//! decrypted with the user's key: handed to us at mount, or found in
//! the keyring under "bcachefs:<uuid>", or, in userspace, from a passphrase
//! prompted for.

use core::borrow::Borrow;

use crate::btree::bkey::ValidateFlags;
use crate::sb_err_on;
use crate::data::extents::ExtentCrcUnpacked;
use crate::opts::IoOpts;
use crate::util::{vstructs::{plain_bytes, Unvalidated, Validated, VStruct}, Printbuf};
use crate::errcode::{Errcode, BchError};
use crate::fs::Fs;
use crate::sb::io::{SbFieldOps, SbResize};
use crate::types::{Le32, Le64};
use crate::c;
use crate::os::{bio::BioRange, checksum::{Checksum, Crc32c, Crc64, Xxh64}};
use crate::format::{Bversion, Nonce, Csum, EncryptedKey, Key, Sb,
    SbFieldCrypt, SbFieldCryptWhole, CsumOpt, CsumType, KdfType};
// a glob: userspace's are RustCrypto's, called through their traits
use crate::os::{crypto::*, keyring};

// ── Nonces ───────────────────────────────────────────────────────────────

/// ChaCha20's block, in bytes: what a nonce's first word counts.
pub const CHACHA_BLOCK_SIZE: u32 = 64;

/// The domains, in a nonce's last word.
pub const NONCE_EXTENT:	u32 = 1 << 28;
pub const NONCE_BTREE:	u32 = 2 << 28;
pub const NONCE_JOURNAL:	u32 = 3 << 28;
pub const NONCE_POLY:	u32 = 1 << 31;

/// The nonce @offset bytes further into its stream - a whole number of
/// ChaCha20 blocks: C's nonce_add().
impl core::ops::Add<u32> for Nonce {
    type Output = Self;

    fn add(mut self, offset: u32) -> Self {
        debug_assert!(offset % CHACHA_BLOCK_SIZE == 0,
                      "nonce offset {offset}: not a whole number of ChaCha20 blocks");
        self.d[0] = Le32::new(self.d[0].get().wrapping_add(offset / CHACHA_BLOCK_SIZE));
        self
    }
}

// ── Checksums ────────────────────────────────────────────────────────────

/// crypto/poly1305.h's, in bytes.
const POLY1305_KEY_SIZE: usize = 32;
const POLY1305_BLOCK_SIZE: usize = 16;

/// A checksum being computed, over its data's pieces in order, and
/// Poly1305's alongside. A crc is its value so far
/// and what that's XORed with at the end: all ones for the _nonzero types,
/// which start there too.
enum CsumState {
    /// none, and a type this version doesn't know: zero, or a merge's seed
    None(u64),
    Crc32c { crc: Crc32c, xor: u32 },
    Crc64 { crc: Crc64, xor: u64 },
    Xxhash(Xxh64),
    /// Given whole blocks, so the bytes short of one held back; and how many
    /// bytes of its digest the type keeps
    Poly1305 { mac: Poly1305, buf: [u8; POLY1305_BLOCK_SIZE], buffered: usize, bytes: usize },
}

impl CsumState {
    /// An encryption type's is keyed by @fs's key: panics without one.
    fn new(fs: Option<&Fs>, ty: CsumType, mut nonce: Nonce) -> Self {
        use crate::format::CsumType as t;
        match ty {
            t::crc32c          => CsumState::Crc32c { crc: Crc32c::new(0), xor: 0 },
            t::crc32c_nonzero  => CsumState::Crc32c { crc: Crc32c::new(u32::MAX), xor: u32::MAX },
            t::crc64           => CsumState::Crc64 { crc: Crc64::new(0), xor: 0 },
            t::crc64_nonzero   => CsumState::Crc64 { crc: Crc64::new(u64::MAX), xor: u64::MAX },
            t::xxhash          => CsumState::Xxhash(Xxh64::new(0)),
            t::chacha20_poly1305_80 | t::chacha20_poly1305_128 => {
                let fs = fs.expect("an encryption type's checksum, with no filesystem for its key");
                let mut key = [0u8; POLY1305_KEY_SIZE];
                nonce.d[3] = Le32::new(nonce.d[3].get() ^ NONCE_POLY);
                // as C's, with a key it hasn't - all zeroes - though callers
                // check valid() first
                let unset = Key::default();
                chacha20(fs.encryption_key().unwrap_or(&unset), nonce, &mut key);

                CsumState::Poly1305 {
                    mac:      Poly1305::new((&key).into()),
                    buf:      [0; POLY1305_BLOCK_SIZE],
                    buffered: 0,
                    bytes:    ty.bytes().expect("an encryption type's size") as usize,
                }
            }
            _ => CsumState::None(0),
        }
    }

    /// A merge's: the checksum merged onto.
    fn seed(&mut self, v: u64) {
        match self {
            CsumState::None(seed) => *seed = v,
            CsumState::Crc32c { crc, .. } => *crc = Crc32c::new(v as u32),
            CsumState::Crc64 { crc, .. } => *crc = Crc64::new(v),
            _ => unreachable!("seeding a checksum that doesn't merge"),
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            CsumState::None(_) => {}
            CsumState::Crc32c { crc, .. } => crc.update(data),
            CsumState::Crc64 { crc, .. } => crc.update(data),
            CsumState::Xxhash(h) => h.update(data),
            CsumState::Poly1305 { mac, buf, buffered, .. } => {
                let mut data = data;
                if *buffered != 0 {
                    let n = data.len().min(buf.len() - *buffered);
                    buf[*buffered..][..n].copy_from_slice(&data[..n]);
                    *buffered += n;
                    data = &data[n..];
                    if *buffered < buf.len() {
                        return;
                    }
                    mac.update(&[Block::from(*buf)]);
                }
                let (blocks, rest) = Block::slice_as_chunks(data);
                mac.update(blocks);
                buf[..rest.len()].copy_from_slice(rest);
                *buffered = rest.len();
            }
        }
    }

    fn finish(&mut self) -> Csum {
        let lo = match self {
            CsumState::None(seed) => *seed,
            CsumState::Crc32c { crc, xor } => u64::from(crc.finalize() ^ *xor),
            CsumState::Crc64 { crc, xor } => crc.finalize() ^ *xor,
            CsumState::Xxhash(h) => h.finalize(),
            CsumState::Poly1305 { mac, buf, buffered, bytes } => {
                let tag = mac.finish_unpadded(&buf[..*buffered]);
                let mut ret = Csum::default();
                crate::util::vstructs::plain_bytes_mut(&mut ret)[..*bytes].copy_from_slice(&tag[..*bytes]);
                return ret;
            }
        };
        Csum { lo: Le64::new(lo), hi: Le64::new(0) }
    }
}

/// The checksum of vstruct @v whose first field is its checksum: of all of it
/// after that field - C's csum_vstruct(). @fs for an encryption type's key.
pub fn csum_vstruct<T: VStruct + ?Sized>(fs: Option<&Fs>, ty: CsumType, nonce: Nonce,
                                         v: &T) -> Csum {
    checksum(fs, ty, nonce, &v.as_bytes()[size_of::<Csum>()..])
}

/// @data's checksum: Fs::checksum()'s, and checksum_unkeyed()'s. Not inlined,
/// as checksum_range(): a CsumState is hundreds of bytes, which would sit in
/// its callers' frames - btree node writes, deep in a commit - for all they
/// call after.
#[inline(never)]
fn checksum(fs: Option<&Fs>, ty: CsumType, nonce: Nonce, data: &[u8]) -> Csum {
    let mut csum = CsumState::new(fs, ty, nonce);
    csum.update(data);
    csum.finish()
}

/// checksum() of @r's data, then @zeroes zero bytes. Not inlined: a CsumState
/// is hundreds of bytes, and the write path, where it's called from, is deep.
#[inline(never)]
fn checksum_range<V: Borrow<c::bio_vec>>(fs: Option<&Fs>, ty: CsumType, nonce: Nonce, r: BioRange<'_, V>,
                                         zeroes: usize) -> Csum {
    let mut csum = CsumState::new(fs, ty, nonce);
    for chunk in r {
        chunk.with_mapped(|p, len| csum.update(unsafe { core::slice::from_raw_parts(p, len) }));
    }
    csum.update(&[0; size_of::<u64>()][..zeroes]);
    csum.finish()
}

impl CsumType {
    /// Whether it's an encryption type.
    pub fn is_encryption(self) -> bool {
        matches!(self, CsumType::chacha20_poly1305_80 |
                       CsumType::chacha20_poly1305_128)
    }

    /// Its checksum's size in bytes - None for a type this version doesn't
    /// know: bch_crc_bytes[].
    pub fn bytes(self) -> Option<u32> {
        Some(match self {
            CsumType::none                  => 0,
            CsumType::crc32c_nonzero |
            CsumType::crc32c                => 4,
            CsumType::crc64_nonzero |
            CsumType::crc64 |
            CsumType::xxhash                => 8,
            CsumType::chacha20_poly1305_80  => 10,
            CsumType::chacha20_poly1305_128 => 16,
            _ => return None,
        })
    }

    /// Whether checksums of two adjacent ranges combine into the whole's, so
    /// an extent with it can merge:
    pub fn mergeable(self) -> bool {
        matches!(self, CsumType::none |
                       CsumType::crc32c |
                       CsumType::crc64)
    }

    /// Whether @fs can use it - a type this version knows, and an encryption
    /// type only with the key loaded.
    pub fn valid(self, fs: &Fs) -> bool {
        self.known().is_some() && (!self.is_encryption() || fs.encryption_key().is_some())
    }

    /// @data's checksum, of a type that takes no key - nor so a nonce, or a
    /// filesystem. Not an encryption type's.
    pub fn checksum_unkeyed(self, data: &[u8]) -> Csum {
        assert!(!self.is_encryption(), "an unkeyed checksum, of encryption type {}", self.0);
        checksum(None, self, Nonce::default(), data)
    }

    /// checksum_unkeyed() of @r's data, then @zeroes zero bytes - fewer than a
    /// u64's: what it's padded to.
    pub fn checksum_unkeyed_range(self, r: BioRange<'_>, zeroes: usize) -> Csum {
        assert!(!self.is_encryption(), "an unkeyed checksum, of encryption type {}", self.0);
        checksum_range(None, self, Nonce::default(), r, zeroes)
    }

    /// The checksum of a range whose two halves checksum to @a and @b, @b
    /// @b_len bytes: a crc of b_len zeroes on top of @a, XOR @b. Panics on a
    /// type that isn't mergeable().
    pub fn merge(self, a: Csum, b: Csum, b_len: usize) -> Csum {
        assert!(self.mergeable(), "merging checksums of type {self}, which don't merge");
        static ZEROES: [u8; 4096] = [0; 4096];

        let mut csum = CsumState::new(None, self, Nonce::default());
        csum.seed(a.lo.get());
        let mut left = b_len;
        while left != 0 {
            let n = left.min(ZEROES.len());
            csum.update(&ZEROES[..n]);
            left -= n;
        }
        let lo = csum.finish().lo.get();
        Csum { lo: Le64::new(lo ^ b.lo.get()), hi: Le64::new(a.hi.get() ^ b.hi.get()) }
    }
}

impl Csum {
    /// As many of its bytes as a @ty checksum has, in hex - all 16, for a
    /// type this version doesn't know.
    pub fn to_text(&self, out: &mut Printbuf, ty: CsumType) {
        let bytes = crate::util::vstructs::plain_bytes(self);
        for b in &bytes[..ty.bytes().unwrap_or(16) as usize] {
            write!(out, "{b:02x}");
        }
    }
}

pub fn csum_err_msg(out: &mut Printbuf, ty: CsumType, expected: Csum, got: Csum) {
    write!(out, "checksum error, type {ty}: got ");
    got.to_text(out, ty);
    write!(out, " should be ");
    expected.to_text(out, ty);
}

impl CsumOpt {
    /// The checksum type it writes, for data or metadata - metadata's crcs
    /// are the nonzero variants. An unknown opt is an incompat feature, so
    /// warned about, and crc32c.
    pub fn to_type(self, fs: &Fs, data: bool) -> CsumType {
        use crate::format::CsumOpt as o;
        use crate::format::CsumType as t;
        match self {
            o::none   => t::none,
            o::crc32c => if data { t::crc32c } else { t::crc32c_nonzero },
            o::crc64  => if data { t::crc64 } else { t::crc64_nonzero },
            o::xxhash => t::xxhash,
            _ => {
                crate::warn_once!(true, fs, "unknown checksum opt {}", self.0);
                if data { t::crc32c } else { t::crc32c_nonzero }
            }
        }
    }
}

impl Fs {
    /// The checksum type data written with @opts gets - none for nocow, which
    /// can't checksum what it overwrites in place, and encrypted on an
    /// encrypted filesystem. Data rewritten - @existing its checksum type now
    /// - stays encrypted if it was: a nocow file's data from before it was
    /// nocow is never written out in plaintext.
    pub fn data_checksum_type(&self, opts: &IoOpts, existing: Option<CsumType>) -> CsumType {
        let ty = if opts.nocow {
            CsumType::none
        } else if self.sb.encryption_type.get() != 0 {
            if self.opts().wide_macs.get() {
                CsumType::chacha20_poly1305_128
            } else {
                CsumType::chacha20_poly1305_80
            }
        } else {
            opts.data_checksum.to_type(self, true)
        };

        match existing {
            Some(e) if e.is_encryption() && !ty.is_encryption() => e,
            _ => ty,
        }
    }

    pub fn meta_checksum_type(&self) -> CsumType {
        if self.sb.encryption_type.get() != 0 {
            return CsumType::chacha20_poly1305_128;
        }
        self.opts().metadata_checksum.get().to_type(self, false)
    }

    /// @data's checksum of type @ty, with @nonce - an encryption type's under
    /// the filesystem's key. A type this version doesn't know checksums to
    /// zero.
    pub fn checksum(&self, ty: CsumType, nonce: Nonce, data: &[u8]) -> Csum {
        checksum(Some(self), ty, nonce, data)
    }

    /// The checksum of @r's data. As checksum().
    pub fn checksum_range<V: Borrow<c::bio_vec>>(&self, ty: CsumType, nonce: Nonce, r: BioRange<'_, V>) -> Csum {
        checksum_range(Some(self), ty, nonce, r, 0)
    }
}

// ── Encryption ───────────────────────────────────────────────────────────

/// ChaCha20 under @key from @nonce, the block it starts at its first word.
fn keystream(key: &Key, nonce: Nonce) -> ChaCha20 {
    let key: &[u8; 32] = plain_bytes(key).try_into().unwrap();
    let iv: &[u8; 12] = plain_bytes(&nonce.d[1..]).try_into().unwrap();
    let mut stream = ChaCha20::new(key.into(), iv.into());
    stream.seek(u64::from(nonce.d[0].get()) * u64::from(CHACHA_BLOCK_SIZE));
    stream
}

/// @data, ChaCha20'd under @key from @nonce: encrypted, or decrypted.
pub fn chacha20(key: &Key, nonce: Nonce, data: &mut [u8]) {
    keystream(key, nonce).apply_keystream(data)
}

impl EncryptedKey {
    /// Encrypted under @key, from the superblock's @nonce - or decrypted: the
    /// right key leaves its magic as it should be.
    pub fn chacha20(&mut self, key: &Key, nonce: Nonce) {
        chacha20(key, nonce, crate::util::vstructs::plain_bytes_mut(self))
    }
}

impl Fs {
    /// The key to encrypt with: an encryption type without one is an
    /// inconsistency.
    fn chacha20_key(&self) -> Result<&Key, BchError> {
        let Some(key) = self.encryption_key() else {
            crate::fs_inconsistent!(self, "attempting to encrypt without encryption key");
            return self.throw(Errcode::no_encryption_key);
        };
        Ok(key)
    }

    /// @data encrypted with @ty under the filesystem's key - or decrypted,
    /// ChaCha20 being its own inverse. Nothing, for a type that isn't
    /// encryption.
    pub fn encrypt(&self, ty: CsumType, nonce: Nonce, data: &mut [u8]) -> Result<(), BchError> {
        if ty.is_encryption() {
            chacha20(self.chacha20_key()?, nonce, data);
        }
        Ok(())
    }

    /// @r's data, encrypted in place: as encrypt(), for an encryption type.
    /// Each chunk but the last must be whole ChaCha20 blocks.
    pub fn encrypt_range(&self, nonce: Nonce, r: BioRange<'_>) -> Result<(), BchError> {
        let mut stream = keystream(self.chacha20_key()?, nonce);
        for chunk in r {
            if chunk.len() % CHACHA_BLOCK_SIZE != 0 {
                crate::ratelimit!(self.log()).err(crate::message!(
                    "bio not aligned for encryption"));
                return self.throw(Errcode::EIO_encrypt_unaligned);
            }
            chunk.with_mapped(|p, len| stream.apply_keystream(unsafe { core::slice::from_raw_parts_mut(p, len) }));
        }
        Ok(())
    }
}

// ── For C ────────────────────────────────────────────────────────────────

impl Fs {
    /// @range's data checksummed afresh, as @new_csum_type, in three: @len_a
    /// sectors into @crc_a, @len_b into @crc_b, and the rest - having checked
    /// it against @crc_old, what it was read with: the new checksums merged, if
    /// they merge, else it checksummed again whole. Can't encrypt or decrypt,
    /// so both types are encryption, or neither.
    #[allow(clippy::too_many_arguments)]
    pub fn rechecksum_bio(&self, range: BioRange<'_>, version: Bversion, crc_old: ExtentCrcUnpacked,
                          crc_a: Option<&mut ExtentCrcUnpacked>,
                          crc_b: Option<&mut ExtentCrcUnpacked>,
                          len_a: u32, len_b: u32, new_csum_type: CsumType) -> Result<(), BchError> {
        use crate::data::ptrs::extent_nonce;
        let fs = self;
        let (old_ty, new_ty) = (crc_old.csum_type.get(), new_csum_type);
        let sectors = range.len() >> 9;

        assert!(len_a + len_b <= sectors, "rechecksumming {len_a} + {len_b} sectors of a bio of {sectors}");
        assert_eq!(crc_old.uncompressed_size, sectors, "rechecksumming a bio that isn't its crc's extent");
        assert!(!crc_old.is_compressed(), "rechecksumming compressed data");
        assert_eq!(old_ty.is_encryption(), new_ty.is_encryption(),
                   "rechecksumming {old_ty} as {new_ty}: that would encrypt or decrypt");

        let mergeable = old_ty == new_ty && new_ty.mergeable();
        let mut splits = [(crc_a, len_a), (crc_b, len_b), (None, sectors - len_a - len_b)]
            .map(|(crc, len)| (crc, len, Csum::default()));

        let (mut r, mut nonce) = (range, extent_nonce(version, &crc_old));
        for (crc, len, csum) in &mut splits {
            if mergeable || crc.is_some() {
                *csum = fs.checksum_range(new_ty, nonce, r.take(*len << 9));
            }
            r.advance(*len << 9);
            nonce = nonce + (*len << 9);
        }

        let merged = if mergeable {
            splits.iter().fold(Csum::default(), |m, (_, len, csum)| new_ty.merge(m, *csum, (*len << 9) as usize))
        } else {
            fs.checksum_range(old_ty, extent_nonce(version, &crc_old), range)
        };

        // in constant time, as C's crc compare meant to be
        let differ = ((merged.lo.get() ^ crc_old.csum.lo.get()) | (merged.hi.get() ^ crc_old.csum.hi.get())) != 0;
        if differ && !fs.opts().no_data_io.get() {
            let mut msg = crate::ratelimit!(fs.log()).msg().warn();
            write!(msg, "checksum error in rechecksum_bio() (memory corruption or bug?)\n  \
                         expected {:x}:{:x} got {:x}:{:x} (old type {old_ty} new type {new_ty})",
                   crc_old.csum.hi.get(), crc_old.csum.lo.get(), merged.hi.get(), merged.lo.get());
            if !msg.is_suppressed() {
                drop(msg);
                crate::warn_on!(true);
            }
            return fs.throw(Errcode::recompute_checksum);
        }

        let mut crc_nonce = u32::from(crc_old.nonce);
        for (crc, len, csum) in splits {
            if let Some(crc) = crc {
                *crc = ExtentCrcUnpacked {
                    csum_type:          new_ty.into(),
                    compression_type:   crc_old.compression_type,
                    compressed_size:    len,
                    uncompressed_size:  len,
                    offset:             0,
                    live_size:          len,
                    nonce:              crc_nonce as u16,
                    csum,
                };
            }
            if new_ty.is_encryption() {
                crc_nonce += len;
            }
        }
        Ok(())
    }
}

// ── The superblock's crypt section ───────────────────────────────────────

/// A section shorter than the struct is refused before validate(), as too
/// short to be one.
impl SbFieldOps for SbFieldCrypt<Validated> {
    fn validate(_sb: &Sb<Unvalidated>, crypt: &SbFieldCrypt<Unvalidated>,
                _flags: ValidateFlags, err: &mut Printbuf) -> Result<(), BchError> {
        let kdf = crypt.kdf_type();
        sb_err_on!(err, kdf != KdfType::scrypt, invalid_sb_crypt,
                   "bad kdf type {kdf}")?;
        Ok(())
    }

    fn to_text(out: &mut Printbuf, _fs: Option<&Fs>, _sb: &Sb<Unvalidated>,
                crypt: &SbFieldCrypt<Unvalidated>) {
        write!(out, "KFD:               {}\n", crypt.kdf_type());
        write!(out, "scrypt n:          {}\n", crypt.scrypt_n());
        write!(out, "scrypt r:          {}\n", crypt.scrypt_r());
        write!(out, "scrypt p:          {}\n", crypt.scrypt_p());
    }
}

#[cfg(not(kernel))]
impl SbFieldCrypt<Validated> {
    /// The scrypt parameters a passphrase is derived with. A key stored
    /// unencrypted - formatted with --no_passphrase - never had any, so this
    /// has to run before the first passphrase is set on it.
    pub fn kdf_init(&mut self) {
        self.set_kdf_type(KdfType::scrypt);
        self.set_scrypt_n(16384u16.ilog2() as u16);
        self.set_scrypt_r(8u16.ilog2() as u16);
        self.set_scrypt_p(16u16.ilog2() as u16);
    }
}

#[cfg(not(kernel))]
impl SbFieldCryptWhole {
    pub fn derive_passphrase(&self, passphrase: &[u8]) -> Result<Key, BchError> {
        let kdf = self.kdf_type();
        assert!(kdf == KdfType::scrypt, "unknown kdf type {kdf}");

        /*
         * Stored as log2, so r and p of 1 are legal and only N can be
         * out of range: scrypt requires N >= 2. All-zero parameters
         * mean nothing ever initialized them - the key in this
         * superblock was never wrapped with a passphrase.
         */
        let (n_log, r_log, p_log) = (self.scrypt_n(), self.scrypt_r(), self.scrypt_p());
        // A corrupt superblock's: scrypt takes N below 2^64, r * p below 2^30
        if n_log >= 64 || r_log + p_log >= 30 {
            std::eprintln!("cannot derive a key from a passphrase: scrypt parameters out of range \
                            (N=2^{n_log}, r=2^{r_log}, p=2^{p_log})");
            return Err(Errcode::crypt_kdf_failed.into());
        }
        let r = 1u64 << r_log;
        let p = 1u64 << p_log;

        if n_log == 0 {
            std::eprintln!(
                "cannot derive a key from a passphrase: this superblock has no scrypt\n\
                 parameters (N=1, r={r}, p={p}; N must be at least 2). Its master key\n\
                 is stored unencrypted, and whatever is setting a passphrase did not\n\
                 initialize the KDF parameters first.");
            return Err(Errcode::EINVAL_crypt_no_kdf_params.into());
        }

        let salt = b"bcache\0";
        let mut key = Key::default();
        let ret = scrypt::Params::new(n_log as u8, r as u32, p as u32).map_err(|e| e.to_string())
            .and_then(|params| scrypt::scrypt(passphrase, salt, &params,
                                              crate::util::vstructs::plain_bytes_mut(&mut key))
                      .map_err(|e| e.to_string()));
        if let Err(e) = ret {
            std::eprintln!("scrypt: {e}, deriving a key with N={}, r={r}, p={p}", 1u64 << n_log);
            return Err(Errcode::crypt_kdf_failed.into());
        }
        Ok(key)
    }
}

// ── The key ──────────────────────────────────────────────────────────────

/// What the keyring has the filesystem @uuid's key under: the tools put it
/// there, and we look.
pub fn key_description(uuid: &uuid::Uuid) -> Printbuf {
    let mut out = Printbuf::new();
    write!(out, "bcachefs:{uuid}");
    out
}

/// The user key @desc, from the keyring.
fn keyring_key(desc: &core::ffi::CStr) -> Result<Key, BchError> {
    let key = keyring::request_key(desc)?;
    let mut k = Key::default();
    match key.read(&mut crate::util::vstructs::plain_bytes_mut(&mut k)) {
        Ok(n) if n == size_of_val(&k) => Ok(k),
        _                             => Err(Errcode::EINVAL_keyring_key_size.into()),
    }
}

/// The key derived from a passphrase, asked for, if it's the one @sb's key is
/// encrypted with.
///
/// Whether it was the right passphrase used to be thrown away here: a wrong
/// one handed back a garbage key and success, and the caller found out as a
/// checksum error somewhere further on.
#[cfg(not(kernel))]
fn passphrase_key(sb: &Sb) -> Result<Key, BchError> {
    use crate::util::prompt::{read_passphrase, Given};

    let crypt = sb.crypt().expect("filesystem is not encrypted");
    assert!(crypt.key.is_encrypted(), "filesystem does not have encryption key");

    let reply = read_passphrase(sb, None, |passphrase| {
        let key = match crypt.derive_passphrase(passphrase) {
            Ok(key) => key,
            Err(e) => {
                eprintln!("error deriving key from passphrase: {e}");
                return Some(Err(BchError::from(Errcode::crypt_kdf_failed)));
            }
        };
        let mut sb_key = crypt.key.clone();
        sb_key.chacha20(&key, sb.nonce());

        /*
         * sb_key has just been decrypted in place: the right passphrase leaves
         * the magic intact, so it is no longer "encrypted".
         */
        (!sb_key.is_encrypted()).then_some(Ok(key))
    });

    let why: String = match reply {
        Ok(Given::Taken(key)) => return key,
        Ok(Given::Rejected)   => return Err(Errcode::ENOKEY_passphrase_rejected.into()),
        Ok(Given::Ended)      => "no passphrase read: end of file on stdin".into(),
        Ok(Given::Declined)   => "no passphrase given: systemd-ask-password was declined".into(),
        Ok(Given::Settled)    => "no passphrase read".into(),
        Err(e)                => format!("error reading passphrase: {e}"),
    };
    eprintln!("{why}");
    Err(Errcode::no_encryption_key.into())
}

/// The user's key, for @sb: from the keyring - or in userspace, failing
/// that, a passphrase.
pub fn request_key(sb: &Sb) -> Result<Key, BchError> {
    let ret = keyring_key(key_description(&sb.uuid()).as_c_str());
    #[cfg(not(kernel))]
    let ret = ret.or_else(|_| passphrase_key(sb));
    ret
}

/// @sb's key taken out of the user keyring: its passphrase is changing.
#[cfg(not(kernel))]
pub fn revoke_key(sb: &Sb) -> Result<(), BchError> {
    use keyring::{KeyRing, KeyRingIdentifier};

    let desc = key_description(&sb.uuid());
    let key = KeyRing::from_special_id(KeyRingIdentifier::User, false)
        .and_then(|r| r.search(desc.as_str()))
        .map_err(|_| BchError::from(Errcode::ENOKEY_revoke_key_not_found))?;
    let _ = key.revoke();
    Ok(())
}

/// The filesystem's key: the superblock's, decrypted with the user's if a
/// passphrase was ever set on it - @user_key, or the keyring's.
fn decrypt_sb_key(fs: &Fs, sb: &Sb, crypt: &SbFieldCryptWhole, user_key: Option<&Key>)
    -> Result<Key, BchError>
{
    let mut sb_key = crypt.key.clone();
    if sb_key.is_encrypted() {
        /*
         * Handed to us by whoever opened the filesystem, if they had it: the
         * mount helper derives this key from the passphrase and checks it
         * against the superblock before we are called at all, so there is
         * nothing for a keyring to do except carry it between two processes
         * that are, on the fsconfig(2) path, the same process.
         *
         * The keyring is still how a key gets here from somewhere else -
         * `bcachefs unlock` ahead of time, mount(2), an agent that unlocked
         * the filesystem for us - so it stays as the fallback.
         */
        let user_key = match user_key {
            Some(k) => k.clone(),
            None => request_key(sb).inspect_err(|e| fs.log().err(crate::message!("error requesting encryption key: {e}")))?,
        };

        sb_key.chacha20(&user_key, sb.nonce());
        if sb_key.is_encrypted() {
            fs.log().err(crate::message!("incorrect encryption key"));
            return fs.throw(Errcode::EINVAL_incorrect_encryption_key);
        }
    }
    Ok(sb_key.into_key())
}

/// The filesystem's key set, if it's encrypted: at mount, @user_key the key
/// whoever opened it was handed - its owner's still, to wipe.
pub fn encryption_init(fs: &Fs, user_key: Option<&Key>) -> Result<(), BchError> {
    let mut sb = fs.sb_lock();
    let Some(crypt) = sb.field::<SbFieldCrypt>() else { return Ok(()) };

    let key = decrypt_sb_key(fs, sb.sb(), crypt, user_key)?;
    assert!(sb.published().encryption_key.set(key), "the filesystem's key set before mount");
    Ok(())
}

// ── Turning encryption on and off ────────────────────────────────────────
//
// Nothing calls these yet - C had them under #if 0, and neither had been
// built since the crypto API they used went. disable_encryption() might
// replace the tools' cmd_remove_passphrase(), and with an ioctl take the
// passphrase off a mounted filesystem; enable_encryption() should be hooked
// up.

/// The key stored unencrypted, and encryption off for what's written from now.
pub fn disable_encryption(fs: &Fs) -> Result<(), BchError> {
    let mut sb = fs.sb_lock();
    let Some(crypt) = sb.field::<SbFieldCrypt>() else {
        return fs.throw(Errcode::EINVAL_disable_encryption_no_crypt);
    };
    // XXX: as C had it - but a key that isn't encrypted is the one that has
    // nothing to do, so this looks inverted
    if crypt.key.is_encrypted() {
        return Ok(());
    }
    let key = decrypt_sb_key(fs, sb.sb(), crypt, None)?;

    sb.field_mut::<SbFieldCrypt>().expect("its crypt section, just read").key =
        EncryptedKey::new_unencrypted(key);
    sb.sb_mut().set_encryption_type(0);
    fs.write_super(&mut sb);
    Ok(())
}

/// Encryption on, with a new key - encrypted under the user's, from the
/// keyring, if @keyed. Not on a filesystem that has a key already.
pub fn enable_encryption(fs: &Fs, keyed: bool) -> Result<(), BchError> {
    let mut sb = fs.sb_lock();
    if sb.field::<SbFieldCrypt>().is_some() {
        return fs.throw(Errcode::EINVAL_enable_encryption_already);
    }

    let mut key = Key::default();
    crate::os::kernel::random_bytes(crate::util::vstructs::plain_bytes_mut(&mut key));

    let mut sb_key = EncryptedKey::new_unencrypted(key.clone());
    if keyed {
        let user_key = request_key(sb.sb())
            .inspect_err(|e| fs.log().err(crate::message!("error requesting encryption key: {e}")))?;
        sb_key.chacha20(&user_key, sb.sb().nonce());
    }

    let u64s = (size_of::<SbFieldCrypt>() / size_of::<u64>()) as u32;
    match fs.sb_resize(&mut sb).field_get_minsize::<SbFieldCrypt>(u64s) {
        Some(crypt) => crypt.key = sb_key,
        None => return fs.throw(Errcode::ENOSPC_sb_crypt),
    }
    sb.sb_mut().set_encryption_type(1);

    // C's setkey was given the key after it was encrypted under the user's,
    // when @keyed: this is the key itself
    assert!(sb.published().encryption_key.set(key), "a key, on a filesystem with no crypt section");
    fs.write_super(&mut sb);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // A passphrase's key unlocks every filesystem it was set on, so it can
    // never change: this is what libsodium's scrypt, which derived it before,
    // gives - and OpenSSL's
    #[test]
    fn derive_passphrase() {
        let mut crypt = SbFieldCrypt::default();
        crypt.set_kdf_type(KdfType::scrypt);
        crypt.set_scrypt_n(10);
        crypt.set_scrypt_r(3);
        crypt.set_scrypt_p(1);

        let key = crypt.derive_passphrase(b"bcachefs").unwrap();
        assert_eq!(plain_bytes(&key), [
            0x4d, 0xb6, 0x7a, 0x7e, 0x9b, 0x9e, 0x94, 0x6f, 0xfc, 0xa4, 0xde, 0xcb, 0x72, 0x20, 0x05, 0xed,
            0x3a, 0x76, 0xac, 0xcd, 0x35, 0x19, 0x56, 0xa3, 0x34, 0x73, 0x5b, 0x9f, 0x74, 0x45, 0xf8, 0x1e,
        ]);
    }
}
