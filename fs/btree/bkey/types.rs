// SPDX-License-Identifier: GPL-2.0

//! Keys' types and traits - mod.rs has how they fit together; this is what
//! each is.
//!
//! The forms, each sum_refinements' Form of AnyVal, holding V: reference
//! types, by key_form! - BkeySC/BkeyS, a header pointer and a thin value
//! pointer, V phantom, v() making the reference, and TransBkey - and BkeyI,
//! header and value inline, the key itself: a value form, a DST, a reference
//! to it a form too.
//!
//! Over the forms:
//!  - BkeyV: a key in any form, TransBkey too - for code generic over how a
//!    key is held: its header, as_sc(), arm();
//!  - BkeyVMut: one that can be edited - as_s(), v_mut().
//!
//! Over value types, V:
//!  - BkeyVal: what V can be - a key type's value, or a family's;
//!  - KeyState: the state a key is in, its value's (BkeyVal::State) - which
//!    narrowing keeps: In<K, S> is K's value in a key in S;
//!  - Weaker: the states' order, as AnyVal's instances - what a conversion
//!    may make a key, never stronger; WeakerMut, what one through a form that
//!    edits may. Implies is Weaker, as a bound on a state;
//!  - BkeyTag: a key type's tag and minimum value size - the row's data, all
//!    key_types! writes for every type;
//!  - BkeyWhole: a key type whose value can be had by value - BkeyI::blank(),
//!    from_key();
//!  - MutBkey: what a mutable copy of a key read as V is - bkey_make_mut();
//!  - SizedVal: a sized key type's value, itself in place - what the generic
//!    impls of the sized types' traits go by. #[sized_val] makes the struct
//!    X<S>, InState.
//!
//! The key types are a sum, AnyVal: sum_refinements' shared-header sum over
//! BkeyType_arms!' rows, each type's value a #[summand]. A key family is a
//! refinement of it, by the trait its types' #[summand]s list - Ptrs by
//! HasPtrs, Inodes by InodeVal - its value FamilyVal<F, S>, which
//! key_family!, AnyVal's hook, declares. sum_refinements makes the rest:
//! arm()'s narrowing, typed()'s views, each form's From conversions up the
//! refinements and down the states, by the sum's #[order] - and a family
//! trait's impl for every form of a key armed to it, and AnyVal_match!, one
//! body run on the view as each variant's type - how BkeyOps dispatch.
//!
//! What's known of a key type as data is BkeyType's: its value's StructInfo,
//! its shortest value. A family's field - an indirect extent's
//! refcount - is each of its types' field, by the family's trait. What's per
//! kind is at a value's definition: #[whole(bkey)], #[grown(.., bkey)],
//! #[sized_val].
//!
//! A key is made by its constructor (dst_room.rs): BkeyI::new(p, v), a
//! KeyInit - its header, then its value made by v's constructor, then zeroes
//! to the u64. It's a key of v's type, ValTag saying which; and as a key of
//! a type, Validated, is any key in a state Validated implies, it constructs
//! one of those too - what any key's room, or a List of them, is made
//! holding. A key already made is its own copy's constructor, in any state
//! its own implies. A key's length is its header's u64s, set through SetLen;
//! AnyKey's default is a deleted key, of any type and of none. A KeyCursor
//! holds a key in place - a room of its own, or a List's entry - and is what
//! a key is written to.

use core::marker::PhantomData;
use core::ptr::NonNull;
use crate::btree::{bkey::BkeySCToText, iter::{BtreeIter, NoRoom, TransBkey}};
use crate::data_structures::dst_room::{collect, Collect, Cursor, DstInit, Room, Slot};
use crate::format::{Bkey, BkeyType, BkeyType_arms, Bpos, Val, BKEY_U64s_MAX};
use crate::fs::Fs;
use crate::btree::bkey::pack::bkey_words;
use crate::os::kernel::copy_u64s_small;
use crate::typeinfo::{StructInfo, TypeInfo};
use crate::util::thin::ThinMut;
use crate::util::vstructs::{cast_plain_slice, checked, ArmRef,
    DstDefault, DstHead, InState, Plain, SelfSized, SetLen, State, Unsized, Unvalidated, Validated, Whole};
use sum_refinements::{Form, Payload, Retype, SumRefinement};

/// V, what it holds, is unbounded here: a form holds any value type, as
/// sum_refinements' Form::As has it - what V needs is each impl's.
#[repr(C)]
pub struct BkeySC<'a, V: ?Sized = AnyVal> {
    pub k: &'a Bkey,
    v:     NonNull<Val>,
    iter:  PhantomData<&'a mut BtreeIter<'a>>,
    val:   PhantomData<*const V>,
}

// Copy whatever V is: a derive would require V: Copy.
impl<V: ?Sized> Clone for BkeySC<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<V: ?Sized> Copy for BkeySC<'_, V> {}

/// Not Copy: editing borrows it, so one can be walked twice - a read, then a
/// rewrite - without aliasing.
#[repr(C)]
pub struct BkeyS<'a, V: ?Sized = AnyVal> {
    pub k: &'a mut Bkey,
    v:     NonNull<Val>,
    val:   PhantomData<*mut V>,
}

/// Not Clone or Copy: the value can run past V - copying a key is bkey_copy().
///
/// XXX: the header is writable under a key - BkeyI's and BkeyS's pub k,
/// TransBkey::k_mut(), and BkeySC's k is replaceable - so safe code can set
/// k.u64s past the value's bytes, which every form reads its length from, or
/// retag a typed key. u64s and type_ should change only through what knows
/// the room and the type.
#[derive(Default)]
#[repr(C)]
pub struct BkeyI<V: ?Sized = AnyVal> {
    pub k: Bkey,
    pub v: V,
}

