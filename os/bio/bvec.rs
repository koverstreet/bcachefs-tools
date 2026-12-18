// SPDX-License-Identifier: GPL-2.0

//! A bio and the folios it holds: Bio<Holds<H>>, its bvecs Bvec<H>s, each a
//! range of a folio and what it holds of it - a writeback count, a lock,
//! pins - released as it's dropped.
//!
//! A bvec's page is its folio's head, its offset into the folio, as
//! bvec_set_folio() makes them: every folio is a page, so a bvec of ours
//! holds a folio.

use super::{Bio, BioOwns, BioVec, BioVecs};
use crate::c;
use crate::os::folio::Folio;
use crate::util::errno::Errno;
use core::borrow::Borrow;
use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::ptr::{self, NonNull};

/// What a bvec holds of its folio, given up as the folio and released with
/// the bvec's range.
///
/// # Safety
/// folio() is held while the H is, and until release() of a bvec made of it.
pub unsafe trait FolioHold: Sized {
    /// The folio's address space's, as Folio is typed.
    type A;

    fn folio(&self) -> NonNull<c::folio>;

    fn into_folio(self) -> NonNull<c::folio> {
        ManuallyDrop::new(self).folio()
    }

    /// # Safety
    /// @len bytes from @offset of @folio are a bvec's, made of into_folio()'s,
    /// released once.
    unsafe fn release(folio: NonNull<c::folio>, offset: usize, len: usize);
}

/// @len bytes of a folio from @offset, and what it holds of it: H.
#[repr(transparent)]
pub struct Bvec<H: FolioHold> {
    bv: BioVec,
    _h: PhantomData<H>,
}

impl<H: FolioHold> Bvec<H> {
    /// Panics if its folio hasn't @len bytes from @offset.
    pub fn new(h: H, offset: usize, len: usize) -> Self {
        let size = unsafe { c::folio_size(h.folio().as_ptr()) };
        assert!(offset + len <= size, "a bvec of {len} bytes at {offset} of a folio of {size}");
        Bvec {
            bv: BioVec(c::bio_vec { bv_page: h.into_folio().as_ptr().cast(), bv_len: len as u32, bv_offset: offset as u32 }),
            _h: PhantomData,
        }
    }

    fn raw_folio(&self) -> NonNull<c::folio> {
        unsafe { NonNull::new_unchecked(self.bv.bv_page.cast()) }
    }

    pub fn folio(&self) -> &Folio<H::A> {
        unsafe { Folio::from_raw(self.raw_folio()) }
    }

    pub fn offset(&self) -> usize {
        self.bv.bv_offset as usize
    }

    pub fn len(&self) -> u32 {
        self.bv.bv_len
    }
}

impl<H: FolioHold> Borrow<c::bio_vec> for Bvec<H> {
    fn borrow(&self) -> &c::bio_vec {
        self.bv.borrow()
    }
}

impl<H: FolioHold> Drop for Bvec<H> {
    fn drop(&mut self) {
        unsafe { H::release(self.raw_folio(), self.offset(), self.len() as usize) }
    }
}

/// What a bio of folios owns: each bvec its hold, H, on its folio - released
/// as the bvec's dropped.
pub struct Holds<H: FolioHold>(PhantomData<H>);

impl<H: FolioHold> Default for Holds<H> {
    fn default() -> Self {
        Holds(PhantomData)
    }
}

impl<H: FolioHold> BioOwns for Holds<H> {
    type Bvec = Bvec<H>;
}

impl<H: FolioHold> super::Typed for Holds<H> {}

impl<H: FolioHold> Bio<Holds<H>> {
    /// @v, last: grown into, from its BioAlloc, past what it has room for -
    /// failing as reserve_bvecs() does, @v dropped.
    pub fn push(&mut self, v: Bvec<H>) -> Result<(), Errno> {
        let len = v.len();
        super::reserve_bvecs(&mut self.data.vecs, 1)?;
        self.data.vecs.push(v).expect("a bvec, reserved");
        self.sync(self.bio.0.bi_iter.bi_size + len);
        Ok(())
    }

    pub fn vecs(&self) -> &[Bvec<H>] {
        &self.data.vecs
    }

    /// Its bvecs, lent to @f to add to - within the room it has - and its
    /// size then theirs.
    pub fn with_vecs<R>(&mut self, f: impl FnOnce(&mut BioVecs<Holds<H>>) -> R) -> R {
        let ret = f(&mut self.data.vecs);
        self.sync(self.data.vecs.iter().map(Bvec::len).sum());
        ret
    }

    /// Its bvecs dropped - what they own given back - and its position
    /// emptied with them.
    pub fn release(&mut self) {
        self.data.vecs.clear();
        self.sync(0);
    }

    /// Emptied, for another IO from scratch: its bvecs released, then
    /// bio_reset().
    pub fn clear(&mut self, opf: u32) {
        self.release();
        unsafe { crate::os::bio::sys::reset(self.raw_mut(), ptr::null_mut(), opf) };
    }
}
