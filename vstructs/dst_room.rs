// SPDX-License-Identifier: GPL-2.0

//! DstRoom<T>: one T - SelfSized, its head saying how long it is - with room to
//! grow into: ArrayVec's, for a single value. Its storage is a T, as long as its
//! room. What a room is lent as, &mut DstRoom<T>, and what a Box of one grows.
//!
//! DstRoomIn<T, B>: a room in storage B - room() - and its T. B is [E; N], its
//! room a type parameter, or an InlineOrBoxed - InlineVec's, for a single value:
//! its room in itself, and once that's outgrown, a boxed slice. Or an
//! AlignedBox<[E], A>, for storage IO needs aligned further. Or a Box of any
//! storage - of MappedPages, a bio's own pages.
//!
//! A room holds a T in T's state: what each way of making one here says, and
//! what its Deref trusts.
//!
//! A DstRoomIn's storage is its own element type, not T's: a T's tail may be
//! bytes under a header of words, as a typed key's value is under its bkey.

use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::alloc::AllocError;
use crate::{cast_plain_mut, plain_bytes, unit_bytes, unit_bytes_mut, DstDefault, Unit,
    DstHead, EntryWalk, InState, List, ListEnd, Measure, Plain, SelfSized, SetLen, Unsized,
    Validated};
use pin_init::{init, init_zeroed, zeroed, Init, Zeroable, ZeroableOption};

/// A T as long as its room - its metadata the room's - the T itself as long as
/// its head says: never handed out at the room's length.
#[repr(transparent)]
#[rustc_has_incoherent_inherent_impls]
pub struct DstRoom<T: ?Sized>(T);

#[repr(transparent)]
#[rustc_has_incoherent_inherent_impls]
pub struct DstRoomIn<T: ?Sized, B: ?Sized> {
    _t:  PhantomData<fn() -> *const T>,
    buf: B,
}

/// A DstRoomIn's storage: an array of plain elements, its length a type
/// parameter or a value - or an InlineOrBoxed's, which grows.
pub trait Storage {
    type Elem: Unit;

    fn elems(&self) -> &[Self::Elem];
    fn elems_mut(&mut self) -> &mut [Self::Elem];

    /// All of it, grown to at least @n elements if it grows - what it didn't
    /// have zeroed. A fixed room doesn't, and is what it is.
    fn grow(&mut self, _n: usize) -> &mut [Self::Elem] {
        self.elems_mut()
    }
}

impl<E: Unit> Storage for [E] {
    type Elem = E;

    fn elems(&self) -> &[E] {
        self
    }

    fn elems_mut(&mut self) -> &mut [E] {
        self
    }
}

impl<E: Unit, const N: usize> Storage for [E; N] {
    type Elem = E;

    fn elems(&self) -> &[E] {
        self
    }

    fn elems_mut(&mut self) -> &mut [E] {
        self
    }
}

impl<S: ?Sized + Storage> Storage for &mut S {
    type Elem = S::Elem;

    fn elems(&self) -> &[S::Elem] {
        (**self).elems()
    }

    fn elems_mut(&mut self) -> &mut [S::Elem] {
        (**self).elems_mut()
    }

    fn grow(&mut self, n: usize) -> &mut [S::Elem] {
        (**self).grow(n)
    }
}

/// A Storage as long as what's in it, within its capacity: a Vec's, an
/// InlineVec's - what a ListBuf keeps its entries in.
pub trait VecStorage: Storage {
    fn capacity(&self) -> usize;

    /// @n more, zeroed, if there's room for them: None, never a reallocation,
    /// if there isn't.
    fn extend_zeroed(&mut self, n: usize) -> Option<&mut [Self::Elem]>;

    fn truncate(&mut self, len: usize);
}

/// A VecStorage grown by allocator @B: its own, or one its caller made for
/// the growth - with flags of its own.
pub trait ReserveIn<B>: VecStorage {
    /// Room for @additional more, from @alloc.
    fn reserve_in(&mut self, additional: usize, alloc: B) -> Result<(), AllocError>;
}