/// Any key, in state S: a keys container's entry, in the container's.
pub type AnyKey<S> = BkeyI<AnyVal<S>>;

/// AnyKey, as a header and a value pointer.
pub type AnyKeySC<'a, S> = BkeySC<'a, AnyVal<S>>;

pub type AnyKeyS<'a, S> = BkeyS<'a, AnyVal<S>>;

impl<V: ?Sized> DstHead for BkeyI<V> {
    type Head = Bkey;
}

impl<S: State> DstDefault for AnyKey<S> {}

impl<V: ?Sized> SetLen for BkeyI<V>
where
    BkeyI<V>: SelfSized,
{
    const MAX_BYTES: usize = BKEY_U64s_MAX as usize * size_of::<u64>();

    fn set_len(h: &mut Bkey, bytes: usize) {
        h.u64s = (bytes / size_of::<u64>()) as u8;
    }
}

/* u64s 0 is no key - a room starts as bkey_init()'s, and len_in() refuses one -
 * but from_raw() of it is total: the header, no value */
unsafe impl<V: Unsized + ?Sized> Unsized for BkeyI<V> {
    type Elem = V::Elem;
    const TAIL: usize = size_of::<Bkey>() + V::TAIL;
    const MIN_BYTES: usize = (size_of::<Bkey>() + V::MIN_BYTES).next_multiple_of(align_of::<Bkey>());
    const ALIGN: usize = align_of::<Bkey>();

    fn from_raw(p: *const u8, bytes: usize) -> *const Self {
        let v = V::from_raw(p.wrapping_add(size_of::<Bkey>()), bytes.saturating_sub(size_of::<Bkey>()));
        v.wrapping_byte_sub(size_of::<Bkey>()) as *const Self
    }

    fn from_raw_mut(p: *mut u8, bytes: usize) -> *mut Self {
        let v = V::from_raw_mut(p.wrapping_add(size_of::<Bkey>()), bytes.saturating_sub(size_of::<Bkey>()));
        v.wrapping_byte_sub(size_of::<Bkey>()) as *mut Self
    }
}

// SAFETY: a bkey, Plain, and a V
unsafe impl<V: Plain + ?Sized> Plain for BkeyI<V> {}

/// `key_self_sized!([generics] V)`: a key holding V, a value in place, is as
/// long as its header says - a family's value, or a type's with a tail.
macro_rules! key_self_sized {
    ([$($g:tt)*] $v:ty) => {
        // XXX: what it reads its length from, k.u64s, can change through a
        // &mut Self - the XXX on BkeyI
        unsafe impl<$($g)*> $crate::util::vstructs::SelfSized for $crate::btree::bkey::BkeyI<$v> {
            const ALIGN: usize = ::core::mem::align_of::<$crate::format::Bkey>();
            const MIN_BYTES: usize = <Self as $crate::util::vstructs::Unsized>::MIN_BYTES;

            unsafe fn from_thin(p: *const ()) -> *const Self {
                <Self as $crate::util::vstructs::Unsized>::from_raw(p.cast(),
                    unsafe { (*p.cast::<$crate::format::Bkey>()).bytes() })
            }

            fn len_in(b: &[u8]) -> Result<usize, $crate::util::vstructs::VStructError> {
                $crate::util::vstructs::len_at::<Self>(b, $crate::format::Bkey::bytes)
            }
        }
    };
}
pub(crate) use key_self_sized;

key_self_sized!([F: 'static, S: State] FamilyVal<F, S>);

// A whole key's value is as long as its type: so is the key, whatever its
// u64s - an older version's, shorter, is zero padded
crate::vstruct_family!(@sized_self_sized [V: SelfSized] BkeyI<V>);

impl<'a, V: ?Sized + BkeyVal> BkeySC<'a, V> {
    /// The same key, header and value: bkey_and_val_eq().
    pub fn and_val_eq<W: ?Sized + BkeyVal>(&self, r: BkeySC<'_, W>) -> bool {
        self.k.fields_eq(r.k) && self.val_bytes() == r.val_bytes()
    }

    pub fn val_bytes(&self) -> &'a [u8] {
        // SAFETY: its value follows its header, as long as u64s says, for 'a
        unsafe { core::slice::from_raw_parts(self.v.cast::<u8>().as_ptr(), self.k.val_bytes()) }
    }

    pub fn val_u64s(&self) -> &'a [u64] {
        unsafe { core::slice::from_raw_parts(self.v.cast::<u64>().as_ptr(), self.k.val_u64s()) }
    }

    pub(crate) fn val_ptr(&self) -> NonNull<Val> {
        self.v
    }

    /// Whether its value is as long as its type's shortest, which a key
    /// armed to its type is: a check validate makes, so for an Unvalidated
    /// key, made here - a form's Retype::holds().
    ///
    /// @tags are the types it's being retyped to, its own among them. When
    /// that's one type, checking it by the constant folds val_fits() to that
    /// type's check.
    #[inline]
    pub(crate) fn fits(&self, tags: u64) -> bool {
        let ty = if tags.is_power_of_two() {
            BkeyType(tags.trailing_zeros())
        } else {
            self.k.key_type()
        };
        <V::State as State>::check_with(|| ty.val_fits(self.val_bytes()), || ()).is_ok()
    }
}

