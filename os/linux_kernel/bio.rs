// SPDX-License-Identifier: GPL-2.0

//! A bio's init and reset for another IO, and memory mapped into its bvecs.

use crate::c;
use crate::os::kernel::{is_vmalloc_addr, PAGE_SIZE};

/// A bvec, as the bios' tables hold them. The kernel crate's bio_vec has a
/// raw pointer in it, so it's neither Send nor Sync, and the kernel's own
/// crate is a crate we can't add that to.
#[repr(transparent)]
#[derive(Clone, Copy, ::pin_init::MaybeZeroable)]
pub struct BioVec(pub c::bio_vec);

// a page, an offset and a length - plain data, no thread's. What it points at
// is reached only through what owns or borrows its table.
unsafe impl Send for BioVec {}
unsafe impl Sync for BioVec {}

/// # Safety
/// @bio is a bio, not used after.
pub unsafe fn uninit(bio: *mut c::bio) {
    unsafe { c::bio_uninit(bio) }
}

/// @bio made a bio for @opf: no device, no bvecs - they're set at each submit.
/// bio_init()'s, in Rust: a bio's made as a value, and one handed to C on the
/// way can't be made where it's moved to - each move is a copy on the stack.
/// With no device, bio_init() associates no blkg: the rest is zeroes.
pub fn init(bio: &mut c::bio, opf: u32) {
    *bio = ::pin_init::zeroed();
    bio.bi_opf = opf;
    bio.__bi_remaining.counter = 1;
    bio.__bi_cnt.counter = 1;
    bi_cookie!(bio) = c::BLK_QC_T_NONE;
}

/// # Safety
/// @bio is a bio, not in flight.
pub unsafe fn reset(bio: *mut c::bio, bdev: *mut crate::os::blkdev::BlockDevice, opf: u32) {
    unsafe { c::bio_reset(bio, bdev, opf) }
}

/// The bvecs of @len bytes at @buf: one in the direct map, its folio's and
/// the offset into it, as bio_add_folio() makes them; a page's each in
/// vmalloc memory, which isn't contiguous in pages.
///
/// # Safety
/// @buf is the allocators' - the direct map, or vmalloc - @len bytes of it.
pub unsafe fn bvecs(buf: *mut u8, len: usize) -> impl Iterator<Item = BioVec> {
    let vmalloc = is_vmalloc_addr(buf);
    let (mut p, mut left) = (buf, len);
    core::iter::from_fn(move || {
        if left == 0 {
            return None;
        }
        let n = match vmalloc {
            true  => (PAGE_SIZE - (p.addr() & (PAGE_SIZE - 1))).min(left),
            false => left,
        };
        let len = u32::try_from(n).expect("a bvec of 4G or more");
        let bv = unsafe {
            match vmalloc {
                true => c::bio_vec {
                    bv_page:   c::vmalloc_to_page(p.cast()),
                    bv_len:    len,
                    bv_offset: (p.addr() & (PAGE_SIZE - 1)) as u32,
                },
                false => {
                    let folio = c::virt_to_folio(p.cast());
                    let offset = p.byte_offset_from(c::folio_address(folio).cast::<u8>());
                    c::bio_vec { bv_page: folio.cast(), bv_len: len, bv_offset: offset as u32 }
                }
            }
        };
        (p, left) = (p.wrapping_add(n), left - n);
        Some(BioVec(bv))
    })
}

/// How many bvecs mapping @len bytes at @p takes: a page each for vmalloc
/// memory, one for the direct map.
pub fn buf_nr_bvecs(p: *const u8, len: usize) -> usize {
    if is_vmalloc_addr(p) {
        return (len + (p as usize & (PAGE_SIZE - 1))).div_ceil(PAGE_SIZE);
    }
    1
}

/// How much of @len bytes at @p one bio maps, in at most BIO_MAX_VECS bvecs:
/// all of them, but vmalloc memory spanning more pages - where @p is in its
/// first page says how many fit.
pub fn buf_bio_bytes(p: *const u8, len: usize) -> usize {
    if is_vmalloc_addr(p) {
        return len.min(c::BIO_MAX_VECS as usize * PAGE_SIZE - (p as usize & (PAGE_SIZE - 1)));
    }
    len
}