impl<T: ?Sized + DstDefault + Unsized, B: Storage> DstRoomIn<T, B> {
    /// @buf as a room, T's default value at its front - its head's Default,
    /// no tail: of storage it owns, or borrows.
    pub fn init_storage(buf: B) -> Self {
        Self::new_with(buf, collect(T::Head::default(), core::iter::empty::<T::Elem>()))
            .unwrap_or_else(|e| panic!("{e:?}: {}'s default, in its room", core::any::type_name::<T>()))
    }
}

impl<'a, T: ?Sized + SelfSized, E: Unit> DstRoomIn<T, &'a mut [E]> {
    /// Its T, for as long as it was lent: the room given up.
    pub fn into_mut(self) -> &'a mut T {
        let () = Self::ALIGNED;
        unsafe { &mut *T::from_thin(self.buf.as_mut_ptr().cast()).cast_mut() }
    }
}

impl<T: ?Sized + SelfSized + Unsized, B: Storage> DstRoomIn<T, B> {
    /// @buf as a room, the T @init makes at its front - grown for it, if it
    /// grows: NoRoom if it can't hold it.
    pub fn new_with(buf: B, init: impl DstInit<T>) -> Result<Self, NoRoom> {
        let mut r = DstRoomIn { _t: PhantomData, buf };
        write(&mut r, init, 0)?;
        Ok(r)
    }

    /// The T @init makes, in storage of its own: NoRoom if it can't hold it.
    pub fn init(init: impl DstInit<T>) -> Result<Self, NoRoom>
    where
        B: Zeroable,
    {
        Self::new_with(zeroed(), init)
    }
}

/// T's default value, and the rest room for it to grow into.
impl<T: ?Sized + DstDefault + Unsized, B: Storage + Zeroable> Default for DstRoomIn<T, B> {
    fn default() -> Self {
        Self::init_storage(zeroed())
    }
}

/// Any bytes are a T: the one its head says.
impl<T: ?Sized + SelfSized + Plain + DstHead<Head: Plain>, B: Storage + Zeroable> DstRoomIn<T, B> {
    /// The T @head says, zeroes past it. Panics if the room can't hold as
    /// many as it says.
    pub fn with_head(head: T::Head) -> Self {
        let mut r: Self = DstRoomIn { _t: PhantomData, buf: zeroed() };
        unit_bytes_mut(r.buf.elems_mut())[..size_of::<T::Head>()].copy_from_slice(plain_bytes(&head));
        if let Err(e) = T::len_in(unit_bytes(r.buf.elems())) {
            panic!("{e}, in its room");
        }
        r
    }
}

impl<T: ?Sized + SelfSized + Unsized, B: Storage + Zeroable> DstRoomIn<T, B> {
    /// init(), made in place: for a room too big for the stack. Panics if it
    /// can't hold the T @init makes.
    pub fn init_in_place(init: impl DstInit<T>) -> impl Init<Self> {
        init!(Self { _t: PhantomData, buf <- init_zeroed() }).chain(move |r: &mut Self| {
            write(r, init, 0).unwrap_or_else(|e| panic!("{e:?}: a {}, in its room", core::any::type_name::<T>()));
            Ok(())
        })
    }
}

impl<T: ?Sized, B: Storage<Elem: Copy>> DstRoomIn<T, B> {
    /// Its room moved to @new, zeroed: as much of its storage as fits copied.
    /// The storage, not the T: a T read in parts - a superblock's header,
    /// before the rest - can say it's longer than its room, which is why that's
    /// grown.
    pub fn realloc_into(&mut self, mut new: B) {
        let keep = self.buf.elems().len().min(new.elems().len());
        new.elems_mut()[..keep].copy_from_slice(&self.buf.elems()[..keep]);
        self.buf = new;
    }
}

impl<T: ?Sized, B: Storage + ?Sized> DstRoomIn<T, B> {
    /// Its room, in bytes: the most the T may grow to.
    pub fn capacity(&self) -> usize {
        size_of_val(self.buf.elems())
    }

    /// All of its storage, the T first: for a T made in place, as by
    /// unpacking one.
    pub fn elems(&self) -> &[B::Elem] {
        self.buf.elems()
    }

    /// XXX: known soundness issue w.r.t. value type: any elements written
    /// under a T in T's state - Validated, if T is.
    pub fn elems_mut(&mut self) -> &mut [B::Elem] {
        self.buf.elems_mut()
    }