impl<'a, V: ?Sized + BkeyVal + ArmRef> BkeySC<'a, V> {
    /// Its value: whole for its type, as arm() checked.
    pub fn v(&self) -> &'a V {
        let b = self.val_bytes();
        unsafe { &*V::from_raw(b.as_ptr(), checked(V::arm_len(b))) }
    }
}

impl<'a, V: ?Sized + BkeyVal<State = Unvalidated>> BkeyS<'a, V> {
    /// Its value's bytes, to edit: any are an Unvalidated value's.
    pub fn into_val_bytes_mut(self) -> &'a mut [u8] {
        // SAFETY: as val_bytes()'s, for 'a, whose borrow this consumes
        unsafe { core::slice::from_raw_parts_mut(self.v.cast::<u8>().as_ptr(), self.k.val_bytes()) }
    }
}

impl<'a, V: ?Sized + BkeyVal + ArmRef> BkeyS<'a, V> {
    pub fn into_v_mut(self) -> &'a mut V {
        const { assert!(V::WRITABLE, "a value with padding, not edited in place") };
        let len = checked(V::arm_len(self.as_sc().val_bytes()));
        unsafe { &mut *V::from_raw_mut(self.v.cast::<u8>().as_ptr(), len) }
    }
}

impl<'a, S: KeyState> BkeySC<'a, AnyVal<S>> {
    /// # Safety
    /// @v is @k's value, as long as k.u64s says, unwritten for 'a, and what S
    /// says of it is true. A hole's is KeyVal::HOLE.
    pub unsafe fn from_parts(k: &'a Bkey, v: NonNull<Val>) -> Self {
        BkeySC { k, v, iter: PhantomData, val: PhantomData }
    }
}

impl<'a, S: KeyState> BkeyS<'a, AnyVal<S>> {
    /// # Safety
    /// @v is @k's value, as long as k.u64s says, nothing else touching it for
    /// 'a, and what S says of it is true.
    pub unsafe fn from_parts(k: &'a mut Bkey, v: NonNull<Val>) -> Self {
        BkeyS { k, v, val: PhantomData }
    }
}

impl BkeyI {
    /// # Safety
    /// @p is a key, its u64s right and all of them there, and it may reach
    /// them - not a pointer widened from a reference to the header.
    pub unsafe fn from_raw(p: *const BkeyI<Val>) -> *const Self {
        unsafe { cast_unsized(p) }
    }

    pub unsafe fn from_raw_mut(p: *mut BkeyI<Val>) -> *mut Self {
        unsafe { cast_unsized_mut(p) }
    }
}

impl AnyKey<Unvalidated> {
    /// # Safety
    /// What Validated says of it is true: validate passed - or, damaging a
    /// filesystem on purpose, what doesn't validate is the damage.
    pub unsafe fn assume_validated(&self) -> &AnyKey<Validated> {
        unsafe { Retype::<AnyVal>::retype(self) }
    }
}

impl<V: ?Sized> BkeyI<V> {
    /// All of it, as its u64s say: header and value.
    pub fn as_bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast::<u8>(), self.k.bytes()) }
    }

    /// The same key, its value a W.
    ///
    /// # Safety
    /// Its value is a W, as cast_unsized()'s.
    pub(crate) unsafe fn cast<W: ?Sized + Unsized>(&self) -> &BkeyI<W> {
        unsafe { &*cast_unsized(core::ptr::from_ref(self).cast()) }
    }

    /// cast(), to edit.
    ///
    /// # Safety
    /// As cast()'s.
    pub(crate) unsafe fn cast_mut<W: ?Sized + Unsized>(&mut self) -> &mut BkeyI<W> {
        unsafe { &mut *cast_unsized_mut(core::ptr::from_mut(self).cast()) }
    }

    pub fn v(&self) -> &V {
        &self.v
    }

    pub fn v_mut(&mut self) -> &mut V {
        &mut self.v
    }
}

// a bkey, valid zeroed, and a V
unsafe impl<V: ::pin_init::Zeroable> ::pin_init::Zeroable for BkeyI<V> {}

impl<V: BkeyWhole> BkeyI<V> {
    pub fn blank() -> Self {
        let mut k = Bkey::new();
        k.type_ = V::TYPE.0 as u8;
        k.set_val_bytes(size_of::<V>());
        BkeyI { k, v: V::zeroed() }
    }

    /// One where @k is: @k's header, but for its type and length - what C
    /// does to a key, changing its type in place.
    pub fn new_at(k: &Bkey) -> Self {
        let new = Self::blank();
        BkeyI { k: Bkey { u64s: new.k.u64s, type_: new.k.type_, ..*k }, ..new }
    }

    /// One at @p.
    pub fn at(p: Bpos) -> Self {
        let mut k = Self::blank();
        k.k.p = p.into();
        k
    }

    /// u64s clamped to V: a newer version's
    /// fields are dropped - this one couldn't have kept them consistent with
    /// its update. An older value's stay short, so to_text() doesn't print
    /// fields it hasn't.
    pub fn from_key<W: ?Sized + BkeyVal<State = Validated>>(k: BkeySC<'_, W>) -> Option<Self> {
        let v = V::val_copy_pad(k)?;
        let mut hdr = *k.k;
        hdr.set_val_bytes(hdr.val_bytes().min(size_of::<V>()));
        Some(BkeyI { k: hdr, v })
    }
}

impl<'a, V: ?Sized + BkeyVal> From<&'a BkeyI<V>> for BkeySC<'a, V> {
    fn from(k: &'a BkeyI<V>) -> Self {
        BkeySC { k: &k.k, v: NonNull::from(&k.v).cast(), iter: PhantomData, val: PhantomData }
    }
}

