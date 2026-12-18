// SPDX-License-Identifier: GPL-2.0

//! A write's data made into extents at its write point: write_extent(),
//! with the bios and encoding that takes.

use crate::alloc::foreground::{Dest, Replica};
use crate::alloc::sector_alloc::LockedWritePoint;
use crate::util::{alloc::{flags, Vec}, volatile::Out};
use crate::c;
use crate::data::extents::ExtentCrcUnpacked;
use crate::data::update::DataUpdateIndex;
use crate::data::compress::{bio_bounce, bio_compress, bounce_alloc, buf_uncompress, decompress_err, map_or_bounce, Src};
use crate::data::ptrs::{extent_crc_append, extent_nonce};
use crate::data::write::{write_op_error, WRITE_BVECS, ExtentBuf, ExtentData, ExtentVecs, WriteState, WriteKeys,
    WriteArgs, WriteFlags as w, WRITE_EXTENT_U64s_MAX};
use crate::errcode::{Errcode, BchError};
use crate::fs::Fs;
use crate::locking::MemallocFlags;
use crate::os::bio::{pages, BioRange, BioVecs, MappedBuf, Pages};
use crate::os::kernel::{unlikely, PAGE_SIZE, WRITE};
use core::ptr::NonNull;
use crate::format::{Bversion, BkeyType, Csum, Bkey, CompressionType, CsumType, BKEY_PTRS_MAX};
use crate::data_structures::array_vec::ArrayVec;

fn csum_differs(a: Csum, b: Csum) -> bool {
    ((a.lo.get() ^ b.lo.get()) | (a.hi.get() ^ b.hi.get())) != 0
}

/// The extent's key appended to @keys, at @st's position, advanced past it.
fn init_append_extent(op: &WriteArgs, st: &mut WriteState, keys: &mut WriteKeys, wp: &mut LockedWritePoint<'_>,
                      version: Bversion, crc: ExtentCrcUnpacked) {
    /*
     * The key covers the crc's live data, not all of it: an extent that won't
     * decompress is written as is, untrimmed - its crc's offset and
     * uncompressed size still those of the whole extent it was cut from:
     */
    st.pos.offset += u64::from(crc.live_size);

    let (pos, cached) = (st.pos, op.has(w::cached));
    keys.push_with(WRITE_EXTENT_U64s_MAX, |e| {
        e.k = Bkey { type_: BkeyType::extent.0 as u8, p: pos, bversion: version,
                            ..Bkey::new() };
        e.k.size = crc.live_size;

        if crc.csum_type != CsumType::none || crc.compression_type != CompressionType::none || crc.nonce != 0 {
            extent_crc_append(e, &crc).unwrap_or_else(|err| panic!("an extent's crc past its room: {err}"));
        }

        wp.append_ptrs(e, crc.compressed_size, cached);
    })
}

/// Record where the data of the key about to be added starts in the bio,
/// in sectors from the bio's start, if the bio is a zone append.
fn record_start(fs: &Fs, starts: &mut Option<Vec<u32>>, bytes: u32) -> Result<(), BchError> {
    match starts {
        Some(s) => s.push(bytes >> 9).map_err(|_| fs.err(Errcode::ENOMEM_zone_append_starts)),
        None    => Ok(()),
    }
}

#[derive(Default)]
struct AllocShort {
    /// Of the pages it wanted: what the bounce pool made up is all the
    /// extent's to have
    pages: bool,
    /// It took from the bounce pool
    pool:  bool,
}

