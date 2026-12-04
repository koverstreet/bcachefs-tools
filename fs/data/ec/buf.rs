// SPDX-License-Identifier: GPL-2.0

//! Stripe buffers, and what's computed over them: checksums, parity
//! (util/raid.rs), reconstruction, validation.
//!
//! A StripeBuf is a window of some of a stripe's blocks - @size sectors of
//! each from @offset, rounded out to checksum granules - in memory charged
//! against ec_stripe_buf_limit until it's dropped. It remembers the stripe's
//! width, to check it's handed the same key again.
//!
//! A read records each block's error in err[PRE]; reconstruction records
//! what's still wrong in err[POST]. Any error makes a block an erasure: a
//! checksum mismatch counts as much as a failed read.
//!
//! Memory: a buffer that would go over the limit waits, if it can, for others
//! to be freed - unless nothing else is charged, or a stripe bigger than the
//! limit could never be made. A round of IO borrows the buffer until it's
//! waited on, so dropping one waits for nothing.

use crate::btree::bkey::{BkeySC, BkeyV};
use sum_refinements::Form;
use crate::c;
use crate::data::ec::format::Stripe;
use crate::data::ec::head::StripeBlockMask;
use crate::format::{Csum, CsumType};
use crate::sb::{members_format::MemberErrorType, errors::SbErrorId};
use crate::data::ec::stripe::{shape, Shape, StripeKey, MAX_BLOCKS};
use crate::errcode::{Errcode, BchError};
use crate::fs::Fs;
use crate::util::{raid, Printbuf};
use crate::util::alloc::{kbox_pin_init, Flags, KBox};
use crate::os::bio::{io_buf, IoBuf};
use crate::util::backref::BackRef;
use crate::util::log::LogLevel;
use crate::util::ratelimit::Ratelimit;
use crate::util::sleep::Sleep;
use crate::util::vstructs::Validated;
use crate::prt;
use crate::data_structures::array_vec::ArrayVec;
use core::ffi::CStr;
use core::pin::Pin;
use pin_init::{init, Init};

/// err[] indices: as read, and after reconstruction
pub(crate) const PRE: usize = 0;
pub(crate) const POST: usize = 1;

pub(crate) const EC_BLOCKS_ALL: u32 = !0;

/// How a stripe buffer over the limit waits.
#[derive(Clone, Copy)]
pub(crate) enum MemWait {
    /// It's let in: a read reconstructing, which can't wait
    Never,
    /// stripe_buf_mem_blocked, for the caller to drop its locks,
    /// stripe_buf_mem_wait() and retry
    Blocked,
}

impl Fs {
    fn stripe_buf_limit(&self) -> usize {
        crate::os::kernel::totalram_bytes() / 100 * usize::from(self.opts().ec_stripe_buf_limit.get())
    }

    fn stripe_buf_mem_get(&self, bytes: usize, wait: MemWait) -> Result<(), BchError> {
        let limit = self.stripe_buf_limit();
        let mut in_use = self.ec.stripe_buf_bytes.lock();

        if !matches!(wait, MemWait::Never) && *in_use != 0 && *in_use + bytes > limit {
            return self.throw(Errcode::stripe_buf_mem_blocked);
        }
        *in_use += bytes;
        Ok(())
    }

    fn stripe_buf_mem_put(&self, bytes: usize) {
        *self.ec.stripe_buf_bytes.lock() -= bytes;
        self.ec.stripe_buf_freed.wake();
    }

    /// With no btree locks held.
    pub(crate) fn stripe_buf_mem_wait(&self, bytes: usize) {
        let limit = self.stripe_buf_limit();
        let Ok(()) = self.ec.stripe_buf_freed.wait_until(Sleep::UNINTERRUPTIBLE, || {
            let in_use = *self.ec.stripe_buf_bytes.lock();
            (in_use == 0 || in_use + bytes <= limit).then_some(())
        });
    }

    /// In use, and the limit
    pub(crate) fn stripe_buf_mem(&self) -> (usize, usize) {
        (*self.ec.stripe_buf_bytes.lock(), self.stripe_buf_limit())
    }
}