impl<'a, V: ?Sized + BkeyVal> From<&'a BkeyS<'_, V>> for BkeySC<'a, V> {
    fn from(k: &'a BkeyS<'_, V>) -> Self {
        BkeySC { k: &*k.k, v: k.v, iter: PhantomData, val: PhantomData }
    }
}

impl<'a, V: ?Sized + BkeyVal> From<&'a mut BkeyI<V>> for BkeyS<'a, V> {
    fn from(k: &'a mut BkeyI<V>) -> Self {
        BkeyS { k: &mut k.k, v: NonNull::from(&mut k.v).cast(), val: PhantomData }
    }
}

/// The bkey_i it is, of any type: its upcast, in a state its own implies.
/// An unvalidated one converts by From, to one of its own.
impl<V: ?Sized + BkeyVal + 'static> AsRef<BkeyI> for BkeyI<V>
    where for<'a> &'a BkeyI<V>: Into<&'a BkeyI>
{
    fn as_ref(&self) -> &BkeyI {
        self.into()
    }
}

impl<V: ?Sized + BkeyVal + 'static> AsMut<BkeyI> for BkeyI<V>
    where for<'a> &'a mut BkeyI<V>: Into<&'a mut BkeyI>
{
    fn as_mut(&mut self) -> &mut BkeyI {
        self.into()
    }
}

/// The state a key whose value is a @V is in: what AnyVal's instance its
/// forms' Form::Sum is.
pub type StateOf<V> = <V as BkeyVal>::State;

pub trait BkeyV: Sized + Form<Holds: BkeyVal, Sum = AnyVal<StateOf<<Self as Form>::Holds>>> {
    fn as_sc(&self) -> BkeySC<'_, Self::Holds>;

    fn k(&self) -> &Bkey {
        self.as_sc().k
    }

    fn v(&self) -> &Self::Holds
        where Self::Holds: ArmRef
    {
        self.as_sc().v()
    }

    fn to_text<'f>(&self, fs: &'f Fs) -> BkeySCToText<'_, 'f>
        where for<'b> AnyKeySC<'b, StateOf<Self::Holds>>: Into<AnyKeySC<'b, Unvalidated>>
    {
        BkeySCToText { k: self.as_sc().untyped().into(), fs }
    }

    /// As a @K, if it is one, its value whole for its type: Form::narrow().
    #[allow(clippy::type_complexity)]
    fn arm<K>(self) -> Option<Self::As<In<K, StateOf<Self::Holds>>>>
        where K: ?Sized + SumRefinement<AnyVal<StateOf<<Self as Form>::Holds>>>,
              Self: Retype<In<K, StateOf<<Self as Form>::Holds>>>,
              <Self as Form>::As<In<K, StateOf<<Self as Form>::Holds>>>: Sized
    {
        self.narrow::<K>().ok()
    }
}

pub trait BkeyVMut: BkeyV {
    fn as_s(&mut self) -> BkeyS<'_, Self::Holds>;

    /// As v(). A field a grown type's older value lacks is a set() error.
    fn v_mut(&mut self) -> &mut Self::Holds
        where Self::Holds: ArmRef
    {
        self.as_s().into_v_mut()
    }
}

pub trait KeyCursor<S: KeyState = Validated>: Cursor<AnyKey<S>> {}

impl<'a, V: ?Sized + BkeyVal> ThinMut<'a, BkeyI<V>>
where
    BkeyI<V>: SelfSized,
{
    pub fn into_any(self) -> ThinMut<'a, BkeyI>
    where
        &'a mut BkeyI: From<&'a mut BkeyI<V>>,
    {
        ThinMut::from(<&mut BkeyI>::from(self.into_mut()))
    }
}

pub type KeyInit<V, I> = Collect<AnyKey<Validated>, V, I>;

impl BkeyI {
    pub fn new<V: ?Sized + ValTag + Unsized, I: DstInit<V>>(p: Bpos, v: I) -> KeyInit<V, I> {
        Self::with_header(Bkey { p: p.into(), ..Bkey::new() }, v)
    }

    pub fn with_header<V: ?Sized + ValTag + Unsized, I: DstInit<V>>(k: Bkey, v: I) -> KeyInit<V, I> {
        collect(Bkey { type_: V::Tag::TYPE.0 as u8, ..k }, v)
    }
}

unsafe impl<V, I> DstInit<BkeyI<V>> for KeyInit<V, I>
where
    V: ?Sized + ValTag + Unsized,
    I: DstInit<V>,
    BkeyI<V>: SelfSized,
{
    fn size_at(&self, at: usize) -> Result<usize, NoRoom> {
        DstInit::<AnyKey<Validated>>::size_at(self, at)
    }

    #[inline]
    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        // a key of V's type, its type_ V's tag
        DstInit::<AnyKey<Validated>>::init(self, room, at)
    }
}

unsafe impl<V, I> DstInit<AnyKey<Unvalidated>> for KeyInit<V, I>
where
    V: ?Sized + ValTag + Unsized,
    I: DstInit<V>,
{
    fn size_at(&self, at: usize) -> Result<usize, NoRoom> {
        DstInit::<AnyKey<Validated>>::size_at(self, at)
    }

    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        DstInit::<AnyKey<Validated>>::init(self, room, at)
    }
}

impl<S: KeyState, C: Cursor<AnyKey<S>>> KeyCursor<S> for C {}