/// A buffer of the extent's own for @len bytes of the op's data: pages of its
/// own to bounce it into, or the write point's stripe buffer.
fn write_buf_alloc(fs: &Fs, wp: &LockedWritePoint<'_>, len: u32, short: &mut AllocShort,
                   buf: Option<NonNull<[u8]>>) -> ExtentBuf {
    /*
     * A bvec table is limited to BIO_MAX_VECS: bounce pages are high
     * order, but the stripe buffer is mapped a page a bvec - and a vmalloc'd
     * one not on a page boundary takes a page more than its size:
     */
    let max = match buf {
        None    => pages::max_size(c::BIO_MAX_VECS as u16) as u32,
        Some(b) => c::BIO_MAX_VECS * PAGE_SIZE as u32 - (b.as_ptr().addr() & (PAGE_SIZE - 1)) as u32,
    };
    let append_max = wp.append_limit().map_or(u32::MAX, |sectors| sectors << 9);
    let output_available = (wp.sectors_free() << 9).min(len).min(max).min(append_max);

    let block_size = u32::from(fs.opts().block_size.get());
    assert!(output_available & (block_size - 1) == 0, "an extent's buffer of {output_available} bytes, not whole blocks");

    let _noio = MemallocFlags::noio();
    if let Some(mut buf) = buf {
        let buf = unsafe { &mut buf.as_mut()[..output_available as usize] };
        return ExtentBuf::new(ExtentVecs::Stripe(MappedBuf::new_in(buf, WRITE_BVECS.alloc())
            .unwrap_or_else(|e| panic!("a write's bvecs for its stripe: their pool waits, but {e}"))),
            output_available);
    }

    /*
     * We can't use mempool for more than c->sb.encoded_extent_max
     * worth of pages, but we'd like to allocate more if we can:
     *
     * CONFIG_INIT_ON_ALLOC_DEFAULT_ON is frequently on and it forces all
     * memory allocations to be zeroed, as a security hardening measure: not
     * unreasonable for data structures, but very expensive and pointless
     * for data buffers we're just passing through and are about to be
     * overwritten with real data:
     */
    let required = output_available.min(fs.opts().encoded_extent_max.get());
    let mut vecs = BioVecs::<Pages>::new_in(WRITE_BVECS.alloc());
    let (covers, pool) = pages::fill(&mut vecs, block_size, output_available as usize, required as usize,
                                     flags::NOIO | flags::SKIP_ZERO)
        .unwrap_or_else(|e| panic!("a write's bounce pages, outside NORECLAIM: {e}"));
    short.pool  = pool;
    short.pages = (covers as u32) < output_available;
    ExtentBuf::new(ExtentVecs::Bounce(vecs), covers as u32)
}

fn write_rechecksum(fs: &Fs, op: &WriteArgs, st: &mut WriteState, data: &mut BioRange<'_>,
                    mut new_csum_type: CsumType) -> Result<(), BchError>
{
    let mut new_crc = ExtentCrcUnpacked::default();

    /* bch2_rechecksum_bio() can't encrypt or decrypt data: */

    if st.crc.csum_type.get().is_encryption() != new_csum_type.is_encryption() {
        new_csum_type = st.crc.csum_type.get();
    }

    fs.rechecksum_bio(*data, op.version, st.crc, None, Some(&mut new_crc),
                      st.crc.offset.into(), st.crc.live_size, new_csum_type)?;

    data.advance(u32::from(st.crc.offset) << 9);
    *data = data.take(st.crc.live_size << 9);
    st.crc = new_crc;
    Ok(())
}

/*
 * Decode an encoded extent in @bio in place: decrypt if encrypted, then
 * decompress, and only put the result back once we have all of it. This is the
 * inverse of the compress/encrypt the write path does on the way out, which is
 * why it lives here - the decode is a write-path concern, and compress.c owns
 * the primitives it's built from.
 *
 * @bio and @st.crc are untouched unless this returns 0, so a caller that can't
 * use the plaintext still has the extent exactly as it arrived.
 */