    /// What it's stored in: for what it does besides hold the T - its IO.
    pub fn storage(&self) -> &B {
        &self.buf
    }
}

impl<T: ?Sized + SelfSized, B: Storage + ?Sized> DstRoomIn<T, B> {
    const ALIGNED: () = assert!(T::ALIGN <= align_of::<B::Elem>(),
                                "a DstRoomIn's storage, less aligned than what it holds");
}

impl<T: ?Sized + SelfSized + Unsized, B: Storage + ?Sized> DstRoomIn<T, B> {
    /// Its storage, as the room its T is in.
    pub fn room(&self) -> &DstRoom<T> {
        let () = Self::ALIGNED;
        let b = unit_bytes(self.buf.elems());
        unsafe { &*(T::from_raw(b.as_ptr(), b.len()) as *const DstRoom<T>) }
    }

    /// room(), to edit.
    pub fn room_mut(&mut self) -> &mut DstRoom<T> {
        let () = Self::ALIGNED;
        let b = unit_bytes_mut(self.buf.elems_mut());
        unsafe { DstRoom::from_raw_mut(b.as_mut_ptr(), b.len()) }
    }
}

impl<T: ?Sized + SelfSized + Unsized, B: Storage + ?Sized> Deref for DstRoomIn<T, B> {
    type Target = T;

    fn deref(&self) -> &T {
        self.room()
    }
}

impl<T: ?Sized + SelfSized + Unsized, B: Storage + ?Sized> DerefMut for DstRoomIn<T, B> {
    fn deref_mut(&mut self) -> &mut T {
        self.room_mut()
    }
}

/// A T that won't fit: @need bytes, where its room has @have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoRoom {
    pub need: usize,
    pub have: usize,
}

impl core::fmt::Display for NoRoom {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "needs {} bytes, its room has {}", self.need, self.have)
    }
}

/// A T as its constructor makes it, not yet anywhere: how long it is, and how
/// it's written in a place that long - which holds no T till it has. What a
/// room is made holding, DstRoomIn::new_with(), and what Cursor::set() puts
/// where a cursor holds one.
pub trait DstInit<T: ?Sized> {
    /// Its length, in bytes: NoRoom if no T can be that long.
    fn size(&self) -> Result<usize, NoRoom>;

    /// The T written at @slot, every byte of it.
    ///
    /// # Safety
    /// @slot is the place of a T size() bytes long - not yet one.
    unsafe fn init(self, slot: *mut T);
}

/// A copy of @0: its bytes.
pub struct CopyOf<'a, T: ?Sized>(pub &'a T);

impl<T: ?Sized> DstInit<T> for CopyOf<'_, T> {
    fn size(&self) -> Result<usize, NoRoom> {
        Ok(size_of_val(self.0))
    }

    unsafe fn init(self, slot: *mut T) {
        unsafe { core::ptr::copy_nonoverlapping((self.0 as *const T).cast::<u8>(), slot.cast::<u8>(), size_of_val(self.0)) }
    }
}

/// A T of @head, its tail the A @tail makes - its elements, an iterator of
/// them; its List, entries_by(); its arm, the arm's constructor: a DST's
/// constructor. Its length is set as T's head says it, NoRoom past what that
/// can, and it's padded to T's alignment with zeroes.
pub fn collect<T, A, I>(head: T::Head, tail: I) -> Collect<T, A, I>
where
    T: ?Sized + Unsized + SetLen,
    A: ?Sized + Unsized,
    I: DstInit<A>,
{
    Collect { head, tail, _t: PhantomData }
}

pub struct Collect<T: ?Sized + DstHead, A: ?Sized, I> {
    head: T::Head,
    tail: I,
    _t:   PhantomData<fn() -> (*const T, *const A)>,
}

impl<T: ?Sized + Unsized + SetLen, A: ?Sized + Unsized, I: DstInit<A>> DstInit<T> for Collect<T, A, I> {
    #[inline]
    fn size(&self) -> Result<usize, NoRoom> {
        T::fits((T::TAIL + self.tail.size()?).max(T::MIN_BYTES).next_multiple_of(T::ALIGN))
    }