unsafe impl<V, S> DstInit<AnyKey<S>> for BkeySC<'_, V>
where
    V: ?Sized + BkeyVal<State: Implies<S>>,
    S: KeyState,
{
    fn size_at(&self, at: usize) -> Result<usize, NoRoom> {
        Ok(at + self.k.bytes())
    }

    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        let n = self.k.bytes();
        unsafe { copy_key_u64s(room.slot::<AnyKey<S>>(at, n)?, &bkey_words(self.k), BkeySC::from(self).val_u64s()) };
        Ok(n)
    }
}

/// A key's u64s, @words, copied into @slot a u64 at a time, inline:
/// memcpy_u64s_small().
///
/// # Safety
/// They're a T, as long as its header says - or, for one any bytes are,
/// will say once the caller sets it.
#[inline(always)]
pub(crate) unsafe fn copy_key_words<'a, T: ?Sized + Unsized>(mut slot: Slot<'a, T>, words: &[u64]) -> &'a mut T {
    let dst = unsafe { core::slice::from_raw_parts_mut(slot.base().cast::<u64>(), words.len()) };
    copy_u64s_small(dst, words);
    unsafe { slot.assume_made(size_of_val(words)) }
}

/// copy_key_words() of a key in two parts, @head then @tail: a header apart
/// from its value.
///
/// # Safety
/// As copy_key_words()'s, of both.
#[inline(always)]
pub(crate) unsafe fn copy_key_u64s<'a, T: ?Sized + Unsized>(mut slot: Slot<'a, T>, head: &[u64], tail: &[u64])
    -> &'a mut T
{
    let n = head.len() + tail.len();
    let dst = unsafe { core::slice::from_raw_parts_mut(slot.base().cast::<u64>(), n) };
    let (h, t) = dst.split_at_mut(head.len());
    copy_u64s_small(h, head);
    copy_u64s_small(t, tail);
    unsafe { slot.assume_made(n * size_of::<u64>()) }
}

unsafe impl<V, S> DstInit<AnyKey<S>> for &BkeyI<V>
where
    V: ?Sized + BkeyVal<State: Implies<S>>,
    S: KeyState,
    BkeyI<V>: SelfSized,
{
    fn size_at(&self, at: usize) -> Result<usize, NoRoom> {
        Ok(at + self.k.bytes())
    }

    fn init<R: Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
        let n = self.k.bytes();
        let words = cast_plain_slice::<u64>(self.as_bytes()).expect("a key is whole u64s");
        unsafe { copy_key_words(room.slot::<AnyKey<S>>(at, n)?, words) };
        Ok(n)
    }
}

pub mod prelude {
    pub use super::{BkeyV, BkeyVMut, KeyCursor};
    pub use crate::btree::bkey::BposFields;
    pub use sum_refinements::Form;
    pub use crate::data::durability::BkeyVDurability;
    pub use crate::data::extents::BkeyVExtents;
    pub use crate::data::ptrs::{BkeyVPtrs, BkeyVPtrsEdit};
    pub use crate::posix::inode::{InodeVal, InodeValMut};
}

/// `key_form!([generics] Form<V> => Form<W>, |k| retype, read<'a>)`: a form
/// of key is sum_refinements' Form - its key's tag, and the same form holding
/// another value type - and per value type W, what holding it needs of W:
/// Retype, its value checked as arm() checks it, by @retype; and, read or
/// edit, Payload - a reference to W's value in place, &'a W or &'a mut W.
macro_rules! key_form {
    ($g:tt $form:ty => $as:ty, |$k:ident| $retype:expr $(, $access:ident<$l:lifetime>)?) => {
        key_form!(@form $g $form => $as, |$k| $retype);
        $(key_form!(@$access<$l> $g $form);)?
    };
    (@form [$($g:tt)*] $form:ty => $as:ty, |$k:ident| $retype:expr) => {
        impl<$($g)* V: ?Sized + BkeyVal + 'static> Form for $form {
            type Sum = AnyVal<StateOf<V>>;
            type Holds = V;
            type As<W: ?Sized + 'static> = $as;

            fn tag(&self) -> u32 {
                self.as_sc().k.type_.into()
            }
        }

        impl<$($g)* V: ?Sized + BkeyVal + 'static, W: ?Sized + 'static> Retype<W> for $form {
            #[inline]
            fn holds(&self, tags: u64) -> bool {
                self.as_sc().fits(tags)
            }

            unsafe fn retype(self) -> $as {
                let $k = self;
                $retype
            }
        }
    };
    (@read<$l:lifetime> [$($g:tt)*] $form:ty) => {
        impl<$($g)* V: ?Sized + BkeyVal + 'static, W: ?Sized + BkeyVal + ArmRef> Payload<$l, W> for $form {
            type Ref = &$l W;

            unsafe fn into_payload(self) -> &$l W {
                unsafe { Retype::<W>::retype(BkeySC::from(self)) }.v()
            }
        }
    };
    (@edit<$l:lifetime> [$($g:tt)*] $form:ty) => {
        impl<$($g)* V: ?Sized + BkeyVal + 'static, W: ?Sized + BkeyVal + ArmRef> Payload<$l, W> for $form {
            type Ref = &$l mut W;

            unsafe fn into_payload(self) -> &$l mut W {
                unsafe { Retype::<W>::retype(BkeyS::from(self)) }.into_v_mut()
            }
        }
    };
}