fn write_op_decode(fs: &Fs, op: &WriteArgs, st: &mut WriteState, data: &mut BioRange<'_>,
                   update: Option<&DataUpdateIndex>)
    -> Result<(), BchError>
{
    let crc = st.crc;
    let dst_len = (crc.uncompressed_size as usize) << 9;

    assert!(data.len() == crc.compressed_size << 9, "decoding a bio that isn't its extent");

    if crc.uncompressed_size << 9 > fs.opts().encoded_extent_max.get() {
        write_op_error(fs, op, update, st.pos.offset, format_args!("extent too big to decompress ({} > {})",
                                                                    crc.uncompressed_size << 9,
                                                                    fs.opts().encoded_extent_max.get()));
        return decompress_err(fs, Err(fs.err(Errcode::decompress_exceeded_max_encoded_extent)));
    }

    let mut dst_buf = bounce_alloc(fs, dst_len, WRITE);

    /*
     * Encrypted data has to be decrypted before it can be decompressed, and
     * @bio has to stay untouched until we know we have something to put
     * back: if the data won't decompress, the caller writes the extent
     * exactly as it found it. So take a private copy rather than letting
     * bch2_bio_map_or_bounce() hand us the bio's own pages, and decrypt that.
     */
    let range = *data;
    let mut src_buf = if crc.csum_type.get().is_encryption() {
        let mut b = bio_bounce(fs, range);
        fs.encrypt(crc.csum_type.get(), extent_nonce(op.version, &crc), &mut b[..(crc.compressed_size as usize) << 9])?;
        Src::Bounced(b)
    } else {
        map_or_bounce(fs, range)
    };

    let ret = buf_uncompress(fs, Out::from(&mut *dst_buf), src_buf.data(), &crc);
    drop(src_buf);
    let decoded = match ret {
        Ok(data) => Some(data),
        // nothing was read: there's nothing to copy
        Err(_) if fs.opts().no_data_io.get() => None,
        Err(e) => {
            write_op_error(fs, op, update, st.pos.offset, format_args!("{e}"));
            return decompress_err(fs, Err(e));
        }
    };

    /* in the bio's own pages, which have room for all of it */
    *data = data.resize(crc.live_size << 9);

    if let Some(decoded) = decoded {
        let offset = usize::from(crc.offset) << 9;
        data.copy_from_volatile(decoded.sub(offset..offset + ((crc.live_size as usize) << 9)));
    }

    let crc = &mut st.crc;
    crc.csum_type.set(CsumType::none);
    crc.compression_type.set(CompressionType::none);
    crc.compressed_size   = crc.live_size;
    crc.uncompressed_size = crc.live_size;
    crc.offset            = 0;
    crc.csum              = Csum::default();
    Ok(())
}

fn csum_err(fs: &Fs, op: &WriteArgs, st: &WriteState, update: Option<&DataUpdateIndex>, csum: Csum) -> BchError {
    let ty = st.crc.csum_type.get();
    let ty_name: &dyn core::fmt::Display = if ty.known().is_some() { &ty } else { &"(unknown)" };
    write_op_error(fs, op, update, st.pos.offset, format_args!(
        "error verifying existing checksum while moving existing data (memory corruption?)\n  \
         expected {:0x}:{:0x} got {:0x}:{:0x} type {}",
        st.crc.csum.hi.get(), st.crc.csum.lo.get(), csum.hi.get(), csum.lo.get(), ty_name));
    fs.err(Errcode::data_write_csum)
}