    #[inline]
    unsafe fn init(mut self, slot: *mut T) {
        let size = self.size().expect("a collect's size, as its slot was made");
        let len = self.tail.size().expect("a collect's tail, as its size was");
        T::set_len(&mut self.head, size);
        let b = slot.cast::<u8>();
        unsafe {
            core::ptr::copy_nonoverlapping((&raw const self.head).cast::<u8>(), b, T::TAIL.min(size_of::<T::Head>()));
            self.tail.init(A::from_raw_mut(b.add(T::TAIL), len));
            b.add(T::TAIL + len).write_bytes(0, size - T::TAIL - len);
        }
    }
}

/// Elements, each by value: what they're collected into.
impl<I: Iterator<Item: Plain> + Clone> DstInit<[I::Item]> for I {
    #[inline]
    fn size(&self) -> Result<usize, NoRoom> {
        let n = match self.size_hint() {
            (lo, Some(hi)) if lo == hi => lo,
            _                          => self.clone().count(),
        };
        Ok(n * size_of::<I::Item>())
    }

    #[inline]
    unsafe fn init(self, slot: *mut [I::Item]) {
        let (elems, len) = (slot.cast::<I::Item>(), slot.len());
        let mut n = 0;
        for e in self {
            assert!(n < len, "a collect's elements, more than it said");
            unsafe { elems.add(n).write_unaligned(e) };
            n += 1;
        }
        assert!(n == len, "a collect's elements, fewer than it said");
    }
}

/// A List of the entries @entries make, each as long as @m says - its walk's
/// measure: SelfLen, its own head - and zeroes to the u64.
pub fn entries_by<E, M, J>(m: M, entries: J) -> EntriesBy<E, M, J::IntoIter>
where
    E: ?Sized + Unsized,
    M: Measure<E>,
    J: IntoIterator<Item: DstInit<E>, IntoIter: Clone>,
{
    EntriesBy(m, entries.into_iter(), PhantomData)
}

pub struct EntriesBy<E: ?Sized, M, J>(M, J, PhantomData<fn() -> *const E>);

impl<E, M, J> DstInit<List<E, Validated>> for EntriesBy<E, M, J>
where
    E: ?Sized + Unsized,
    M: Measure<E>,
    J: Iterator<Item: DstInit<E>> + Clone,
{
    #[inline]
    fn size(&self) -> Result<usize, NoRoom> {
        let len = self.1.clone().try_fold(0, |len, e| Ok(len + e.size()?))?;
        Ok(len.next_multiple_of(size_of::<u64>()))
    }

    #[inline]
    unsafe fn init(self, slot: *mut List<E, Validated>) {
        let (p, len) = (slot.cast::<u8>(), self.size().expect("a List's size, as its slot was made"));
        let mut at = 0;
        for e in self.1 {
            let n = e.size().expect("an entry's size, as its List's was");
            assert!(at + n <= len, "a List's entries, longer than they said");
            unsafe { e.init(E::from_raw_mut(p.add(at), n)) };
            self.0.assert_len(unsafe { core::slice::from_raw_parts(p.add(at), n) });
            at += n;
        }
        unsafe { p.add(at).write_bytes(0, len - at) };
    }
}

impl<T: ?Sized + SelfSized + Unsized> DstRoom<T> {
    /// The room @t is in: as long as it - one it can shrink in.
    pub fn of_mut(t: &mut T) -> &mut Self {
        unsafe { &mut *(t as *mut T as *mut Self) }
    }

    /// The room at @p, @bytes long.
    ///
    /// # Safety
    /// @p is a T, the caller's to edit for 'a, and the @bytes from it,
    /// initialized, are its room.
    pub unsafe fn from_raw_mut<'a>(p: *mut u8, bytes: usize) -> &'a mut Self {
        unsafe { &mut *(T::from_raw_mut(p, bytes) as *mut Self) }
    }

    /// Its room, in bytes from the T's start: what the T may grow to where it
    /// is.
    pub fn capacity(&self) -> usize {
        size_of_val(self)
    }

    /// NoRoom if a T of @bytes won't fit.
    fn fits(&self, bytes: usize) -> Result<(), NoRoom> {
        let have = self.capacity();
        if bytes > have {
            return Err(NoRoom { need: bytes, have });
        }
        Ok(())
    }