key_form!(['a,] BkeySC<'a, V> => BkeySC<'a, W>, |k| BkeySC { k: k.k, v: k.v, iter: PhantomData, val: PhantomData },
          read<'a>);
key_form!(['a,] BkeyS<'a, V> => BkeyS<'a, W>, |k| BkeyS { k: k.k, v: k.v, val: PhantomData }, edit<'a>);
// its Payload is TransBkey's, which can see where it's held
key_form!(['a, 't, C: KeyCursor,] TransBkey<'a, 't, V, C> => TransBkey<'a, 't, W, C>, |k| unsafe { k.cast() });

// A BkeyI is the key itself, not a reference: a value form, unsized, retyped
// and its payload reached through &BkeyI and &mut BkeyI.

impl<V: ?Sized + BkeyVal + 'static> Form for BkeyI<V> {
    type Sum = AnyVal<StateOf<V>>;
    type Holds = V;
    type As<W: ?Sized + 'static> = BkeyI<W>;

    fn tag(&self) -> u32 {
        self.k.type_.into()
    }
}

impl<'a, V: ?Sized + BkeyVal + 'static, W: ?Sized + Unsized + 'static> Retype<W> for &'a BkeyI<V> {
    #[inline]
    fn holds(&self, tags: u64) -> bool {
        BkeySC::from(*self).fits(tags)
    }

    unsafe fn retype(self) -> &'a BkeyI<W> {
        unsafe { self.cast() }
    }
}

impl<'a, V: ?Sized + BkeyVal + 'static, W: ?Sized + Unsized + 'static> Retype<W> for &'a mut BkeyI<V> {
    #[inline]
    fn holds(&self, tags: u64) -> bool {
        BkeySC::from(&**self).fits(tags)
    }

    unsafe fn retype(self) -> &'a mut BkeyI<W> {
        unsafe { self.cast_mut() }
    }
}

key_form!(@read<'a> ['a,] &'a BkeyI<V>);
key_form!(@edit<'a> ['a,] &'a mut BkeyI<V>);

impl<V: ?Sized + BkeyVal + 'static> BkeyV for BkeySC<'_, V> {
    fn as_sc(&self) -> BkeySC<'_, V> {
        // anew: a BkeySC is invariant in its lifetime
        BkeySC { k: self.k, v: self.v, iter: PhantomData, val: PhantomData }
    }
}

impl<V: ?Sized + BkeyVal + 'static> BkeyV for BkeyS<'_, V> {
    fn as_sc(&self) -> BkeySC<'_, V> {
        BkeySC::from(self)
    }
}

impl<V: ?Sized + BkeyVal + 'static> BkeyVMut for BkeyS<'_, V> {
    fn as_s(&mut self) -> BkeyS<'_, V> {
        BkeyS { k: &mut *self.k, v: self.v, val: PhantomData }
    }
}

impl<V: ?Sized + BkeyVal + 'static> BkeyV for &BkeyI<V> {
    fn as_sc(&self) -> BkeySC<'_, V> {
        BkeySC::from(&**self)
    }
}

impl<V: ?Sized + BkeyVal + 'static> BkeyV for &mut BkeyI<V> {
    fn as_sc(&self) -> BkeySC<'_, V> {
        BkeySC::from(&**self)
    }
}

impl<V: ?Sized + BkeyVal + 'static> BkeyVMut for &mut BkeyI<V> {
    fn as_s(&mut self) -> BkeyS<'_, V> {
        BkeyS::from(&mut **self)
    }
}

/// 'static: a form's Form::Holds is, a type and not a borrow.
pub trait BkeyVal: 'static {
    type State: KeyState;
}

impl<T: InState<State: KeyState> + ?Sized + 'static> BkeyVal for T {
    type State = T::State;
}

/// The state a key is in, as its value's is: what narrowing it keeps.
pub trait KeyState: State {}

impl KeyState for Whole {}
impl KeyState for Validated {}
impl KeyState for Unvalidated {}

/// @K - a key type, a family, AnyVal - as a key in state @S has it: K's
/// value in S.
pub type In<K, S> = <K as SumRefinement<AnyVal<S>>>::Of;

/// The key states' order, the sum's #[order]: AnyVal<T>: Weaker<AnyVal<S>>
/// where a key in T is one in S - Same, or Less for a weaker S. On AnyVal,
/// not the state: where a conversion's state isn't known yet, a bare one
/// selects no impl, and AnyVal<_> its own.
pub trait Weaker<S: ?Sized> {
    type Out;
}

impl<S: KeyState> Weaker<AnyVal<S>> for AnyVal<S> { type Out = sum_refinements::Same; }
impl Weaker<AnyVal<Validated>> for AnyVal<Whole> { type Out = sum_refinements::Less; }
impl Weaker<AnyVal<Unvalidated>> for AnyVal<Whole> { type Out = sum_refinements::Less; }
impl Weaker<AnyVal<Unvalidated>> for AnyVal<Validated> { type Out = sum_refinements::Less; }

/// Weaker, through a form that edits the key: never to Unvalidated, which
/// any bytes are - what an edit wrote there, the stronger state can't hold.
#[diagnostic::on_unimplemented(message = "a key in `{Self}`, edited, isn't one in `{S}`",
                               label = "what an edit in a weaker state writes, the stronger can't hold")]
pub trait WeakerMut<S: ?Sized>: Weaker<S> {}

impl<S: KeyState> WeakerMut<AnyVal<S>> for AnyVal<S> {}
impl WeakerMut<AnyVal<Validated>> for AnyVal<Whole> {}

/// What a key in state Self is too: itself, and every weaker state.
#[diagnostic::on_unimplemented(message = "a key in state `{Self}` isn't one in `{S}`",
                               label = "validating is the only way up")]