#[inline(never)]
fn write_prep_encoded_data(fs: &Fs, op: &WriteArgs, st: &mut WriteState, data: &mut BioRange<'_>,
                           update: Option<&DataUpdateIndex>,
                           wp: &LockedWritePoint<'_>)
    -> Result<(), BchError>
{

    assert!(data.len() >> 9 == st.crc.compressed_size, "an encoded write's bio isn't its extent");

    /* Can we just write the entire extent as is? */
    if st.crc.uncompressed_size == st.crc.live_size &&
       st.crc.uncompressed_size <= fs.opts().encoded_extent_max.get() >> 9 &&
       st.crc.compressed_size <= wp.sectors_free() &&
       // an append can't be split: the extent must fit the append limit
       // and one bio
       wp.append_limit().is_none_or(|l| st.crc.compressed_size <= l.min((pages::max_size(c::BIO_MAX_VECS as u16) >> 9) as u32)) &&
       st.crc.csum_type.get().is_encryption() == op.bits.csum_type().is_encryption() &&
       (st.crc.compression_type == op.compression().to_type(fs) ||
        op.bits.incompressible()) {
        if st.crc.csum_type != op.bits.csum_type() {
            if !st.crc.is_compressed() {
                write_rechecksum(fs, op, st, data, op.bits.csum_type())?;
            } else {
                /*
                 * bch2_rechecksum_bio() works in uncompressed
                 * units and can't split compressed extents -
                 * but changing the checksum type of a whole
                 * encoded extent doesn't need to: recompute
                 * and verify over the encoded payload.
                 *
                 * The nonce doesn't depend on the checksum
                 * type, so readers derive the same nonce to
                 * verify the new checksum, and the payload -
                 * ciphertext, if encrypted - is untouched:
                 * we're never relabelling between encrypted
                 * and unencrypted checksum types, per the
                 * encryption check above:
                 */
                debug_assert!(st.crc.csum_type.get().is_encryption() == op.bits.csum_type().is_encryption());

                /*
                 * Calculate the new checksum first, then
                 * verify: data corrupted in between gets
                 * caught on read, instead of being blessed
                 * with a fresh valid checksum:
                 */
                let nonce = extent_nonce(op.version, &st.crc);
                let new_csum = fs.checksum_range(op.bits.csum_type(), nonce, *data);

                let csum = fs.checksum_range(st.crc.csum_type.get(), nonce, *data);
                if csum_differs(st.crc.csum, csum) && !fs.opts().no_data_io.get() {
                    return Err(csum_err(fs, op, st, update, csum));
                }

                st.crc.csum_type.set(op.bits.csum_type());
                st.crc.csum = new_csum;
            }
        }

        return Err(fs.err(Errcode::write_encoded_as_is));
    }

    /*
     * If the data is compressed and we couldn't write the entire extent as
     * is, we have to decompress it:
     */
    if st.crc.is_compressed() {
        /* Last point we can still verify checksum: */
        let nonce = extent_nonce(op.version, &st.crc);
        let csum = fs.checksum_range(st.crc.csum_type.get(), nonce, *data);
        if csum_differs(st.crc.csum, csum) && !fs.opts().no_data_io.get() {
            return Err(csum_err(fs, op, st, update, csum));
        }

        /*
         * Decryption happens inside bch2_write_op_decode(), on
         * its own copy - @bio and @st.crc are left exactly as they are
         * until the decompressed data is ready to go back. So if the
         * data won't decompress there is nothing to undo, and writing
         * the extent as we found it is still on the table:
         */
        if let Err(e) = write_op_decode(fs, op, st, data, update) {
            if !e.matches(Errcode::decompress) {
                return Err(e);
            }

            /*
             * Nothing will ever decompress this. Preserve what we
             * have rather than failing the write: the extent goes
             * out byte-for-byte as it came in, still encrypted,
             * still compressed, @st.crc still describing it.
             *
             * A compressed extent can't be split, so this needs a
             * write point with room for the whole thing. If we
             * haven't got one, say so and let __bch2_write() retire
             * the short buckets and come back with fresh ones. That
             * only ever happens here, so healthy compressed data
             * never pays the fragmentation for it.
             */
            if st.crc.compressed_size > wp.sectors_free() {
                return Err(fs.err(Errcode::data_write_need_fresh_buckets));
            }

            return Err(fs.err(Errcode::write_encoded_as_is));
        }
    }

    /*
     * No longer have compressed data after this point - data might be
     * encrypted:
     */

    /*
     * If the data is checksummed and we're only writing a subset,
     * rechecksum and adjust bio to point to currently live data:
     */
    if st.crc.live_size != st.crc.uncompressed_size || st.crc.csum_type != op.bits.csum_type() {
        write_rechecksum(fs, op, st, data, op.bits.csum_type())?;
    }

    /*
     * If we want to compress the data, it has to be decrypted:
     */
    if st.crc.csum_type.get().is_encryption() &&
       (op.compression().compresses() || st.crc.csum_type != op.bits.csum_type()) {
        let nonce = extent_nonce(op.version, &st.crc);
        let csum = fs.checksum_range(st.crc.csum_type.get(), nonce, *data);
        if csum_differs(st.crc.csum, csum) && !fs.opts().no_data_io.get() {
            return Err(csum_err(fs, op, st, update, csum));
        }

        fs.encrypt_range(nonce, *data)?;

        st.crc.csum_type.set(CsumType::none);
        st.crc.csum = Csum::default();
    }

    Ok(())
}

pub(crate) struct Extent<'a> {
    pub data:     ExtentData<'a>,
    /// Where it goes: each device, and at what sector, or as an append
    pub dests:    ArrayVec<Replica, { BKEY_PTRS_MAX as usize }>,
    /// For a zone append: where each of the keys it adds has its data in
    /// it, in sectors from its start. None, if no replica is an append
    pub starts:   Option<Vec<u32>>,
    /// The write's last: its data all written - or failed, after it
    pub end:      Option<Result<(), BchError>>,
    /// Its memory is - or may be - a mempool's reserve: the write mustn't
    /// ask for more till it's freed
    pub reserved: bool,
}