    /// Its room, if a T of @bytes fits: its bytes, from the T's start.
    ///
    /// # Safety
    /// What's in them is a T only once the caller has written one.
    unsafe fn room_bytes(&mut self, bytes: usize) -> Result<&mut [u8], NoRoom> {
        self.fits(bytes)?;
        Ok(unsafe { core::slice::from_raw_parts_mut((&raw mut self.0).cast::<u8>(), bytes) })
    }
}

/// Its T, as long as its head says.
impl<T: ?Sized + SelfSized> Deref for DstRoom<T> {
    type Target = T;

    fn deref(&self) -> &T {
        unsafe { &*T::from_thin((&raw const self.0).cast()) }
    }
}

impl<T: ?Sized + SelfSized> DerefMut for DstRoom<T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *T::from_thin((&raw mut self.0).cast()).cast_mut() }
    }
}

/// What holds a T's room - a DstRoomIn's storage, a Box of one, a room lent -
/// and grows it, if it can: what a T that changes its size is edited through,
/// and what a T is written to.
pub trait Cursor<T: ?Sized + SelfSized + Unsized> {
    /// What its room fails to hold a T with: its storage's.
    type Err: From<NoRoom> + core::fmt::Debug;
    type Reborrow<'b>: Cursor<T, Err = Self::Err> where Self: 'b;

    /// The room it holds.
    fn room(&self) -> &DstRoom<T>;

    /// room(), to edit.
    fn room_mut(&mut self) -> &mut DstRoom<T>;

    /// Its room at least @bytes long - grown, if it grows: its error if it
    /// can't be.
    fn reserve(&mut self, bytes: usize) -> Result<(), Self::Err>;

    /// Its room grown to hold a T of @bytes, and its bytes, from the T's
    /// start: its error if it can't be.
    ///
    /// # Safety
    /// What's in them is a T only once the caller has written one.
    unsafe fn room_bytes<'a>(&'a mut self, bytes: usize) -> Result<&'a mut [u8], Self::Err>
    where
        T: 'a,
    {
        self.reserve(bytes)?;
        Ok(unsafe { self.room_mut().room_bytes(bytes) }?)
    }

    /// Its T made @bytes long - what it gains zeroes, what it gives up zeroed:
    /// its error, and the T as it was, past its room or what a T can say.
    fn resize(&mut self, bytes: usize) -> Result<(), Self::Err>
    where
        T: SetLen<Head: Plain>,
    {
        T::fits(bytes)?;
        let old = size_of_val::<T>(self.room());
        let b = unsafe { self.room_bytes(old.max(bytes)) }?;
        b[old.min(bytes)..].fill(0);
        T::set_len(cast_plain_mut(b).expect("a T's head, at its start"), bytes);
        Ok(())
    }

    /// The T it holds replaced by the one @init makes - its room made as
    /// long, what the old T held past it zeroed: its error, and the T as it
    /// was, if it can't be.
    fn set(&mut self, init: impl DstInit<T>) -> Result<(), Self::Err> {
        let old = size_of_val::<T>(self.room());
        write(self, init, old)
    }

    /// Its T's List @list, at its first entry - @list the T's last part, run
    /// to its end: to find an entry in, and edit it there.
    fn entries<E, End, M, L>(&mut self, list: L, m: M) -> EntryCursor<'_, Self, T, E, End, M, L>
    where
        E: ?Sized,
        L: Fn(&mut T) -> &mut List<E, Validated, End>,
    {
        let t: &mut T = self.room_mut();
        let t_len = size_of_val(t);
        let t_end = (&raw const *t).cast::<u8>().wrapping_add(t_len);
        let l = list(t);
        assert!(core::ptr::eq(l.as_bytes().as_ptr_range().end, t_end), "an entry cursor in a List not at its T's end");
        let start = t_len - l.as_bytes().len();
        EntryCursor { c: self, list, m, start, at: 0, _t: PhantomData }
    }

    /// The same T, in the same room, lent.
    fn reborrow(&mut self) -> Self::Reborrow<'_>;
}

/// The T @init makes, written over @c's room - what @old bytes of it held
/// past the T zeroed: its error, and the room as it was, if it can't hold it.
fn write<T, C>(c: &mut C, init: impl DstInit<T>, old: usize) -> Result<(), C::Err>
where
    T: ?Sized + SelfSized + Unsized,
    C: ?Sized + Cursor<T>,
{
    let size = init.size()?;
    let b = unsafe { c.room_bytes(old.max(size)) }?;
    b[size..].fill(0);
    unsafe { init.init(T::from_raw_mut(b.as_mut_ptr(), size)) };
    Ok(())
}

