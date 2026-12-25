// SPDX-License-Identifier: GPL-2.0

//! Lists. List<E> is a container's tail, its words running to the
//! container's end. ListBuf<E, B> is a List of its own that grows - its
//! entries in a Vec or an InlineVec of u64s, as many as they take - and
//! derefs to a Validated List, each entry having been put there whole by its
//! own methods. ListWriter writes entries front to back into a container's
//! tail, or room for one. Editing a List in place - shrinking an entry,
//! retaining some, removing one - moves the entries after it down, and what
//! holds the List sets its length after. Compact is that edit as a walk,
//! Vec::retain()'s: the List is the kept entries, then a hole, then the
//! entries not yet walked, of a Validated List. Each entry is kept - moved
//! down over the hole, its slack joining it - or dropped into the hole;
//! finish() moves what wasn't walked down, and zeroes the hole, now at the
//! end. The hole's bound, and an edited entry's fitting the room it had, are
//! checks validation made, as the walk's steps are. Offsets into a List are
//! bytes from its start; at_mut() and the like trust one to be an entry's,
//! which is their callers' word.
//!
//! A List's walk measures each entry with a Measure: SelfLen, the entry's own
//! head, or a table - the filesystem's extent entry sizes, which know types
//! newer than this code. What writes an entry checks it against the walk's
//! measure in debug builds, debug_assert_len(): that the walk reads back what
//! was written is init()'s contract - a constructor's own bug, never what's
//! on disk.
//!
//! EntryCursor edits the List at the end of a T in place - find an entry,
//! then insert, remove, splice or resize there - the T's length following.
//! Its positions are byte offsets into the List; list_start is the List's
//! offset in the T. Entries are measured by M, as the List's walk measures
//! them.
//!
//! VecStorage and ReserveIn are what a ListBuf keeps its entries in: storage
//! as long as what's in it, grown by its own allocator or one the caller
//! passes, with flags of its own.

use core::alloc::AllocError;
use core::convert::Infallible;
use core::marker::PhantomData;
use core::ops::Deref;
use crate::dst_room::{self, CopyOf, Cursor, DstInit, DstRoom, NoRoom, Room, Slot, Storage};
use crate::{cast, cast_mut, cast_plain_mut, fits, from_bytes, from_bytes_mut, overrun, plain_bytes,
    plain_bytes_mut, Plain, SelfSized, SetLen, State, Unit, Unsized, Unvalidated, Validated, VStructError};

/// Where a List ends, if not at its last byte: its container's rule, by what
/// an entry holds - the zeroes past a superblock section's last entry, which
/// C's for_each_replicas_entry() stops at.
pub trait ListEnd<E: ?Sized> {
    /// @e, and what follows it, aren't entries: the list ends at it.
    fn ends(e: &E) -> bool;

    /// @rest is padding, after the last entry: the list ends there too.
    #[inline(always)]
    fn padding(_rest: &[u8]) -> bool {
        false
    }
}

/// A list that ends at its last byte, its entries all of it.
pub struct Exact;

impl<E: ?Sized> ListEnd<E> for Exact {
    #[inline(always)]
    fn ends(_: &E) -> bool {
        false
    }
}

/// How long the E at the start of some bytes is, for a walk: as its head
/// says, SelfLen - or a table, an extent entry's in the superblock, which
/// knows types newer than this code. The walk checks it against the bytes.
pub trait Measure<E: ?Sized> {
    fn len_in(&self, b: &[u8]) -> Result<usize, VStructError>;

    fn debug_assert_len(&self, b: &[u8]) {
        if cfg!(debug_assertions) {
            let len = self.len_in(b).unwrap_or_else(|e| panic!("an entry its List can't measure: {e}"));
            assert_eq!(len, b.len(), "{}: an entry its List measures as another length", core::any::type_name::<E>());
        }
    }
}

impl<E: ?Sized, M: Measure<E>> Measure<E> for &M {
    #[inline(always)]
    fn len_in(&self, b: &[u8]) -> Result<usize, VStructError> {
        (**self).len_in(b)
    }
}

#[derive(Clone, Copy, Default)]
pub struct SelfLen;

impl<E: SelfSized + ?Sized> Measure<E> for SelfLen {
    #[inline(always)]
    fn len_in(&self, b: &[u8]) -> Result<usize, VStructError> {
        E::len_in(b)
    }
}

#[inline(always)]
fn entry_len<E: ?Sized>(len: usize, have: usize) -> Result<usize, VStructError> {
    match len {
        0               => Err(ragged::<E>(0)),
        _ if len > have => Err(overrun::<E>(0..len, have)),
        _               => Ok(len),
    }
}