pub trait Implies<S: KeyState>: KeyState {}

impl<T: KeyState, S: KeyState> Implies<S> for T where AnyVal<T>: Weaker<AnyVal<S>> {}

pub trait ValidatedVal: BkeyVal<State: Implies<Validated>> {}

impl<T: ?Sized + BkeyVal<State: Implies<Validated>>> ValidatedVal for T {}

pub trait BkeyTag {
    const TYPE: BkeyType;

    /// Up to its #[grown(from)] field: shorter than the struct is an older
    /// version, shorter than this damage - bkey_val_size_too_small.
    const MIN_VAL_SIZE: usize;
}

pub trait ValTag {
    type Tag: BkeyTag;
}

/// A plain type, or a grown type's struct - not a type with a tail.
///
/// # Safety
/// Zeroes are valid for its extension: a valid value of its type, shorter
/// than it - an older version's - zero padded, is a valid Self.
/// val_copy_pad() copies a Validated key's bytes over a zeroed one. Padding
/// may hold anything.
pub unsafe trait BkeyWhole: Sized + BkeyTag + SumRefinement<AnyVal, Of: BkeyVal<State = Validated>> + ValidatedVal {
    /// All zeroes.
    fn zeroed() -> Self {
        unsafe { core::mem::MaybeUninit::zeroed().assume_init() }
    }

    /// @k's value, if it's one, zero padded: it may predate fields Self has,
    /// which a reference would read past its end for.
    fn val_copy_pad<V: ?Sized + BkeyVal<State = Validated>>(k: BkeySC<'_, V>) -> Option<Self> {
        if !k.is::<Self>() {
            return None;
        }
        let mut v = core::mem::MaybeUninit::<Self>::zeroed();
        let n = k.k.val_bytes().min(size_of::<Self>());
        // SAFETY: @n of a Self's bytes, into a zeroed one: BkeyWhole's
        unsafe {
            core::ptr::copy_nonoverlapping(k.v.cast::<u8>().as_ptr(), v.as_mut_ptr().cast::<u8>(), n);
            Some(v.assume_init())
        }
    }
}

/// bkey_make_mut_noupdate() makes a TransBkey<Self::Mut>, grown to MIN_BYTES.
///
/// # Safety
/// Mut is a BkeyWhole whose key is MIN_BYTES: TransBkey<Mut>'s value is over
/// that many - or Self, MIN_BYTES 0, a value read as long as its key's u64s
/// whose every valid value is one: a whole type's, a key family's.
pub unsafe trait MutBkey: BkeyVal {
    type Mut: ?Sized + BkeyVal;
    const MIN_BYTES: usize;
}

// SAFETY: a BkeyWhole, its key whole
unsafe impl<T: BkeyWhole + BkeyVal> MutBkey for T {
    type Mut = Self;
    const MIN_BYTES: usize = size_of::<BkeyI<Self>>();
}

/// A key value that's itself in place, all of it: #[sized_val].
///
/// # Safety
/// As BkeyWhole's: a shorter valid value, zero padded, is a valid Self.
pub unsafe trait SizedVal: Sized + 'static {}

// SAFETY: SizedVal's
unsafe impl<T> BkeyWhole for T
    where T: SizedVal + BkeyTag + SumRefinement<AnyVal, Of: BkeyVal<State = Validated>> + ValidatedVal
{}

/// A value of any of family F's types, as long as the key is, in state S -
/// the state its key's value is in, which narrowing it keeps: AnyVal's, or a
/// refinement's, the type its hook, key_family!, declares.
#[repr(transparent)]
pub struct FamilyVal<F, S: State = Validated>(PhantomData<(F, S)>, [u64]);

/// Every key type, and those this code doesn't know: FamilyVal<AllTypes> is a
/// key of any type's value.
pub enum AllTypes {}

/// What's known of a key type as data, from its value type: its tag, its
/// struct, its shortest valid value, its methods. What's per kind is at its
/// value's definition - #[whole(bkey)], #[grown(.., bkey)], #[sized_val].
macro_rules! key_types {
    ($(($name:ident, $nr:literal, $ty:ty)),* $(,)?) => {
        // the shortest valid value: its value in place's head - a family's C
        // struct or a grown type's floor, a sized type all of it
        $(impl BkeyTag for $ty {
            const TYPE: BkeyType = BkeyType($nr);
            const MIN_VAL_SIZE: usize =
                <<Self as InState>::In<Validated> as Unsized>::MIN_BYTES;
        }

        impl ValTag for In<$ty, Validated> {
            type Tag = $ty;
        })*

        impl BkeyType {
            const NR_KNOWN: usize = { let mut n = 0; $(if $nr + 1 > n { n = $nr + 1; })* n };

            /// Its value's struct: None for a type this code doesn't know.
            #[inline]
            pub const fn info(self) -> Option<&'static StructInfo> {
                const T: [Option<&'static StructInfo>; BkeyType::NR_KNOWN] = {
                    let mut t = [None; BkeyType::NR_KNOWN];
                    $(t[$nr] = Some(<$ty as TypeInfo>::INFO);)*
                    t
                };
                let i = self.0 as usize;
                if i < T.len() { T[i] } else { None }
            }

            /// The shortest a valid value is, BkeyTag's - shorter than its
            /// struct is an older version: 0 for a type this code doesn't know.
            #[inline]
            pub const fn min_val_size(self) -> usize {
                const T: [usize; BkeyType::NR_KNOWN] = {
                    let mut t = [0; BkeyType::NR_KNOWN];
                    $(t[$nr] = <$ty as BkeyTag>::MIN_VAL_SIZE;)*
                    t
                };
                let i = self.0 as usize;
                if i < T.len() { T[i] } else { 0 }
            }

            /// Any bytes are, for a type this code doesn't know.
            #[inline(always)]
            pub fn val_fits(self, val: &[u8]) -> bool {
                match self {
                    $(Self::$name => <<$ty as InState>::In<Unvalidated> as ArmRef>::arm_len(val).is_some(),)*
                    _ => true,
                }
            }
        }
    };
}
BkeyType_arms!(key_types);