/// A cursor's T's List, at one of its entries or its end - found by walking
/// it, and its room lent, so what it's at is an entry: LinkedList's
/// CursorMut. Its edits are the T's, the T's length following.
pub struct EntryCursor<'c, C: ?Sized, T: ?Sized, E: ?Sized, End, M, L> {
    c:     &'c mut C,
    list:  L,
    m:     M,
    /// The List's offset in the T, and the cursor's in the List: bytes.
    start: usize,
    at:    usize,
    _t:    PhantomData<fn(&mut T) -> (&mut E, End)>,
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
    /// Moved on to the first entry from where it is that @f says, by its
    /// offset in the List and itself: false, and at the List's end, if none.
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

    /// Where it's at, in bytes from the List's start.
    pub fn offset(&self) -> usize {
        self.at
    }

    /// The bytes the @n entries from where it's at take, and the List's bytes
    /// after them. Panics if there aren't @n.
    fn span(&mut self, n: usize) -> (usize, usize) {
        let at = self.at;
        let mut w = (self.list)(self.c.room_mut()).iter_by_from(&self.m, at);
        let old = (0..n).map(|_| w.next().map_or_else(|| panic!("{n} entries from byte {at}, past its List's end"), size_of_val))
            .sum();
        (old, w.bytes_left())
    }

    /// The @old bytes where it's at, @tail after them, made @new, written by
    /// @f - those after moved, what the T gives up zeroed, its length set: its
    /// error, and the T as it was, if it can't be that long.
    fn rewrite(&mut self, (old, tail): (usize, usize), new: usize, f: impl FnOnce(&M, &mut [u8])) -> Result<(), C::Err> {
        let at = self.start + self.at;
        let (t_old, t_new) = (at + old + tail, T::fits(at + new + tail)?);
        let b = unsafe { self.c.room_bytes(t_new.max(t_old)) }?;
        b.copy_within(at + old..t_old, at + new);
        b[t_new..].fill(0);
        f(&self.m, &mut b[at..at + new]);
        T::set_len(cast_plain_mut(b).expect("a T's head, at its start"), t_new);
        Ok(())
    }

    /// The @n entries from where it's at replaced by the one @init makes -
    /// Vec::splice()'s, of one entry: it's then at it. Panics if there aren't
    /// @n.
    pub fn splice(&mut self, n: usize, init: impl DstInit<E>) -> Result<(), C::Err> {
        let (span, need) = (self.span(n), init.size()?);
        self.rewrite(span, need, |m, b| {
            unsafe { init.init(E::from_raw_mut(b.as_mut_ptr(), need)) };
            m.assert_len(b);
        })
    }

    /// The entry @init makes put in where it's at - Vec::insert()'s: it's
    /// then at the new one, the one that was there after it.
    pub fn insert(&mut self, init: impl DstInit<E>) -> Result<(), C::Err> {
        self.splice(0, init)
    }

    /// The entry it's at taken out: it's then at the one after. Panics at the
    /// List's end.
    pub fn remove_current(&mut self) {
        let span = self.span(1);
        self.rewrite(span, 0, |_, _| {}).expect("a T shrunk, in its room");
    }

    /// The entry it's at made @bytes long - cut, or grown, its new bytes
    /// zeroes - its own count following. Panics at the List's end.
    pub fn resize_current(&mut self, bytes: usize) -> Result<(), C::Err>
    where
        E: SetLen<Head: Plain>,
    {
        let span @ (old, _) = self.span(1);
        E::fits(bytes)?;
        self.rewrite(span, bytes, |m, b| {
            b[old.min(bytes)..].fill(0);
            E::set_len(cast_plain_mut(b).expect("an entry's head, at its start"), bytes);
            m.assert_len(b);
        })
    }
}

impl<T: ?Sized + SelfSized + Unsized, B: Storage> Cursor<T> for DstRoomIn<T, B> {
    type Err = NoRoom;
    type Reborrow<'b> = &'b mut Self where Self: 'b;

    fn room(&self) -> &DstRoom<T> {
        DstRoomIn::room(self)
    }