fn ragged<E: ?Sized>(len: usize) -> VStructError {
    VStructError::Ragged { ty: core::any::type_name::<E>(), len }
}

/// A vstruct's entries, one after another from its start[] - its tail, in
/// its state S, each an E, the entry in S: a jset's entries, a superblock's
/// sections, a bset's keys. They end at its end, or where End says.
///
/// Its words are u64s: its container counts in them, so the list starts on
/// a u64 - the container 8 aligned, asserted where it's declared - and is
/// whole u64s. An entry is at its own alignment, no more than that: a jset's
/// are whole u64s, a superblock replicas section's, bytes - packed, one after
/// another, up to 7 zero bytes past the last.
///
/// Its walk is one, Entries, its step by S, WalkState: Validated, each
/// entry's length trusted, as C trusts it - a reference to one is had only as
/// the tail of a Validated container; Unvalidated, each checked against
/// what's left, an error ending the walk.
#[repr(transparent)]
pub struct List<E: ?Sized, S: State, End = Exact> {
    _entries: PhantomData<(S, End, E)>,
    words:    [u64],
}

impl<E: ?Sized, S: State, End> List<E, S, End> {
    /// Its bytes, every one.
    pub fn as_bytes(&self) -> &[u8] {
        plain_bytes(&self.words)
    }

    /// Its u64s, every one.
    pub fn as_u64s(&self) -> &[u64] {
        &self.words
    }

    /// The u64s its entries take.
    pub fn u64s(&self) -> usize {
        self.words.len()
    }

    /// No entries.
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }
}

unsafe impl<E: ?Sized, S: State, End> Unsized for List<E, S, End> {
    type Elem = u64;
    const TAIL: usize = 0;
    const MIN_BYTES: usize = 0;
    const ALIGN: usize = align_of::<u64>();

    fn from_raw(p: *const u8, bytes: usize) -> *const Self {
        <[u64]>::from_raw(p, bytes) as *const Self
    }

    fn from_raw_mut(p: *mut u8, bytes: usize) -> *mut Self {
        <[u64]>::from_raw_mut(p, bytes) as *mut Self
    }
}

impl<E: ?Sized, End> List<E, Validated, End> {
    pub fn empty() -> &'static Self {
        unsafe { &*(&[] as *const [u64] as *const Self) }
    }
}

impl<E, S, End> List<E, S, End>
where
    E: ?Sized,
    S: WalkState<E>,
    End: ListEnd<E>,
{
    pub fn iter(&self) -> Entries<'_, E, S, End>
        where SelfLen: Measure<E>
    {
        self.iter_by(SelfLen)
    }

    pub fn iter_mut(&mut self) -> EntriesMut<'_, E, S, End>
        where SelfLen: Measure<E>
    {
        self.iter_mut_by(SelfLen)
    }

    /// Its entries, each as long as @m says - a table's, not their heads'.
    pub fn iter_by<M: Measure<E>>(&self, m: M) -> Entries<'_, E, S, End, M> {
        Entries { rest: self.as_bytes(), at: 0, m, err: None, _entry: PhantomData }
    }

    pub(crate) fn iter_by_from<M: Measure<E>>(&self, m: M, at: usize) -> Entries<'_, E, S, End, M> {
        let rest = self.as_bytes().get(at..).unwrap_or_default();
        Entries { rest, at, m, err: None, _entry: PhantomData }
    }

    pub fn iter_mut_by<M: Measure<E>>(&mut self, m: M) -> EntriesMut<'_, E, S, End, M> {
        EntriesMut { rest: plain_bytes_mut(&mut self.words), at: 0, m, err: None, _entry: PhantomData }
    }
}

impl<E, End> List<E, Unvalidated, End>
where
    E: SelfSized + Unsized + Plain + ?Sized,
    End: ListEnd<E>,
{
    /// The bytes its whole entries span, from its start: up to where it ends,
    /// or the first that doesn't fit.
    pub fn entries_len(&self) -> usize {
        self.iter().map(size_of_val).sum()
    }

    /// The entry at byte @at, if all of it is there: None at the end, or if
    /// what's there runs past it.
    pub fn at(&self, at: usize) -> Option<&E> {
        from_bytes(self.as_bytes().get(at..)?).ok()
    }

    pub fn at_mut(&mut self, at: usize) -> Option<&mut E> {
        from_bytes_mut(self.as_bytes_mut().get_mut(at..)?).ok()
    }
}