pub struct StripeBuf {
    /// Not a borrow: a stripe being made, which the filesystem owns, holds one
    fs:         BackRef<Fs>,
    nr_blocks:  u32,
    /// The blocks it has memory for, and each one's bytes
    blocks:     u32,
    bytes:      usize,
    pub(crate) offset: u32,
    pub(crate) size:   u32,
    pub(crate) err:    [[Option<BchError>; MAX_BLOCKS]; 2],
    pub(crate) data:   [Option<IoBuf>; MAX_BLOCKS],
    /// Stale when we read the stripe key: an alloc inconsistency
    pub(crate) stale:  StripeBlockMask,
    pub(crate) csum_good: [Csum; MAX_BLOCKS],
    pub(crate) csum_bad:  [Csum; MAX_BLOCKS],
}

impl StripeBuf {
    /// Boxed, because a buffer is a kilobyte and pin-init can't initialize an
    /// Option in place: drop the box when it can.
    pub(crate) fn new(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, blocks: u32, offset: u32, size: u32,
                      wait: MemWait) -> Result<KBox<Self>, BchError> {
        let sh = shape(s);
        let granularity = 1u32 << sh.csum_granularity_bits;
        let end = offset + size;
        assert!(end <= sh.sectors, "a stripe buffer of {offset}+{size} sectors, of a stripe of {}", sh.sectors);

        let blocks = blocks & ((1u64 << sh.nr_blocks) - 1) as u32;
        let offset = offset & !(granularity - 1);
        let end = sh.sectors.min(end.next_multiple_of(granularity));
        let (size, bytes) = (end - offset, ((end - offset) as usize) << 9);

        let init = init!(StripeBuf {
            fs:        unsafe { BackRef::new(fs) },
            nr_blocks: sh.nr_blocks,
            // what drop gives back
            blocks:    0,
            bytes,
            offset,
            size,
            err:       [[None; MAX_BLOCKS]; 2],
            data:      [const { None }; MAX_BLOCKS],
            stale:     Default::default(),
            csum_good: [Csum::default(); MAX_BLOCKS],
            csum_bad:  [Csum::default(); MAX_BLOCKS],
        }? BchError).chain(|buf| {
            fs.stripe_buf_mem_get(bytes * blocks.count_ones() as usize, wait)?;
            buf.blocks = blocks;
            for i in blocks_in(blocks) {
                match io_buf(bytes, Flags::empty()) {
                    Ok(b) => buf.data[i] = Some(b),
                    Err(_) => return fs.throw(Errcode::ENOMEM_stripe_buf),
                }
            }
            Ok(())
        });
        // the box's own allocation is the one bare ENOMEM
        match kbox_pin_init(init) {
            Ok(buf) => Ok(Pin::into_inner(buf)),
            Err(e) if e == BchError::from(c::ENOMEM) => fs.throw(Errcode::ENOMEM_stripe_buf),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn new_whole(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, wait: MemWait)
        -> Result<KBox<Self>, BchError>
    {
        let sectors = s.v().sectors.get().into();
        Self::new(fs, s, EC_BLOCKS_ALL, 0, sectors, wait)
    }

    /// For scrub's walk along a block. Clears errors.
    pub(crate) fn slide(&mut self, s: BkeySC<'_, Stripe<Validated>>, offset: u32) {
        let sh = self.shape(s);
        let granularity = 1u32 << sh.csum_granularity_bits;
        assert!(offset & (granularity - 1) == 0 && offset < sh.sectors,
                "a stripe buffer slid to {offset}, of a stripe of {} sectors", sh.sectors);

        self.offset = offset;
        self.size   = ((self.bytes >> 9) as u32).min(sh.sectors - offset);
        self.err    = [[None; MAX_BLOCKS]; 2];
    }

    pub(crate) fn shape(&self, s: BkeySC<'_, Stripe<Validated>>) -> Shape {
        let sh = shape(s);
        assert_eq!(sh.nr_blocks, self.nr_blocks, "a stripe buffer, handed a stripe of another width");
        sh
    }

    pub(crate) fn has(&self, i: usize) -> bool {
        self.blocks & 1 << i != 0
    }

    pub(crate) fn alloc_block(&mut self, i: usize, wait: MemWait) -> Result<(), BchError> {
        if self.has(i) {
            return Ok(());
        }
        self.fs.stripe_buf_mem_get(self.bytes, wait)?;
        match io_buf(self.bytes, Flags::empty()) {
            Ok(b) => {
                self.data[i] = Some(b);
                self.blocks |= 1 << i;
                Ok(())
            }
            Err(_) => {
                self.fs.stripe_buf_mem_put(self.bytes);
                self.fs.throw(Errcode::ENOMEM_stripe_buf)
            }
        }
    }

    /// With what it's charged; @to of the same window.
    pub(crate) fn move_block(&mut self, i: usize, to: &mut StripeBuf, to_idx: usize) {
        assert!((to.offset, to.size) == (self.offset, self.size),
                "moving blocks between stripe buffers of other windows");
        assert!(self.has(i) && !to.has(to_idx),
                "moving block {i} of a stripe buffer of {:#x} to {to_idx} of one of {:#x}", self.blocks, to.blocks);

        to.data[to_idx] = self.data[i].take();
        self.blocks &= !(1 << i);
        to.blocks |= 1 << to_idx;
    }

    pub(crate) fn move_blocks(&mut self, to: &mut StripeBuf, mask: u32) {
        blocks_in(mask).for_each(|i| self.move_block(i, to, i));
    }

    pub(crate) fn free_block(&mut self, i: usize) {
        assert!(self.has(i), "freeing block {i} of a stripe buffer without it");
        self.data[i] = None;
        self.err.iter_mut().for_each(|e| e[i] = None);
        self.blocks &= !(1 << i);
        self.fs.stripe_buf_mem_put(self.bytes);
    }

    /// Data block @i folded into the parity it has, whole.
    pub(crate) fn fold_block(&mut self, s: BkeySC<'_, Stripe<Validated>>, i: usize) {
        let (sh, parity) = (self.shape(s), parity_blocks(s));
        assert!(self.blocks & parity == parity && self.has(i) && i < sh.nr_data as usize &&
                self.offset == 0 && self.size == sh.sectors,
                "folding block {i} into a stripe buffer of {:#x}", self.blocks);

        // in order: the data blocks it has, then the parity
        let k = (self.blocks & ((1 << i) - 1)).count_ones() as usize;
        let nr = (self.blocks & !parity).count_ones() as usize;
        let mut b = self.blocks_mut();
        let (data, parity) = b.split_at_mut(nr);
        raid::fold(parity, data[k], i);
    }

    /// @e: PRE or POST
    pub(crate) fn failed_mask(&self, e: usize) -> u32 {
        (0..self.nr_blocks as usize)
            .filter(|&i| self.err[e][i].is_some())
            .fold(0, |m, i| m | 1 << i)
    }

    pub(crate) fn nr_failed(&self, e: usize) -> u32 {
        self.failed_mask(e).count_ones()
    }

    /// Zeroes where nothing's been read or written: a block whose read failed.
    pub(crate) fn block(&self, i: usize) -> &[u8] {
        let b = self.data[i].as_deref().unwrap_or_else(|| panic!("block {i} of a stripe buffer without it"));
        &b[..(self.size as usize) << 9]
    }

    pub(crate) fn block_mut(&mut self, i: usize) -> &mut [u8] {
        let bytes = (self.size as usize) << 9;
        let b = self.data[i].as_deref_mut().unwrap_or_else(|| panic!("block {i} of a stripe buffer without it"));
        &mut b[..bytes]
    }

    fn blocks_mut(&mut self) -> ArrayVec<&mut [u8], MAX_BLOCKS> {
        let bytes = (self.size as usize) << 9;
        self.data.iter_mut().flatten().map(|b| &mut b[..bytes]).collect()
    }

    pub(crate) fn blocks_apart_mut(&mut self) -> Blocks<&mut [u8]> {
        let mut b = Blocks { nr_blocks: self.nr_blocks, offset: self.offset, size: self.size,
                             blocks: core::array::from_fn(|_| None) };
        for (i, w) in blocks_in(self.blocks).zip(self.blocks_mut()) {
            b.blocks[i] = Some(w);
        }
        b
    }

    pub(crate) fn blocks_apart(&self) -> Blocks<&[u8]> {
        let mut b = Blocks { nr_blocks: self.nr_blocks, offset: self.offset, size: self.size,
                             blocks: core::array::from_fn(|_| None) };
        for i in blocks_in(self.blocks) {
            b.blocks[i] = Some(self.block(i));
        }
        b
    }
}

/// What a round of block IO lends its bios, a block at a time.
pub(crate) struct Blocks<M> {
    pub(crate) nr_blocks: u32,
    pub(crate) offset:    u32,
    pub(crate) size:      u32,
    pub(crate) blocks:    [Option<M>; MAX_BLOCKS],
}

impl Drop for StripeBuf {
    fn drop(&mut self) {
        self.fs.stripe_buf_mem_put(self.bytes * self.blocks.count_ones() as usize);
    }
}

pub(crate) fn parity_blocks(s: BkeySC<'_, Stripe<Validated>>) -> u32 {
    let sh = shape(s);
    ((1u64 << sh.nr_blocks) - (1u64 << sh.nr_data)) as u32
}

pub(crate) fn blocks_in(mask: u32) -> impl Iterator<Item = usize> {
    (0..MAX_BLOCKS).filter(move |i| mask & 1 << i != 0)
}

/// The granule at @offset, as far as the buffer or the stripe goes.
pub(crate) fn block_checksum(s: BkeySC<'_, Stripe<Validated>>, b: &StripeBuf, block: u32, offset: u32) -> Csum {
    let sh = b.shape(s);
    let granularity = 1u32 << sh.csum_granularity_bits;
    let end = b.offset + b.size;
    let len = granularity.min(end - offset);

    assert!(offset < end && offset >= b.offset && offset & (granularity - 1) == 0,
            "checksum granule at {offset} of a buffer of {}+{}", b.offset, b.size);
    assert!(offset + len == sh.sectors || len & (granularity - 1) == 0,
            "short checksum granule at {offset}, not the stripe's last");

    let start = ((offset - b.offset) << 9) as usize;
    let granule = &b.block(block as usize)[start..start + ((len << 9) as usize)];
    sh.csum_type.checksum_unkeyed(granule)
}

pub fn generate_checksums(key: &mut StripeKey, buf: &StripeBuf) {
    blocks_in(buf.blocks).for_each(|i| generate_block_checksums(key, buf, i));
}

pub(crate) fn generate_block_checksums(key: &mut StripeKey, buf: &StripeBuf, i: usize) {
    let sh = buf.shape(key.stripe());
    if sh.csum_type == CsumType::none {
        return;
    }

    assert!(buf.offset == 0 && buf.size == sh.sectors, "checksums of a buffer of part of the stripe");

    for j in 0..sh.csums_per_device {
        let csum = block_checksum(key.stripe(), buf, i as u32, j << sh.csum_granularity_bits);
        key.stripe_mut().csums_mut().expect("a new stripe's checksum type").set(i as u32, j, csum);
    }
}

/// A mismatch is a checksum error, counted against the device.
fn validate_checksums(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, buf: &mut StripeBuf, data_only: bool, e: usize) {
    let sh = buf.shape(s);
    if sh.csum_type == CsumType::none {
        return;
    }

    let granularity = 1u32 << sh.csum_granularity_bits;
    let nr = if data_only { sh.nr_data } else { sh.nr_blocks };
    let csums = s.v().csums().expect("checked by validate()");

    for i in 0..nr {
        if buf.err[e][i as usize].is_some() {
            continue;
        }

        let end = buf.offset + buf.size;
        let mut offset = buf.offset;
        while offset < end {
            let want = csums.get(i, offset >> sh.csum_granularity_bits);
            let got = block_checksum(s, buf, i, offset);

            if want != got {
                buf.err[e][i as usize] = Some(fs.err(Errcode::stripe_read_csum_err));
                buf.csum_good[i as usize] = want;
                buf.csum_bad[i as usize] = got;

                // the device may be gone: the key isn't locked any more
                let dev = s.v().block_ptrs()[i as usize].dev();
                if let Some(ca) = fs.dev_get(dev.into()) {
                    ca.io_error(MemberErrorType::checksum);
                }
                break;
            }
            offset += granularity.min(end - offset);
        }
    }
}

/// Records nothing: a failure here is followed by a full read and
/// validate_msg(), which does.
pub fn blocks_good(s: BkeySC<'_, Stripe<Validated>>, buf: &StripeBuf, mask: u32) -> bool {
    let v = s.v();
    let Some(csums) = v.csums() else { return false };
    let granularity = 1u32 << v.csum_granularity_bits;
    let (start, end) = (buf.offset, buf.offset + buf.size);

    (0..u32::from(v.nr_blocks)).filter(|i| mask & 1 << i != 0).all(|i| {
        buf.err[PRE][i as usize].is_none() &&
            (v.csum_type == CsumType::none ||
             (start..end).step_by(granularity as usize).all(|offset| {
                 csums.get(i, offset >> v.csum_granularity_bits) == block_checksum(s, buf, i, offset)
             }))
    })
}

fn has_all(buf: &StripeBuf) -> bool {
    buf.blocks.count_ones() == buf.nr_blocks
}

/// Only if a block of @required - those the caller will use - is bad.
fn do_recov(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, buf: &mut StripeBuf, required: u32)
    -> Result<(), BchError>
{
    // Damage to blocks the caller won't use isn't an error: a reuse carries
    // only live blocks, and a dead block mustn't stop the rewrite that drops it
    if buf.failed_mask(PRE) & required == 0 {
        return Ok(());
    }

    let sh = buf.shape(s);
    if buf.nr_failed(PRE) > sh.nr_redundant {
        return fs.throw(Errcode::stripe_reconstruct_insufficient_blocks);
    }
    assert!(has_all(buf), "reconstructing from a stripe buffer without every block");

    // parity included: left out, reconstruction may read a known bad block
    let failed: ArrayVec<u8, MAX_BLOCKS> = (0..sh.nr_blocks as u8)
        .filter(|&i| buf.err[PRE][usize::from(i)].is_some())
        .collect();

    raid::recover(&mut buf.blocks_mut(), sh.nr_redundant as usize, &failed);

    validate_checksums(fs, s, buf, true, POST);

    if buf.failed_mask(POST) & required != 0 {
        return fs.throw(Errcode::stripe_read_csum_err);
    }
    Ok(())
}

/// A stale read of a stripe that isn't open is an expected race.
fn read_maybe_spurious(buf: &StripeBuf, i: usize, e: Option<BchError>, is_open: bool) -> bool {
    e == Some(Errcode::stripe_read_ptr_stale.into()) && !buf.stale.test(i) && !is_open
}

/// A device going offline is reported once, by the device: every stripe
/// saying so again is noise.
pub fn errs_only_dev_offline(buf: &StripeBuf) -> bool {
    let offline = BchError::from(Errcode::stripe_read_device_offline);
    let nr = buf.nr_blocks as usize;
    buf.err.iter().all(|e| e[..nr].iter().all(|e| e.is_none_or(|e| e == offline)))
}

fn errs_to_text_one(out: &mut Printbuf, fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, buf: &StripeBuf, e: usize,
                    is_open: bool, required: u32) {
    let v = s.v();

    for i in 0..usize::from(v.nr_blocks) {
        let Some(error) = buf.err[e][i] else { continue };

        let ca = fs.dev_get(v.block_ptrs()[i].dev().into());
        match &ca {
            Some(ca) => write!(out, "block {i} {}: {error}", ca.name()),
            None     => write!(out, "block {i} (invalid device): {error}"),
        };

        if error == Errcode::stripe_read_csum_err.into() {
            let ty = v.csum_type.get();
            write!(out, " expected ");
            buf.csum_good[i].to_text(out, ty);
            write!(out, " got ");
            buf.csum_bad[i].to_text(out, ty);
        }

        if required & 1 << i == 0 {
            write!(out, " (block not in use)");
        }
        if e == PRE && read_maybe_spurious(buf, i, Some(error), is_open) {
            write!(out, " (possibly spurious: stripe not pinned)");
        }
        out.newline();
    }
}

#[cold]
pub fn errs_to_text(out: &mut Printbuf, fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, buf: &StripeBuf,
                    is_open: bool, required: u32) {
    for (e, what) in [(PRE, "pre"), (POST, "post")] {
        if buf.nr_failed(e) != 0 {
            write!(out, "Errors {what} recovery\n");
            let mut out = out.indent(2);
            errs_to_text_one(&mut out, fs, s, buf, e, is_open, required);
        }
    }
}

/// What's bad of @required reconstructed. A stripe that isn't open going stale
/// under the read is stripe_reconstruct_stale_race, for the caller to retry.
pub fn validate(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, buf: &mut StripeBuf, is_open: bool, required: u32)
    -> Result<(), BchError>
{
    s.v().csum_type_check(fs)?;
    validate_checksums(fs, s, buf, false, PRE);
    if buf.nr_failed(PRE) == 0 {
        return Ok(());
    }

    let stale = Some(Errcode::stripe_read_ptr_stale.into());
    let mut have_stale_race = false;
    for i in 0..usize::from(s.v().nr_blocks) {
        let e = buf.err[PRE][i];
        have_stale_race |= read_maybe_spurious(buf, i, e, is_open);

        // an open stripe's block going stale is the allocator invalidating a
        // bucket it references: an inconsistency
        if is_open && e == stale {
            fs.sb_error_count(SbErrorId::stripe_read_ptr_stale);
        }
    }

    match do_recov(fs, s, buf, required) {
        Err(_) if !is_open && have_stale_race => fs.throw(Errcode::stripe_reconstruct_stale_race),
        ret => ret,
    }
}

/// Logged and counted, unless it was nothing or only devices offline.
pub fn validate_msg(fs: &Fs, s: BkeySC<'_, Stripe<Validated>>, buf: &mut StripeBuf, is_open: bool, required: u32,
                    caller: &CStr) -> Result<(), BchError> {
    let ret = validate(fs, s, buf, is_open, required);

    if ret.is_ok() && buf.nr_failed(PRE) == 0 && buf.nr_failed(POST) == 0 {
        return Ok(());
    }
    if ret == Err(Errcode::stripe_reconstruct_stale_race.into()) {
        return ret;
    }
    if ret.is_ok() && errs_only_dev_offline(buf) {
        return Ok(());
    }

    // the device's fault and the outcome are counted apart: checksum errors
    // are how a failing drive is found, whether or not reconstruction saved us
    let csum_err = Some(Errcode::stripe_read_csum_err.into());
    let nr = usize::from(s.v().nr_blocks);
    for _ in buf.err[PRE][..nr].iter().filter(|&&e| e == csum_err) {
        fs.sb_error_count(SbErrorId::stripe_read_csum_err);
    }

    if ret.is_err() {
        fs.sb_error_count(SbErrorId::stripe_reconstruct_failed);
    }

    // Damage only to unused blocks is still worth a notice - a device producing
    // bad blocks - with its own ratelimit: the same stripe reports it each time
    // it comes off the lru, and mustn't eat the budget of damage that mattered
    static RATELIMIT_ERR: Ratelimit = Ratelimit::new();
    static RATELIMIT_RECONSTRUCTED: Ratelimit = Ratelimit::new();
    static RATELIMIT_NOTICE: Ratelimit = Ratelimit::new();

    let damage_matters = buf.failed_mask(PRE) & required != 0;
    let (level, ratelimit) = match (&ret, damage_matters) {
        (Err(_), _)   => (LogLevel::ERR, &RATELIMIT_ERR),
        (Ok(()), true)  => (LogLevel::ERR, &RATELIMIT_RECONSTRUCTED),
        (Ok(()), false) => (LogLevel::NOTICE, &RATELIMIT_NOTICE),
    };

    let mut msg = fs.log().msg().with_level(level);
    write!(msg, "{}: {}:\n", caller.to_str().unwrap_or("?"),
           if ret.is_err() || damage_matters { "error reading stripe" } else { "damaged stripe blocks, none in use" });
    prt!(&mut msg, "{}\n", s.untyped().to_text(fs));
    errs_to_text(&mut msg, fs, s, buf, is_open, required);

    match &ret {
        Err(e)               => write!(msg, "error: {e}\n"),
        Ok(()) if damage_matters => write!(msg, "successful reconstruct\n"),
        Ok(())               => {}
    }
    msg.ratelimit(ratelimit);
    ret
}