    fn room_mut(&mut self) -> &mut DstRoom<T> {
        DstRoomIn::room_mut(self)
    }

    fn reserve(&mut self, bytes: usize) -> Result<(), NoRoom> {
        let have = size_of_val(Storage::grow(&mut self.buf, bytes.div_ceil(size_of::<B::Elem>())));
        if bytes > have {
            return Err(NoRoom { need: bytes, have });
        }
        Ok(())
    }

    fn reborrow(&mut self) -> &mut Self {
        self
    }
}

/// A room as itself: what won't fit is NoRoom.
impl<T: ?Sized + SelfSized + Unsized> Cursor<T> for DstRoom<T> {
    type Err = NoRoom;
    type Reborrow<'b> = &'b mut DstRoom<T> where Self: 'b;

    fn room(&self) -> &DstRoom<T> {
        self
    }

    fn room_mut(&mut self) -> &mut DstRoom<T> {
        self
    }

    fn reserve(&mut self, bytes: usize) -> Result<(), NoRoom> {
        self.fits(bytes)
    }

    fn reborrow(&mut self) -> &mut DstRoom<T> {
        self
    }
}

/// A cursor, lent: its T in its room - growing, if it grows. Its reborrow is
/// the cursor's, not one more reference deep.
impl<T: ?Sized + SelfSized + Unsized, C: ?Sized + Cursor<T>> Cursor<T> for &mut C {
    type Err = C::Err;
    type Reborrow<'b> = C::Reborrow<'b> where Self: 'b;

    fn room(&self) -> &DstRoom<T> {
        (**self).room()
    }

    fn room_mut(&mut self) -> &mut DstRoom<T> {
        (**self).room_mut()
    }

    fn reserve(&mut self, bytes: usize) -> Result<(), C::Err> {
        (**self).reserve(bytes)
    }

    fn reborrow(&mut self) -> C::Reborrow<'_> {
        (**self).reborrow()
    }
}

impl<T: ?Sized, E: Unit, const N: usize> Clone for DstRoomIn<T, [E; N]> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized, E: Unit, const N: usize> Copy for DstRoomIn<T, [E; N]> {}

// #[repr(transparent)] over B: zeroed, it's zeroed storage, which holds a T
// if zeroes are one
unsafe impl<T: ?Sized + Zeroable, B: Zeroable> Zeroable for DstRoomIn<T, B> {}

// #[repr(transparent)] over B: None is its None
unsafe impl<T: ?Sized, B: ZeroableOption> ZeroableOption for DstRoomIn<T, B> {}

/// Any storage as a room holding what it holds: a T any bytes are -
/// Unvalidated. A Validated T's room is made holding one: init_storage(),
/// T's empty value; new_with(), the one a constructor makes; validate().
impl<T: ?Sized + Plain, B: Storage> DstRoomIn<T, B> {
    /// @buf as a room, holding what it holds.
    pub fn from_storage(buf: B) -> Self {
        DstRoomIn { _t: PhantomData, buf }
    }

    /// What it's stored in, to edit: as any bytes are a T.
    pub fn storage_mut(&mut self) -> &mut B {
        &mut self.buf
    }
}

impl<T: ?Sized, B: Storage> DstRoomIn<T, B> {
    /// from_storage(), of a T that not any bytes are.
    ///
    /// # Safety
    /// @buf holds a T, in T's state.
    pub unsafe fn from_storage_unchecked(buf: B) -> Self {
        DstRoomIn { _t: PhantomData, buf }
    }
}

impl<T: ?Sized + InState, B: Storage> DstRoomIn<T, B> {
    /// The same room, its T Validated: @validate is given its storage, and
    /// returns the Validated T it made of its front - or an error.
    pub fn validate<E>(mut self, validate: impl FnOnce(&mut [B::Elem]) -> Result<&mut T::In<Validated>, E>)
        -> Result<DstRoomIn<T::In<Validated>, B>, E>
    {
        let elems = self.buf.elems_mut();
        let front = elems.as_ptr();
        let v = validate(elems)?;
        assert!(core::ptr::addr_eq(v, front), "a room validated as a value that isn't at its front");
        Ok(DstRoomIn { _t: PhantomData, buf: self.buf })
    }
}