impl<E: ?Sized, End> List<E, Unvalidated, End> {
    /// Its bytes, to edit: any are an Unvalidated one's.
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        plain_bytes_mut(&mut self.words)
    }
}

impl<E, End> List<E, Validated, End>
where
    E: SelfSized + Unsized + ?Sized,
    End: ListEnd<E>,
{
    /// Its entries from byte @at on - for what keeps where its entries are,
    /// as a btree node's sets do.
    ///
    /// # Safety
    /// As at_mut()'s.
    pub unsafe fn iter_from(&self, at: usize) -> Entries<'_, E, Validated, End> {
        self.iter_by_from(SelfLen, at)
    }

    /// The entry at byte @at, to edit - for what keeps where its entries are,
    /// as a write buffer's sorted refs do.
    ///
    /// # Safety
    /// @at is where one of its entries starts: an offset its walk gave, and
    /// no entry before it has moved since.
    pub unsafe fn at_mut(&mut self, at: usize) -> Option<&mut E> {
        let rest = plain_bytes_mut(&mut self.words).get_mut(at..).unwrap_or_default();
        EntriesMut::<E, Validated, End> { rest, at, m: SelfLen, err: None, _entry: PhantomData }.next()
    }

    /// The entries at bytes @a and @b, to edit both: None if they're the
    /// same one.
    ///
    /// # Safety
    /// As at_mut()'s, of each.
    pub unsafe fn at_pair_mut(&mut self, a: usize, b: usize) -> Option<(&mut E, &mut E)> {
        let (lo, hi) = (a.min(b), a.max(b));
        let (l, r) = plain_bytes_mut(&mut self.words).split_at_mut(hi);
        let walk = |rest, at| EntriesMut::<E, Validated, End> { rest, at, m: SelfLen, err: None, _entry: PhantomData };
        let lo_e = walk(l.get_mut(lo..)?, lo).next()?;
        let hi_e = walk(r, hi).next()?;
        Some(if a < b { (lo_e, hi_e) } else { (hi_e, lo_e) })
    }
}

pub trait WalkState<E: ?Sized>: State {
    fn step<'a, M: Measure<E>>(m: &M, rest: &'a [u8]) -> Result<(&'a E, &'a [u8]), Self::Err<VStructError>>;

    fn step_mut<'a, M: Measure<E>>(m: &M, rest: &'a mut [u8])
                                   -> Result<(&'a mut E, &'a mut [u8]), Self::Err<VStructError>>;
}

impl<E: Unsized + ?Sized> WalkState<E> for Validated {
    #[inline(always)]
    fn step<'a, M: Measure<E>>(m: &M, rest: &'a [u8]) -> Result<(&'a E, &'a [u8]), Infallible> {
        let len = Self::check_ok(m.len_in(rest).and_then(|len| entry_len::<E>(len, rest.len())))?;
        let (e, rest) = rest.split_at(len);
        Self::check(fits::<E>(e), || ragged::<E>(len))?;
        Ok((unsafe { &*E::from_raw(e.as_ptr(), len) }, rest))
    }

    #[inline(always)]
    fn step_mut<'a, M: Measure<E>>(m: &M, rest: &'a mut [u8]) -> Result<(&'a mut E, &'a mut [u8]), Infallible> {
        let len = Self::check_ok(m.len_in(rest).and_then(|len| entry_len::<E>(len, rest.len())))?;
        let (e, rest) = rest.split_at_mut(len);
        Self::check(fits::<E>(e), || ragged::<E>(len))?;
        Ok((unsafe { &mut *E::from_raw_mut(e.as_mut_ptr(), len) }, rest))
    }
}

impl<E: Plain + Unsized + ?Sized> WalkState<E> for Unvalidated {
    fn step<'a, M: Measure<E>>(m: &M, rest: &'a [u8]) -> Result<(&'a E, &'a [u8]), VStructError> {
        let len = entry_len::<E>(m.len_in(rest)?, rest.len())?;
        let (e, rest) = rest.split_at(len);
        Ok((cast(e).ok_or_else(|| ragged::<E>(len))?, rest))
    }

    fn step_mut<'a, M: Measure<E>>(m: &M, rest: &'a mut [u8]) -> Result<(&'a mut E, &'a mut [u8]), VStructError> {
        let len = entry_len::<E>(m.len_in(rest)?, rest.len())?;
        let (e, rest) = rest.split_at_mut(len);
        Ok((cast_mut(e).ok_or_else(|| ragged::<E>(len))?, rest))
    }
}