/// The next of @op's data - @data, a position in its bvecs, advanced past it,
/// and @st with it - written out at @wp: its extents' keys appended to @keys, and what to
/// submit - a buffer of its own - or an error, and no keys appended.
// not inlined: next_extent() allocates, through the allocator, under its frame
#[inline(never)]
pub(crate) fn write_extent<'a>(fs: &Fs, op: &WriteArgs, st: &mut WriteState, keys: &mut WriteKeys,
                               data: &mut BioRange<'a>, update: Option<&DataUpdateIndex>,
                               wp: &mut LockedWritePoint<'_>)
    -> Result<Extent<'a>, BchError>
{
    /* a buffer of its own - bounced, or the stripe's - or none: written in place */
    let mut dst: Option<ExtentBuf> = None;
    let (mut total_output, mut total_input) = (0u32, 0u32);
    let mut short = AllocShort::default();
    let dests = wp.dests();
    let mut starts = dests.iter().any(|r| matches!(r.dest, Dest::Append(_))).then(Vec::new);
    /* what it has room for still: its own buffer's, or, in place, the data's */
    let room = |out: &Option<BioRange<'_>>, data: &BioRange<'_>| out.map_or(data.len(), |o| o.len());

    assert!(data.len() >> 9 != 0, "writing an empty bio");

    let ec_buf = wp.ec_buf();

    if unlikely(op.has(w::data_encoded)) {
        match write_prep_encoded_data(fs, op, st, data, update, wp) {
            Err(e) if e.matches(Errcode::write_encoded_as_is) => {
                let all = *data;
                data.advance(all.len());
                // an append is bounced: its bio is made to the device's limits, which an
                // extent's own pages, read by a mover, may not be
                let extent = if ec_buf.is_some() || wp.append_limit().is_some() {
                    let bounce = write_buf_alloc(fs, wp, all.len(), &mut short, ec_buf);
                    bounce.range().copy_from_range(all);
                    ExtentData::Own(bounce)
                } else {
                    ExtentData::InPlace(all)
                };
                record_start(fs, &mut starts, total_output)?;
                init_append_extent(op, st, keys, wp, op.version, st.crc);
                return Ok(Extent { data: extent, dests, starts, end: Some(Ok(())), reserved: short.pool });
            }
            Err(e) => return Err(e),
            Ok(()) => {}
        }
    }

    // the block layer can't split an append as it can a write: the
    // bio itself is made to fit
    if ec_buf.is_some() ||
       wp.append_limit().is_some() ||
       op.compression().compresses() ||
       (op.bits.csum_type() != CsumType::none && !op.has(w::pages_stable)) ||
       (op.bits.csum_type().is_encryption() && !op.has(w::pages_owned)) {
        dst = Some(write_buf_alloc(fs, wp, data.len(), &mut short, ec_buf));
    }

    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    let write_corrupt_ratio = crate::data::write::write_corrupt_ratio.get();
    #[cfg(CONFIG_BCACHEFS_DEBUG)]
    if dst.is_none() && write_corrupt_ratio != 0 {
        dst = Some(write_buf_alloc(fs, wp, data.len(), &mut short, ec_buf));
    }
    let bounce = dst.is_some();
    let start = *data;
    let mut out = dst.as_ref().map(ExtentBuf::range);

    let ret = (|| -> Result<(), BchError> {
        loop {
            let mut crc = ExtentCrcUnpacked::default();
            let mut version = op.version;
            let (mut dst_len, mut src_len) = (0u32, 0u32);
            let src_size = data.len();

            assert!(u64::from(src_size) & (fs.block_bytes() - 1) == 0,
                    "a write of {src_size} bytes, not whole blocks");

            if short.pages &&
               room(&out, data) < wp.sectors_free() << 9 &&
               room(&out, data) < fs.opts().encoded_extent_max.get() {
                return Ok(());
            }

            assert!(!(op.compression().compresses() && op.has(w::data_encoded) &&
                      st.crc.csum_type.get().is_encryption()), "compressing data still encrypted");
            assert!(!(op.compression().compresses() && !bounce),
                    "compressing without bouncing");

            crc.compression_type.set(if op.bits.incompressible() {
                CompressionType::incompressible
            } else if op.compression().compresses() {
                let (mut d, mut s) = (0usize, 0usize);
                let dst_r = out.expect("compressing into a buffer of its own");
                let t = bio_compress(fs, dst_r, &mut d, *data, &mut s, op.compression(),
                                     st.pos, !op.has(w::pages_stable));
                (dst_len, src_len) = (d as u32, s as u32);
                t
            } else {
                CompressionType::none
            });

            if !crc.is_compressed() {
                dst_len = room(&out, data).min(src_size);
                dst_len = dst_len.min(wp.sectors_free() << 9);

                if op.bits.csum_type() != CsumType::none {
                    dst_len = dst_len.min(fs.opts().encoded_extent_max.get());
                }

                if let Some(o) = out {
                    o.take(dst_len).copy_from_range(*data);
                }

                src_len = dst_len;
            }

            assert!(src_len != 0 && dst_len != 0, "writing an extent of no data");

            if op.bits.csum_type().is_encryption() {
                if version == Bversion::default() {
                    version.lo = (fs.key_version.fetch_add(1, core::sync::atomic::Ordering::SeqCst) + 1) as u64;
                } else {
                    crc.nonce = st.nonce;
                    st.nonce += (src_len >> 9) as u16;
                }
            }

            if op.has(w::data_encoded) &&
               !crc.is_compressed() &&
               st.crc.csum_type.get().is_encryption() == op.bits.csum_type().is_encryption() {
                let compression_type = crc.compression_type;
                let nonce = crc.nonce;
                /*
                 * Note: when we're using rechecksum(), we need to be
                 * checksumming @src because it has all the data our
                 * existing checksum covers - if we bounced (because we
                 * were trying to compress), @dst will only have the
                 * part of the data the new checksum will cover.
                 *
                 * But normally we want to be checksumming post bounce,
                 * because part of the reason for bouncing is so the
                 * data can't be modified (by userspace) while it's in
                 * flight.
                 */
                let old = st.crc;
                let csum_type = op.bits.csum_type();
                fs.rechecksum_bio(*data, version, old,
                                  Some(&mut crc), Some(&mut st.crc),
                                  src_len >> 9,
                                  (src_size >> 9) - (src_len >> 9),
                                  csum_type)?;
                /*
                 * rchecksum_bio sets compression_type on crc from op->crc,
                 * this isn't always correct as sometimes we're changing
                 * an extent from uncompressed to incompressible.
                 */
                crc.compression_type = compression_type;
                crc.nonce = nonce;
            } else {
                if op.has(w::data_encoded) {
                    let old = st.crc;
                    fs.rechecksum_bio(*data, version, old,
                                      None, Some(&mut st.crc),
                                      src_len >> 9,
                                      (src_size >> 9) - (src_len >> 9),
                                      old.csum_type.get())?;
                }

                crc.compressed_size   = dst_len >> 9;
                crc.uncompressed_size = src_len >> 9;
                crc.live_size         = src_len >> 9;

                let extent = out.unwrap_or(*data).take(dst_len);
                let csum_type = op.bits.csum_type();
                if csum_type.is_encryption() {
                    fs.encrypt_range(extent_nonce(version, &crc), extent)?;
                }

                crc.csum = fs.checksum_range(csum_type, extent_nonce(version, &crc), extent);
                crc.csum_type.set(csum_type);
            }

            record_start(fs, &mut starts, total_output)?;
            init_append_extent(op, st, keys, wp, version, crc);

            #[cfg(CONFIG_BCACHEFS_DEBUG)]
            if write_corrupt_ratio != 0 && crate::os::kernel::random_u64_below(write_corrupt_ratio.into()) == 0 {
                out.expect("corrupting a buffer of its own").take(dst_len).corrupt();
            }

            if let Some(o) = &mut out {
                o.advance(dst_len);
            }
            data.advance(src_len);
            total_output += dst_len;
            total_input  += src_len;

            if !(room(&out, data) != 0 &&
                 data.len() != 0 &&
                 wp.sectors_free() != 0 &&
                 keys.reserve(WRITE_EXTENT_U64s_MAX).is_ok()) {
                return Ok(());
            }
        }
    })();
    let end = match ret {
        Ok(()) if data.len() != 0 => None,
        Ok(()) => Some(Ok(())),
        Err(e) if total_input == 0 => return Err(e),
        // keys appended for the pieces before it: those go out, and the write
        // ends there, failed - the rest not written, its extent left as it was
        Err(e) => Some(Err(e)),
    };

    let extent = match dst {
        Some(mut d) => {
            d.shrink(total_output);
            ExtentData::Own(d)
        }
        None => {
            assert!(total_output == total_input, "an extent written in place, its output not its input");
            ExtentData::InPlace(start.take(total_input))
        }
    };
    Ok(Extent { data: extent, dests, starts, end, reserved: short.pool })
}