// SAFETY: the value's u64s, all of them
unsafe impl<F: 'static, S: State> Unsized for FamilyVal<F, S> {
    type Elem = u64;
    const TAIL: usize = 0;
    const MIN_BYTES: usize = 0;
    const ALIGN: usize = 1;

    fn from_raw(p: *const u8, bytes: usize) -> *const Self {
        core::ptr::slice_from_raw_parts(p.cast::<u64>(), bytes / size_of::<u64>()) as *const Self
    }

    fn from_raw_mut(p: *mut u8, bytes: usize) -> *mut Self {
        core::ptr::slice_from_raw_parts_mut(p.cast::<u64>(), bytes / size_of::<u64>()) as *mut Self
    }
}

// SAFETY: u64s, any of which are one - from outside, Unvalidated: a
// Validated value is what validating makes it
unsafe impl<F: 'static> Plain for FamilyVal<F, Unvalidated> {}

impl<F: 'static, S: KeyState> BkeyVal for FamilyVal<F, S> {
    type State = S;
}

// SAFETY: any key of the family, as long as it is
unsafe impl<F: 'static, S: KeyState> MutBkey for FamilyVal<F, S> {
    type Mut = Self;
    const MIN_BYTES: usize = 0;
}

/// # Safety
/// @k is a key whose value is a @V, its length validate's.
pub(crate) unsafe fn cast_unsized<V: Unsized + ?Sized>(k: *const BkeyI<Val>) -> *const BkeyI<V> {
    <BkeyI<V> as Unsized>::from_raw(k.cast(), unsafe { (*k).k.bytes() })
}

pub(crate) unsafe fn cast_unsized_mut<V: Unsized + ?Sized>(k: *mut BkeyI<Val>) -> *mut BkeyI<V> {
    <BkeyI<V> as Unsized>::from_raw_mut(k.cast(), unsafe { (*k).k.bytes() })
}

/// `key_family!(vis Ptrs: HasPtrs)`: a key family, AnyVal's refinement by its
/// trait - `#[sum_refinement(AnyVal => Ptrs)]` on HasPtrs - the type a form
/// holds for it: its value, in state S. sum_refinements makes the rest: its
/// key types, the summands whose #[summand] lists the trait; typed()'s view,
/// PtrsTyped; the trait's impl for every form of a key armed to it.
macro_rules! key_family {
    ($vis:vis $family:ident: $tr:path) => { crate::paste! {
        $vis enum [<$family Types>] {}

        $vis type $family<S = crate::util::vstructs::Validated> =
            crate::btree::bkey::FamilyVal<[<$family Types>], S>;
    } };
}
pub(crate) use key_family;

/// Any key's value, in place, in state S: a key of any type's - the sum the
/// key families refine (sum_refinements), a variant per key type, its tag
/// the header's.
///
/// Its states are every KeyState, Whole too: a whole key's, upcast from a
/// key type's X<Whole>, is a Validated one by From. A grown or whole type
/// named without its state - Subvolume, as arm::<K>() names it - is
/// X<Whole>, which is a refinement of the sum in every state only as a type
/// of it.
pub type AnyVal<S = Validated> = FamilyVal<AllTypes, S>;

BkeyType_arms!(sum_refinements::shared_header_sum [
    in crate::btree::bkey;
    #[hook(crate::btree::bkey::key_family)] #[payload(T<S>)] #[open(unknown)]
    #[order(crate::btree::bkey::Weaker, mut crate::btree::bkey::WeakerMut)]
    #[forms(for<'a> crate::btree::bkey::BkeySC<'a, _>, mut for<'a> crate::btree::bkey::BkeyS<'a, _>,
            for<'a> &'a crate::btree::bkey::BkeyI<_>, mut for<'a> &'a mut crate::btree::bkey::BkeyI<_>,
            mut for<'a, 't, C: crate::btree::bkey::KeyCursor> crate::btree::iter::TransBkey<'a, 't, _, C>,
            for<'a> &'a crate::btree::bkey::BkeyI<_> => crate::btree::bkey::BkeySC<'a, _>,
            for<'a, 'b> &'a crate::btree::bkey::BkeyS<'b, _> => crate::btree::bkey::BkeySC<'a, _>,
            mut for<'a> &'a mut crate::btree::bkey::BkeyI<_> => crate::btree::bkey::BkeyS<'a, _>,
            for<'a, 'b, 't, C: crate::btree::bkey::KeyCursor>
                &'a crate::btree::iter::TransBkey<'b, 't, _, C> => crate::btree::bkey::BkeySC<'a, _>,
            mut for<'a, 'b, 't, C: crate::btree::bkey::KeyCursor>
                &'a mut crate::btree::iter::TransBkey<'b, 't, _, C> => crate::btree::bkey::BkeyS<'a, _>)]
    pub AnyVal<S: crate::btree::bkey::KeyState = crate::util::vstructs::Validated>
]);