/// A walk of a List's entries, by reference or to edit: each as long as M
/// says, up to where End says the list ends. A walk that can't step - an
/// Unvalidated entry that doesn't fit - ends there, and error() says why; a
/// Validated walk can't fail, and has nowhere to say it did.
macro_rules! entries_walk {
    ($name:ident, $step:ident $(, $mut_:tt)?) => {
        pub struct $name<'a, E: ?Sized, S: State, End = Exact, M = SelfLen> {
            rest:   &'a $($mut_)? [u8],
            at:     usize,
            m:      M,
            err:    Option<S::Err<VStructError>>,
            _entry: PhantomData<(&'a $($mut_)? E, S, End)>,
        }

        impl<'a, E: ?Sized + 'a, S: WalkState<E>, End: ListEnd<E>, M: Measure<E>> Iterator
            for $name<'a, E, S, End, M>
        {
            type Item = &'a $($mut_)? E;

            fn next(&mut self) -> Option<Self::Item> {
                let rest = core::mem::take(&mut self.rest);
                let len = rest.len();
                if len == 0 || End::padding(rest) {
                    return None;
                }
                match S::$step(&self.m, rest) {
                    Ok((e, _)) if End::ends(e) => None,
                    Ok((e, rest)) => {
                        let step = len - rest.len();
                        match S::check_some(self.at.checked_add(step), || VStructError::Overrun {
                            ty: core::any::type_name::<E>(), want: step, have: usize::MAX - self.at,
                        }) {
                            Ok(at) => {
                                self.at = at;
                                self.rest = rest;
                                Some(e)
                            }
                            Err(err) => {
                                self.err = Some(err);
                                None
                            }
                        }
                    }
                    Err(err) => {
                        self.err = Some(err);
                        None
                    }
                }
            }
        }

        /// Where the next entry starts, or where the walk ended at an error:
        /// what past it isn't entries, to show.
        impl<'a, E: ?Sized + 'a, S: WalkState<E>, End: ListEnd<E>, M: Measure<E>> EntryWalk
            for $name<'a, E, S, End, M>
        {
            fn offset(&self) -> usize {
                self.at
            }
        }

        impl<'a, E: ?Sized, S: State, End, M> $name<'a, E, S, End, M> {
            pub fn bytes_left(&self) -> usize {
                self.rest.len()
            }
        }

        impl<'a, E: ?Sized + 'a, End, M> UnvalidatedWalk for $name<'a, E, Unvalidated, End, M>
        where
            Unvalidated: WalkState<E>,
            End: ListEnd<E>,
            M: Measure<E>,
        {
            fn error(&self) -> Option<VStructError> {
                self.err
            }
        }
    };
}
entries_walk!(Entries, step);
entries_walk!(EntriesMut, step_mut, mut);

impl<E: ?Sized, S: State<Err<VStructError>: Copy>, End, M: Clone> Clone for Entries<'_, E, S, End, M> {
    fn clone(&self) -> Self {
        Entries { rest: self.rest, at: self.at, m: self.m.clone(), err: self.err, _entry: PhantomData }
    }
}

impl<'a, E: ?Sized> Entries<'a, E, Unvalidated> {
    /// The entries in @rest: a container's, from its start[] - or an ioctl's
    /// reply, one after another.
    pub fn new(rest: &'a [u8]) -> Self {
        Entries { rest, at: 0, m: SelfLen, err: None, _entry: PhantomData }
    }
}

impl<'a, E: ?Sized> EntriesMut<'a, E, Validated> {
    /// A container's entries, to edit, had without its header.
    ///
    /// # Safety
    /// @rest is a Validated container's entry bytes: exactly what its List
    /// would walk.
    pub unsafe fn of_bytes(rest: &'a mut [u8]) -> Self {
        EntriesMut { rest, at: 0, m: SelfLen, err: None, _entry: PhantomData }
    }
}

/// A walk over entries that knows where it is: offset() is where the entry
/// next() returns starts, in bytes from where the walk did - as an entry's
/// own length is.
pub trait EntryWalk: Iterator + Sized {
    fn offset(&self) -> usize;

    /// Each entry with its offset().
    fn with_offsets(self) -> WithOffsets<Self> {
        WithOffsets(self)
    }
}

/// An Unvalidated walk, which ends at an entry that can't be one - and says
/// why.
pub trait UnvalidatedWalk: EntryWalk {
    fn error(&self) -> Option<VStructError>;

    /// Its entries, then - if it ended at one that couldn't be - why, an Err:
    /// for what reports a bad entry.
    fn checked(self) -> Checked<Self> {
        Checked { walk: self, done: false }
    }
}

pub struct WithOffsets<I>(I);

impl<I: EntryWalk> Iterator for WithOffsets<I> {
    type Item = (usize, I::Item);

    fn next(&mut self) -> Option<Self::Item> {
        let at = self.0.offset();
        self.0.next().map(|e| (at, e))
    }
}

pub struct Checked<W> {
    walk: W,
    done: bool,
}

impl<W: UnvalidatedWalk> Iterator for Checked<W> {
    type Item = Result<W::Item, VStructError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let e = self.walk.next();
        self.done = e.is_none();
        e.map(Ok).or_else(|| self.walk.error().map(Err))
    }
}

impl<W: UnvalidatedWalk> EntryWalk for Checked<W> {
    fn offset(&self) -> usize {
        self.walk.offset()
    }
}

#[inline(always)]
fn make_entry<E, M, R>(m: &M, room: &mut R, at: usize, e: impl DstInit<E>) -> Result<usize, R::Err>
where
    E: ?Sized,
    M: Measure<E>,
    R: Room,
{
    let n = e.init(room, at)?;
    m.debug_assert_len(unsafe { core::slice::from_raw_parts(room.base().wrapping_add(at), n) });
    Ok(n)
}

pub fn entries_by<E, M, J>(m: M, entries: J) -> EntriesBy<E, M, J::IntoIter>
where
    E: ?Sized + Unsized,
    M: Measure<E>,
    J: IntoIterator<Item: DstInit<E>, IntoIter: Clone>,
{
    EntriesBy(m, entries.into_iter(), PhantomData)
}

pub struct EntriesBy<E: ?Sized, M, J>(M, J, PhantomData<fn() -> *const E>);

unsafe impl<E, M, J> DstInit<List<E, Validated>> for EntriesBy<E, M, J>
where
    E: ?Sized + Unsized,
    M: Measure<E>,
    J: Iterator<Item: DstInit<E>> + Clone,
{
    #[inline]
    fn size_at(&self, at: usize) -> usize {
        let n = self.1.clone().fold(0, |end, e| e.size_at(end));
        let Some(end) = at.checked_add(n) else { crate::bug!() };
        end
    }

    #[inline]
    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        let m = self.0;
        let mut err = None;
        let (_, end) = self.1.fold((room, Some(at)), #[inline(always)] |(r, end), e| {
            let end = end.and_then(|at| match make_entry(&m, r, at, e) {
                Ok(made) => Some(at.wrapping_add(made)),
                Err(e) => {
                    err = Some(e);
                    None
                }
            });
            (r, end)
        });
        if let Some(e) = err {
            return Err(e);
        }
        Ok(end.map_or(0, |end| end.wrapping_sub(at)))
    }
}

pub struct ListWriter<'a, E: ?Sized> {
    slot: Slot<'a, List<E, Validated>>,
    at:   usize,
}

fn no_room<E: ?Sized>(e: NoRoom) -> VStructError {
    VStructError::Overrun { ty: core::any::type_name::<E>(), want: e.need, have: e.have }
}

impl<'a, E: ?Sized> ListWriter<'a, E> {
    pub fn new<U: Unit>(room: &'a mut [U]) -> Self {
        ListWriter { slot: Slot::of(room), at: 0 }
    }

    pub fn u64s(&self) -> usize {
        self.at.div_ceil(size_of::<u64>())
    }

    pub fn room(&self) -> usize {
        (self.slot.room() - self.at) / size_of::<u64>()
    }

    pub fn push_list(&mut self, l: &List<E, Validated>) -> Result<(), VStructError> {
        self.at += self.slot.slot::<List<E, Validated>>(self.at, size_of_val(l)).map_err(no_room::<E>)?
            .copy(l).as_bytes().len();
        Ok(())
    }

    #[inline(always)]
    pub fn push(&mut self, init: impl DstInit<E>) -> Result<(), VStructError>
    where
        E: Unsized,
        SelfLen: Measure<E>,
    {
        let n = make_entry(&SelfLen, &mut self.slot, self.at, init).map_err(no_room::<E>)?;
        self.at = self.at.wrapping_add(n);
        Ok(())
    }
}

impl<E: ?Sized, End> List<E, Validated, End> {
    /// Its entries replaced by @f's, one after another from its start, and
    /// zeroes past the last: what a section's list ends at, or pads to its
    /// end with.
    pub fn rewrite<R>(&mut self, f: impl FnOnce(&mut ListWriter<'_, E>) -> R) -> R {
        self.words.fill(0);
        f(&mut ListWriter::new(&mut self.words))
    }
}

impl<E, End> List<E, Validated, End>
where
    E: SelfSized + Unsized + ?Sized,
{
    /// The entries @keep says to, moved to its front, and zeroes past them:
    /// the bytes they take.
    pub fn retain_front(&mut self, mut keep: impl FnMut(&E) -> bool) -> usize
    where
        End: ListEnd<E>,
    {
        let mut c = self.compact();
        while c.next(|e| (keep(e), ())).is_some() {}
        c.finish()
    }
}

impl<E: ?Sized, End> List<E, Validated, End> {
    pub fn compact(&mut self) -> Compact<'_, E, End> {
        Compact { tail: plain_bytes_mut(&mut self.words), hole: 0, kept: 0, ended: false, _entry: PhantomData }
    }
}

pub struct Compact<'a, E: ?Sized, End> {
    tail:   &'a mut [u8],
    hole:   usize,
    kept:   usize,
    ended:  bool,
    _entry: PhantomData<(&'a mut E, End)>,
}

impl<'a, E, End> Compact<'a, E, End>
where
    E: ?Sized + SelfSized + Unsized,
    End: ListEnd<E>,
{
    pub fn next<R>(&mut self, f: impl FnOnce(&mut DstRoom<E>) -> (bool, R)) -> Option<R> {
        if self.ended {
            return None;
        }
        let tail = core::mem::take(&mut self.tail);
        let (r, tail) = self.step(tail, f);
        self.tail = tail;
        r
    }

    #[inline(always)]
    fn step<R>(&mut self, tail: &'a mut [u8], f: impl FnOnce(&mut DstRoom<E>) -> (bool, R))
               -> (Option<R>, &'a mut [u8]) {
        let (hole, have) = (self.hole, tail.len());
        let Ok(rest) = Validated::check_some(tail.get_mut(hole..), || overrun::<E>(0..hole, have));
        let len = rest.len();
        if len == 0 || End::padding(rest) {
            self.ended = true;
            return (None, tail);
        }
        let Ok((e, after)) = Validated::step_mut(&SelfLen, rest);
        if End::ends(e) {
            self.ended = true;
            return (None, tail);
        }
        let n = len - after.len();
        let e = DstRoom::of_mut(e);
        let (keep, r) = f(e);
        let kept = if keep { size_of_val::<E>(e).next_multiple_of(<E as SelfSized>::ALIGN) } else { 0 };
        let Ok(()) = Validated::check(kept <= n, || overrun::<E>(0..kept, n));
        tail.copy_within(hole..hole + kept, 0);
        (self.hole, self.kept) = (hole + n - kept, self.kept + kept);
        (Some(r), &mut tail[kept..])
    }

    pub fn finish(self) -> usize {
        let (hole, tail) = (self.hole, self.tail);
        if self.ended {
            tail.fill(0);
            return self.kept;
        }
        let have = tail.len();
        let Ok(rest) = Validated::check_some(have.checked_sub(hole), || overrun::<E>(0..hole, have));
        tail.copy_within(hole.., 0);
        tail[rest..].fill(0);
        self.kept + rest
    }
}

pub struct EntryCursor<'c, C: ?Sized, T: ?Sized, E: ?Sized, End, M, L> {
    c:          &'c mut C,
    list:       L,
    m:          M,
    list_start: usize,
    at:         usize,
    _t:         PhantomData<fn(&mut T) -> (&mut E, End)>,
}

impl<'c, C, T, E, End, M, L> EntryCursor<'c, C, T, E, End, M, L>
where
    C: ?Sized + Cursor<T>,
    T: ?Sized + SelfSized + Unsized,
    E: ?Sized,
    L: Fn(&mut T) -> &mut List<E, Validated, End>,
{
    pub(crate) fn new(c: &'c mut C, list: L, m: M) -> Self {
        let t: &mut T = c.room_mut();
        let t_len = size_of_val(t);
        let t_end = (&raw const *t).cast::<u8>().wrapping_add(t_len);
        let l = list(t);
        assert!(core::ptr::eq(l.as_bytes().as_ptr_range().end, t_end), "an entry cursor in a List not at its T's end");
        let list_start = t_len - l.as_bytes().len();
        EntryCursor { c, list, m, list_start, at: 0, _t: PhantomData }
    }
}

impl<C, T, E, End, M, L> EntryCursor<'_, C, T, E, End, M, L>
where
    C: ?Sized + Cursor<T>,
    T: ?Sized + SelfSized + Unsized + SetLen<Head: Plain>,
    E: ?Sized + Unsized,
    End: ListEnd<E>,
    M: Measure<E>,
    L: Fn(&mut T) -> &mut List<E, Validated, End>,
{
    pub fn find(&mut self, mut f: impl FnMut(usize, &E) -> bool) -> bool {
        let mut w = (self.list)(self.c.room_mut()).iter_by_from(&self.m, self.at);
        let (at, found) = loop {
            let o = w.offset();
            match w.next() {
                Some(e) if f(o, e) => break (o, true),
                Some(_)            => {}
                None               => break (o, false),
            }
        };
        self.at = at;
        found
    }

    pub fn offset(&self) -> usize {
        self.at
    }

    fn span(&mut self, n: usize) -> (usize, usize) {
        let at = self.at;
        let mut w = (self.list)(self.c.room_mut()).iter_by_from(&self.m, at);
        let old = (0..n).map(|_| w.next().map_or_else(|| panic!("{n} entries from byte {at}, past its List's end"), size_of_val))
            .sum();
        (old, w.bytes_left())
    }

    fn rewrite(&mut self, (old, tail): (usize, usize), new: usize, f: impl FnOnce(&M, &mut [u8])) -> Result<(), C::Err> {
        let at = self.list_start + self.at;
        let (t_old, t_new) = (at + old + tail, T::fits(at + new + tail));
        let b = unsafe { self.c.room_bytes(t_new.max(t_old)) }?;
        b.copy_within(at + old..t_old, at + new);
        b[t_new..].fill(0);
        f(&self.m, &mut b[at..at + new]);
        T::set_len(cast_plain_mut(b).expect("a T's head, at its start"), t_new);
        Ok(())
    }

    pub fn splice(&mut self, n: usize, init: impl DstInit<E>) -> Result<(), C::Err> {
        let (span, need) = (self.span(n), init.size());
        self.rewrite(span, need, |m, b| {
            let Ok(_) = init.init(&mut unsafe { dst_room::Exact::new(b.as_mut_ptr(), need) }, 0) else { crate::bug!() };
            m.debug_assert_len(b);
        })
    }

    pub fn insert(&mut self, init: impl DstInit<E>) -> Result<(), C::Err> {
        self.splice(0, init)
    }

    pub fn remove_current(&mut self) {
        let span = self.span(1);
        self.rewrite(span, 0, |_, _| {}).expect("a T shrunk, in its room");
    }

    pub fn resize_current(&mut self, bytes: usize) -> Result<(), C::Err>
    where
        E: SetLen<Head: Plain>,
    {
        let span @ (old, _) = self.span(1);
        E::fits(bytes);
        self.rewrite(span, bytes, |m, b| {
            b[old.min(bytes)..].fill(0);
            E::set_len(cast_plain_mut(b).expect("an entry's head, at its start"), bytes);
            m.debug_assert_len(b);
        })
    }
}

pub trait VecStorage: Storage {
    fn capacity(&self) -> usize;

    fn extend_init<T: ?Sized + Unsized>(&mut self, init: impl DstInit<T>)
        -> Result<&mut T, NoRoom>;

    fn truncate(&mut self, len: usize);

    fn remove_range(&mut self, r: core::ops::Range<usize>);
}

pub trait ReserveIn<B>: VecStorage {
    fn reserve_in(&mut self, additional: usize, alloc: B) -> Result<(), AllocError>;
}

pub struct ListBuf<E: ?Sized, B> {
    _entries: PhantomData<fn() -> *const E>,
    buf:      B,
}

impl<E: ?Sized, B: Default> Default for ListBuf<E, B> {
    fn default() -> Self {
        ListBuf { _entries: PhantomData, buf: Default::default() }
    }
}

impl<E: SelfSized + Unsized + ?Sized, B: VecStorage<Elem = u64>> ListBuf<E, B> {
    const UNIT: () = assert!(<E as SelfSized>::ALIGN == align_of::<u64>(), "a ListBuf's entries, not whole words");

    pub fn with_storage(mut buf: B) -> Self {
        buf.truncate(0);
        ListBuf { _entries: PhantomData, buf }
    }

    fn words(&self) -> &[u64] {
        let () = Self::UNIT;
        self.buf.elems()
    }

    fn words_mut(&mut self) -> &mut [u64] {
        let () = Self::UNIT;
        self.buf.elems_mut()
    }

    fn list_mut(&mut self) -> &mut List<E, Validated> {
        unsafe { &mut *(self.words_mut() as *mut [u64] as *mut List<E, Validated>) }
    }

    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    pub fn reserve<A>(&mut self, u64s: usize, alloc: A) -> Result<(), AllocError>
    where
        B: ReserveIn<A>,
    {
        self.buf.reserve_in(u64s, alloc)
    }

    pub fn clear(&mut self) {
        self.buf.truncate(0)
    }

    pub fn push(&mut self, init: impl DstInit<E>) {
        self.extend(init);
    }

    pub fn push_mut(&mut self, init: impl DstInit<E>) -> &mut E {
        self.extend(init)
    }

    #[inline]
    fn extend<T: ?Sized + Unsized>(&mut self, init: impl DstInit<T>) -> &mut T {
        let Ok(e) = self.buf.extend_init(init) else { crate::bug!() };
        e
    }

    pub fn append(&mut self, src: &mut Self) {
        let u64s = src.u64s();
        self.move_u64s(src, u64s)
    }

    pub fn move_from(&mut self, src: &mut Self, room: usize) {
        let mut u64s = 0;
        for e in src.iter() {
            let next = u64s + size_of_val(e) / size_of::<u64>();
            if self.u64s() + next > room {
                break;
            }
            u64s = next;
        }
        self.move_u64s(src, u64s)
    }

    fn move_u64s(&mut self, src: &mut Self, u64s: usize) {
        self.extend::<[u64]>(CopyOf(&src.buf.elems()[..u64s]));
        src.remove_u64s(0, u64s);
    }

    pub fn drop_front(&mut self, n: usize) {
        let mut entries = self.iter();
        let u64s = (0..n).map(|_| entries.next().map(|e| size_of_val(e) / size_of::<u64>())
                .unwrap_or_else(|| panic!("the first {n} entries of a ListBuf of fewer")))
            .sum();
        self.remove_u64s(0, u64s);
    }

    fn remove_u64s(&mut self, at: usize, u64s: usize) {
        self.buf.remove_range(at..at + u64s);
    }

    fn compact<R>(&mut self, f: impl FnOnce(&mut Compact<'_, E, Exact>) -> R) -> R {
        let mut c = self.list_mut().compact();
        let r = f(&mut c);
        let bytes = c.finish();
        self.buf.truncate(bytes / size_of::<u64>());
        r
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&E) -> bool) {
        self.compact(|c| while c.next(|e| (keep(e), ())).is_some() {})
    }

    pub fn remove_at(&mut self, at: usize) -> bool {
        let Some(len) = self.iter().with_offsets().find(|&(o, _)| o == at).map(|(_, e)| size_of_val(e)) else {
            return false;
        };
        self.remove_u64s(at / size_of::<u64>(), len / size_of::<u64>());
        true
    }

    pub fn iter_mut(&mut self) -> EntriesMut<'_, E, Validated> {
        self.list_mut().iter_mut()
    }

    pub fn try_for_each_shrink<Err>(&mut self, mut f: impl FnMut(&mut DstRoom<E>) -> Result<(), Err>)
                                    -> Result<(), Err> {
        self.compact(|c| {
            while let Some(r) = c.next(|e| (true, f(e))) {
                r?;
            }
            Ok(())
        })
    }

    pub fn shrink_front<R>(&mut self, f: impl FnOnce(&mut DstRoom<E>) -> R) -> R {
        self.compact(|c| c.next(|e| (true, f(e))).unwrap_or_else(|| panic!("the front entry of an empty ListBuf")))
    }

    /// # Safety
    /// @at is where one of its entries starts: an offset its walk gave, and
    /// no entry before it has moved since.
    pub unsafe fn at_mut(&mut self, at: usize) -> Option<&mut E> {
        unsafe { self.list_mut().at_mut(at) }
    }

    /// # Safety
    /// As at_mut()'s, of each.
    pub unsafe fn at_pair_mut(&mut self, a: usize, b: usize) -> Option<(&mut E, &mut E)> {
        unsafe { self.list_mut().at_pair_mut(a, b) }
    }

    pub fn as_mut_ptr(&mut self) -> *mut u64 {
        self.words_mut().as_mut_ptr()
    }
}

impl<E: SelfSized + Unsized + ?Sized, B: VecStorage<Elem = u64>> Deref for ListBuf<E, B> {
    type Target = List<E, Validated>;

    fn deref(&self) -> &List<E, Validated> {
        unsafe { &*(self.words() as *const [u64] as *const List<E, Validated>) }
    }
}
