// SPDX-License-Identifier: GPL-2.0

//! An unsized vstruct is a Family of definitions, one per State, written by
//! #[unsized_vstruct]; jset<S> picks one. Validated, the default, is what's
//! been read and validated (assume_validated()): its counts are trusted.
//! Unvalidated is bytes from outside - off a device, from the kernel
//! (from_bytes()): its count is checked against them, its entries' as
//! they're walked. Each derefs to its header, Head<T>. The count
//! is private, read as u64s(): it changes only through what holds the value,
//! which has the room for it to grow.
//!
//! The states are a type system's, and the rules are:
//!  - The state is in the type, and we trust it. A value typed Validated is
//!    valid because of its type: code that holds one reads it, edits it,
//!    copies it, and makes new ones - inside the boundary our code keeps
//!    values valid; our own keys are valid by construction.
//!  - Validation is at the memory boundary with the outside world - disk,
//!    journal, ioctl, userspace. What comes in is Unvalidated.
//!  - Plain - any bytes are a value - is true of Unvalidated only. Validated
//!    isn't plain: it's what validating established.
//!  - Nothing makes a Validated value from what isn't one - not bytes, not an
//!    Unvalidated value - except validation. No Deref, cast, from-bytes
//!    constructor or conversion around that.
//!  - A part is in its holder's state, by its type: X<S>'s field, tail, arm
//!    or entry is a Y<S> - the holder's type parameter, not a word about its
//!    bytes.
//!  - Fields, and methods that read the same either way, are both states',
//!    written once on X<S>; methods that trust validation - that skip a check,
//!    an entry walk trusting counts - are X<Validated>'s alone.
//!  - A check validation makes - a walk's step is one - goes through the
//!    state, State::check_ok(): a validated value's error is Infallible, its
//!    failure asserted in debug builds, so what follows is code for Ok alone.
//!  - The unsafety is here, in vstructs, not in what uses it.
//! A change to them that breaks code holding a Validated value - reading it,
//! editing it, making one - is the wrong change: such code isn't a route.

use core::convert::Infallible;
use core::fmt::Debug;
use core::ops::Range;
use crate::{ArmRef, Plain, Unsized, VStructError};

/// Bytes from outside - off a device, from the kernel: a state, an unsized
/// vstruct's S. Its count was checked against the bytes it was made from;
/// its entries' are checked as they're walked, each an Unvalidated one.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Unvalidated;

/// What C read and validated: a state, an unsized vstruct's S - the default.
/// Its counts, and its entries', are trusted, as C trusts them; its entries
/// are Validated ones.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Validated;

/// What a Validated value of a type that grew is, extended to the current
/// type - see Family::Whole.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Whole;

/// A type's definitions, one per state - written by macro, #[unsized_vstruct],
/// #[counted], #[grown], #[whole] - and X<S>, the type in state S.
///
/// An unsized type's states are laid out alike - its header, then its tail -
/// so X<S> is its definition in each: one DST, generic over S, which says only
/// what's been checked of it.
///
/// A sized type's differ in structure - Whole is the struct, every field
/// there; in place, a DST as long as the value, X_validated<S>, generic over
/// the state as an unsized type is - and X<S> is a generic struct over the
/// one for S:
///
///   pub struct AllocV4<S: State = Whole> {
///       _state:   PhantomData<S>,
///       pub repr: <S as State>::Of<AllocV4Family>,
///   }
///
/// #[repr(transparent)], and its last field the definition, a DST or not: a
/// reference to one is a reference to the other, metadata and all. Not an
/// alias - <S as State>::Of<..> is a projection, and an impl for a projection
/// is E0118 if inherent, and breaks other crates' impls of the same trait
/// (E0119) - so impls attach to X<Validated>, X<Whole>, as to any type, and
/// X is what code names in every state. It derefs to the definition; the
/// definitions, named - X_validated, X_whole - are what the macros build it
/// from.
///
/// The Unvalidated definition is made from bytes, ArmRef, and none borrows:
/// so a container in state S can name a member as <S as State>::Of<its
/// family> and hand it out in S - read Unvalidated, restated in S
/// (tagged_union!'s typed()). The state propagates to every member.
pub trait Family {
    /// A value in place, in state S: one definition, generic over it.
    type InPlace<S: InPlace>: ?Sized + 'static;
    /// Validated and extended to the current type: every field there, so
    /// every field a field. An unsized vstruct's is its Validated - its
    /// header never grew.
    type Whole: ?Sized + 'static;
}

/// A state: which of a Family's definitions X<S> is. 'static, as each
/// definition is: X<S> holds only the state's name.
pub trait State: 'static {
    type Of<F: Family>: ?Sized + 'static;

    /// An error of a check validate makes: none, of a value validate made.
    type Err<E>;

    fn check_ok<T, E: Debug>(r: Result<T, E>) -> Result<T, Self::Err<E>>;

    #[inline(always)]
    #[track_caller]
    fn check_some<T, E: Debug>(o: Option<T>, err: impl FnOnce() -> E) -> Result<T, Self::Err<E>> {
        Self::check_ok(o.ok_or_else(err))
    }

    #[inline(always)]
    #[track_caller]
    fn check<E: Debug>(ok: bool, err: impl FnOnce() -> E) -> Result<(), Self::Err<E>> {
        Self::check_some(ok.then_some(()), err)
    }

    /// check(), of a condition too big to compute where it can't fail: of a
    /// value validate made, @ok is called only in debug builds, to assert -
    /// so what makes the check inlines, and isn't a call to nothing.
    #[track_caller]
    fn check_with<E: Debug>(ok: impl FnOnce() -> bool, err: impl FnOnce() -> E) -> Result<(), Self::Err<E>>;

    fn map_err<E, F>(e: Self::Err<E>, f: impl FnOnce(E) -> F) -> Self::Err<F>;

    fn err<E>(e: Self::Err<E>) -> E;

    type Checked<T, E>;

    fn checked<T, E>(r: Result<T, Self::Err<E>>) -> Self::Checked<T, E>;

    fn or_have<T>(c: Self::Checked<T, Partial<T>>) -> T;
}

#[inline(always)]
#[track_caller]
fn made_check_failed(e: &dyn Debug) -> ! {
    if cfg!(debug_assertions) {
        panic!("{e:?}, in a value typed validated: validate() let it through, or what holds it broke it");
    }
    unsafe { core::hint::unreachable_unchecked() }
}

/// @o, Some by a check made when the value it's of was: what made it says so.
#[inline(always)]
#[track_caller]
pub fn checked<T>(o: Option<T>) -> T {
    match o {
        Some(v) => v,
        None    => made_check_failed(&format_args!("None, of an Option<{}>", core::any::type_name::<T>())),
    }
}

impl State for Unvalidated {
    type Of<F: Family> = F::InPlace<Unvalidated>;
    type Err<E> = E;

    fn check_ok<T, E: Debug>(r: Result<T, E>) -> Result<T, E> {
        r
    }

    #[inline(always)]
    fn check_with<E: Debug>(ok: impl FnOnce() -> bool, err: impl FnOnce() -> E) -> Result<(), E> {
        Self::check(ok(), err)
    }

    fn map_err<E, F>(e: E, f: impl FnOnce(E) -> F) -> F {
        f(e)
    }

    fn err<E>(e: E) -> E {
        e
    }

    type Checked<T, E> = Result<T, E>;

    fn checked<T, E>(r: Result<T, E>) -> Result<T, E> {
        r
    }

    fn or_have<T>(c: Result<T, Partial<T>>) -> T {
        c.unwrap_or_else(|p| p.have)
    }
}

/// A state validate made: its checks can't fail.
macro_rules! validated_state {
    ($st:ident, $of:ty) => {
        impl State for $st {
            type Of<F: Family> = $of;
            type Err<E> = Infallible;

            #[inline(always)]
            #[track_caller]
            fn check_ok<T, E: Debug>(r: Result<T, E>) -> Result<T, Infallible> {
                match r {
                    Ok(v)  => Ok(v),
                    Err(e) => made_check_failed(&e),
                }
            }

            #[inline(always)]
            #[track_caller]
            fn check_with<E: Debug>(ok: impl FnOnce() -> bool, err: impl FnOnce() -> E) -> Result<(), Infallible> {
                if cfg!(debug_assertions) && !ok() {
                    made_check_failed(&err());
                }
                Ok(())
            }

            fn map_err<E, F>(e: Infallible, _: impl FnOnce(E) -> F) -> Infallible {
                match e {}
            }

            fn err<E>(e: Infallible) -> E {
                match e {}
            }

            type Checked<T, E> = T;

            #[inline(always)]
            fn checked<T, E>(r: Result<T, Infallible>) -> T {
                let Ok(v) = r;
                v
            }

            #[inline(always)]
            fn or_have<T>(c: T) -> T {
                c
            }
        }
    };
}

validated_state!(Validated, F::InPlace<Validated>);

/// A value in place, Validated or Unvalidated: a sized family's definition
/// in place, X_validated<S>, which X<S> derefs to in either - for code generic
/// over the state, which can't see that S's Of is it.
pub trait InPlace: State + Sized {
    fn def<F: Family>(r: &Self::Of<F>) -> &F::InPlace<Self>;
    fn def_mut<F: Family>(r: &mut Self::Of<F>) -> &mut F::InPlace<Self>;

    /// The other way, as a pointer: what X<S> is made from, its Unsized's.
    fn of_ptr<F: Family>(p: *const F::InPlace<Self>) -> *const Self::Of<F>;
    fn of_ptr_mut<F: Family>(p: *mut F::InPlace<Self>) -> *mut Self::Of<F>;
}

impl InPlace for Unvalidated {
    fn def<F: Family>(r: &Self::Of<F>) -> &F::InPlace<Self> { r }
    fn def_mut<F: Family>(r: &mut Self::Of<F>) -> &mut F::InPlace<Self> { r }
    fn of_ptr<F: Family>(p: *const F::InPlace<Self>) -> *const Self::Of<F> { p }
    fn of_ptr_mut<F: Family>(p: *mut F::InPlace<Self>) -> *mut Self::Of<F> { p }
}

impl InPlace for Validated {
    fn def<F: Family>(r: &Self::Of<F>) -> &F::InPlace<Self> { r }
    fn def_mut<F: Family>(r: &mut Self::Of<F>) -> &mut F::InPlace<Self> { r }
    fn of_ptr<F: Family>(p: *const F::InPlace<Self>) -> *const Self::Of<F> { p }
    fn of_ptr_mut<F: Family>(p: *mut F::InPlace<Self>) -> *mut Self::Of<F> { p }
}

validated_state!(Whole, F::Whole);

// Not a definition in place - so a family's X<Whole> has impls of its own,
// beside X<S: InPlace>'s, in the crate that defines X.
impl !InPlace for Whole {}

/// A family's type, X<S>, in another state: In<T> is X<T> - for code generic
/// over X that names it in a state, X<Validated> from X. State is S.
pub trait InState {
    type In<T: State>: ?Sized;
    type State: State;
}

/// A type laid out as its Unvalidated self is - the same bytes, at the same
/// length, are one in each state: a family's X<S> in place, a #[sized_val]
/// value's X<S>.
///
/// # Safety
/// Self and Unvalidated, In<Unvalidated>, are Unsized alike, over the same
/// fields: from_raw() of the same bytes is the same value's pointer in each,
/// and what bytes are an Unvalidated one, as memory, are a Self.
pub unsafe trait Restate: InState + Unsized {
    /// Itself Unvalidated: what its bytes are read as, checked.
    type Unvalidated: ?Sized + Unsized + ArmRef + Plain;
}

/// @v's Unvalidated view, to edit as bytes. Its users write sections' bytes;
/// they go to typed writes, and this goes.
///
/// # Safety
/// What's written through it leaves @v a valid T: it's still typed one.
pub unsafe fn unvalidated_mut<T: Restate + ?Sized>(v: &mut T) -> &mut T::Unvalidated {
    // SAFETY: the same bytes, as long, laid out alike - Restate's
    unsafe { &mut *<T::Unvalidated as Unsized>::from_raw_mut((v as *mut T).cast(), size_of_val(v)) }
}

/// What an Unvalidated value has of what was asked for: the range cut at its
/// end, and the overrun.
#[derive(Debug)]
pub struct Partial<P> {
    pub have: P,
    pub err:  VStructError,
}

/// @r of @s, a value in state S: its bounds a check validate makes,
/// State::check() - unchecked in a value validate made, a Partial in an
/// Unvalidated one that's short of them. An accessor written once over S
/// returns this Result, and X<Validated> has a wrapper without it.
#[inline(always)]
pub fn get<S: State, T>(s: &[T], r: Range<usize>) -> Result<&[T], S::Err<Partial<&[T]>>> {
    let len = s.len();
    match S::check(r.start <= r.end && r.end <= len, || ()) {
        Ok(())  => Ok(&s[r]),
        Err(e)  => Err(S::map_err(e, |()| Partial { have: &s[r.start.min(len)..], err: overrun::<T>(r, len) })),
    }
}

#[inline(always)]
pub fn get_mut<S: State, T>(s: &mut [T], r: Range<usize>) -> Result<&mut [T], S::Err<Partial<&mut [T]>>> {
    let len = s.len();
    match S::check(r.start <= r.end && r.end <= len, || ()) {
        Ok(())  => Ok(&mut s[r]),
        Err(e)  => Err(S::map_err(e, |()| Partial { have: &mut s[r.start.min(len)..], err: overrun::<T>(r, len) })),
    }
}

/// The T at @r - bytes from the start of a value in state S - of @b, its
/// memory from @at: a #[whole] type's section.
///
/// # Safety
/// The value is at T's alignment, as long as a multiple of it, and @r starts
/// at a multiple of it; and its bytes there are a T in S - any are a [Plain],
/// and a Validated value's List is one its validate checked.
#[inline(always)]
pub unsafe fn section<S: State, T: ?Sized + Unsized>(b: &[u8], at: usize, r: Range<usize>)
    -> Result<&T, S::Err<Partial<&T>>>
{
    let of = |b: &[u8]| unsafe { &*T::from_raw(b.as_ptr(), b.len()) };
    get::<S, _>(b, r.start.wrapping_sub(at)..r.end.saturating_sub(at))
        .map(of).map_err(|e| S::map_err(e, |p| Partial { have: of(p.have), err: p.err }))
}

/// # Safety
/// As section()'s.
#[inline(always)]
pub unsafe fn section_mut<S: State, T: ?Sized + Unsized>(b: &mut [u8], at: usize, r: Range<usize>)
    -> Result<&mut T, S::Err<Partial<&mut T>>>
{
    let of = |b: &mut [u8]| unsafe { &mut *T::from_raw_mut(b.as_mut_ptr(), b.len()) };
    get_mut::<S, _>(b, r.start.wrapping_sub(at)..r.end.saturating_sub(at))
        .map(of).map_err(|e| S::map_err(e, |p| Partial { have: of(p.have), err: p.err }))
}

/// Each section of @ranges, (name, alignment, range), within the value, @len
/// bytes long, none starting before the end of the one before, or of its
/// fields, @tail, and each a whole number of its alignment long: a reference
/// to one claims no bytes past it.
pub fn check_sections(tail: usize, len: usize,
                      ranges: impl IntoIterator<Item = (&'static str, usize, Option<Range<usize>>)>)
    -> Result<(), VStructError>
{
    let mut end = tail;
    for (ty, align, r) in ranges {
        let Some(r) = r else { continue };
        if r.start < end {
            return Err(VStructError::Overlap { ty, at: r.start, end });
        }
        end = r.end.max(r.start);
        if end > len {
            return Err(VStructError::Overrun { ty, want: end, have: len });
        }
        if (end - r.start) % align != 0 {
            return Err(VStructError::Ragged { ty, len: end - r.start });
        }
    }
    Ok(())
}

/// What validate checks of every value before its type's validate: a
/// #[whole] type's sections each within it, none before the one before - the
/// ranges its accessors don't check in a value validate made - and each
/// section's own: a nested value's. An array and a List have none.
pub trait Sections {
    fn check_sections(&self) -> Result<(), VStructError> {
        Ok(())
    }
}

impl<E> Sections for [E] {}

impl<E: ?Sized, S: State, End> Sections for crate::List<E, S, End> {}

pub(crate) fn overrun<T: ?Sized>(r: Range<usize>, have: usize) -> VStructError {
    VStructError::Overrun { ty: core::any::type_name::<T>(), want: r.end, have }
}

/// What the family macros (cstruct-macros' vstructs.rs) make of a type,
/// beyond what its fields say: a sized type's X<S>, an unsized type's, and
/// each DST definition's impls.
#[doc(hidden)]
#[macro_export]
macro_rules! vstruct_family {
    // A sized type's X<S>, over its definition in S: Whole, the struct
    // @whole, with those of @derives that are X<Whole>'s too; in place,
    // Validated or Unvalidated, its DST @inplace
    (sized $name:ident, $fam:ident, $inplace:ident, $whole:ident, $doc:literal, [$($derive:ident),*]) => {
        $crate::vstruct_family!(@type $name, $fam, $doc);
        $crate::vstruct_family!(@deref $name, $fam);
        $crate::vstruct_family!(@arm $name, $fam);
        $crate::vstruct_family!(@in_place $name, $fam, $inplace);
        $crate::vstruct_family!(@whole $name, $whole $(, $derive)*);
        $crate::vstruct_family!(@whole_init $name<$crate::Whole>);
    };

    // A whole value, by value, is its form in place's constructor
    (@whole_init $by_value:ty) => {
        unsafe impl $crate::dst_room::DstInit<<$by_value as $crate::InState>::In<$crate::Validated>> for $by_value {
            #[inline]
            fn size(&self) -> usize {
                ::core::mem::size_of::<Self>()
            }

            #[inline]
            fn init(self, slot: $crate::dst_room::Slot<'_, <$by_value as $crate::InState>::In<$crate::Validated>>)
                -> usize
            {
                // the same bytes, in place
                unsafe { slot.copy_of(&self) };
                ::core::mem::size_of::<Self>()
            }
        }
    };

    // An unsized type's X<S>, its own definition in every state: a sized
    // union's arm as long as its count says, and made from bytes, or a
    // pointer to its header @head, in the state the caller names - as long
    // as @len, of the header @h, says
    (unsized $name:ident, $head:ident, |$h:ident| $len:expr) => {
        $crate::vstruct_family!(@in_state $name);
        impl<S: $crate::State> $crate::Sections for $name<S> {}
        $crate::vstruct_family!(@self_sized $name, $head, |$h| $len);
        $crate::vstruct_family!(@state $name, Unvalidated);
        $crate::vstruct_family!(@state $name, Validated);
        $crate::vstruct_family!(@restate $name, Unvalidated, Validated);
    };

    // A DST definition, $ty - with impl generics [$g] - its head @head's
    // fields, then its tail of @elem from @tail_at, aligned to @align: it
    // derefs to @deref, as long as its reference says.
    (dst [$($g:tt)*] $ty:ty, $head:ty, $deref:ty, $elem:ty, $tail_at:expr, $align:expr) => { const _: () = {
        use $crate::*;

        impl<$($g)*> ::core::ops::Deref for $ty {
            type Target = $deref;
            #[inline]
            fn deref(&self) -> &$deref {
                // SAFETY: its first bytes, as many as the head has, are the head's
                // fields, at the head's offsets - asserted where it's defined, each
                // Plain - and any of its tail they reach: it's no shorter than the
                // head, as Unsized says; the target is the head, or
                // #[repr(transparent)] over it
                unsafe { &*(self as *const Self).cast::<$deref>() }
            }
        }

        // its fields, typed, in any state: a value is edited by them
        //
        // XXX: known soundness issue w.r.t. value type: a count in the head -
        // its own, or an embedded header's - is written through it, which
        // SelfSized says can't change through a &mut Self. Until counts are
        // private.
        impl<$($g)*> ::core::ops::DerefMut for $ty {
            #[inline]
            fn deref_mut(&mut self) -> &mut $deref {
                unsafe { &mut *(self as *mut Self).cast::<$deref>() }
            }
        }

        impl<$($g)*> DstHead for $ty {
            type Head = $head;
        }

        // SAFETY: its head's fields, each Plain, then its tail at TAIL - as
        // asserted where it's defined - Plain; from_raw() makes the tail as
        // long as @bytes past TAIL
        unsafe impl<$($g)*> Unsized for $ty {
            type Elem = $elem;
            const TAIL: usize = $tail_at;
            const MIN_BYTES: usize = size_of::<$head>();
            const ALIGN: usize = $align;
            #[inline]
            fn from_raw(p: *const u8, bytes: usize) -> *const Self {
                let n = bytes.saturating_sub(Self::TAIL) / size_of::<$elem>();
                ::core::ptr::slice_from_raw_parts(p.cast::<$elem>(), n) as *const Self
            }
            #[inline]
            fn from_raw_mut(p: *mut u8, bytes: usize) -> *mut Self {
                let n = bytes.saturating_sub(Self::TAIL) / size_of::<$elem>();
                ::core::ptr::slice_from_raw_parts_mut(p.cast::<$elem>(), n) as *mut Self
            }
        }

        const _: () = {
            assert_plain::<$elem>();
            assert!($tail_at <= size_of::<$head>());
            // the tail is laid out at TAIL rounded up to its elements'
            // alignment: from_raw()'s length is right only if that's TAIL
            assert!($tail_at % align_of::<$elem>() == 0, "a vstruct's tail not aligned for its elements");
        };

        // as a tagged union's arm: all the bytes its storage says are its
        impl<$($g)*> ArmRef for $ty {
            const MIN_LEN: usize = size_of::<$head>();

            fn arm_len(b: &[u8]) -> Option<usize> {
                fits::<Self>(b).then_some(b.len())
            }

            fn whole_len(len: usize) -> Option<usize> {
                whole_len::<Self>(len)
            }
        }

        impl<$($g)*> $ty {
            /// Its bytes, every one.
            pub fn as_bytes(&self) -> &[u8] {
                unsafe { ::core::slice::from_raw_parts((self as *const Self).cast::<u8>(), size_of_val(self)) }
            }

            /// Its bytes, to edit: an Unvalidated one's, as any bytes are one.
            #[allow(dead_code)]
            pub(crate) fn as_bytes_mut(&mut self) -> &mut [u8]
            where
                Self: $crate::Plain,
            {
                $crate::plain_bytes_mut(self)
            }
        }
    }; };

    // A sized type's X<S>: #[repr(transparent)] over its definition in S, so
    // a reference to one is a reference to the other, and impls attach to
    // X<S> for the state they're for
    (@type $name:ident, $fam:ident, $doc:literal) => {
        #[doc = $doc]
        #[repr(transparent)]
        #[allow(non_camel_case_types)]
        pub struct $name<S: $crate::State = $crate::Whole> {
            _state:   ::core::marker::PhantomData<S>,
            /// Its definition in state S - for offset_of!(), repr.field.
            ///
            /// XXX: known soundness issue w.r.t. value type: pub, so a
            /// definition - any bytes - can be assigned over a Validated one.
            pub repr: <S as $crate::State>::Of<$fam>,
        }

        // transparent over its definition: zeroed when that may be
        unsafe impl<S: $crate::State> ::pin_init::Zeroable for $name<S>
            where <S as $crate::State>::Of<$fam>: ::pin_init::Zeroable {}

        $crate::vstruct_family!(@in_state $name);
    };

    (@in_state $name:ident) => {
        impl<S: $crate::State> $crate::InState for $name<S> {
            type In<T: $crate::State> = $name<T>;
            type State = S;
        }
    };

    // To its definition in each state: Whole's, and in place its definition
    // in S, for code generic over the state
    (@deref $name:ident, $fam:ident) => { const _: () = {
        use $crate::{Family, InPlace};

        $crate::vstruct_family!(@deref_to_def $name, $fam, Whole);

        impl<S: InPlace> ::core::ops::Deref for $name<S> {
            type Target = <$fam as Family>::InPlace<S>;
            #[inline]
            fn deref(&self) -> &Self::Target { S::def::<$fam>(&self.repr) }
        }

        impl<S: InPlace> ::core::ops::DerefMut for $name<S> {
            #[inline]
            fn deref_mut(&mut self) -> &mut Self::Target { S::def_mut::<$fam>(&mut self.repr) }
        }
    }; };
    (@deref_to_def $name:ident, $fam:ident, $($st:ident),*) => { $(const _: () = {
        use $crate::{$st, State};

        impl ::core::ops::Deref for $name<$st> {
            type Target = <$st as State>::Of<$fam>;
            #[inline]
            fn deref(&self) -> &Self::Target { &self.repr }
        }

        impl ::core::ops::DerefMut for $name<$st> {
            #[inline]
            fn deref_mut(&mut self) -> &mut Self::Target { &mut self.repr }
        }
    };)* };

    // An arm of what a Validated one is an arm of - the struct, X<Whole> -
    // and in place, laid out as its definition in S is
    (@arm $name:ident, $fam:ident) => { const _: () = {
        use $crate::ArmOf;
        use $crate::{ArmRef, Family, InPlace, Validated, Whole};

        impl<U: ?Sized> ArmOf<U> for $name<Whole>
        where
            $name<Validated>: ArmOf<U>,
        {
            type Tag = <$name<Validated> as ArmOf<U>>::Tag;
            const TAG: Self::Tag = <$name<Validated> as ArmOf<U>>::TAG;
        }

        impl<S: InPlace> ArmRef for $name<S> {
            const MIN_LEN: usize = <<$fam as Family>::InPlace<S> as ArmRef>::MIN_LEN;

            fn arm_len(b: &[u8]) -> Option<usize> {
                <<$fam as Family>::InPlace<S> as ArmRef>::arm_len(b)
            }

            fn whole_len(len: usize) -> Option<usize> {
                <<$fam as Family>::InPlace<S> as ArmRef>::whole_len(len)
            }
        }
    }; };

    // Unsized as its definition @def is, a reference to it made one to @ty by
    // @of - in a state, or generic over the impl's [@g]
    (@unsized [$($g:tt)*] $ty:ty, $def:ty, |$p:ident| $of:expr, |$q:ident| $of_mut:expr) => { const _: () = {
        use $crate::{DstHead, Unsized};

        impl<$($g)*> DstHead for $ty {
            type Head = <$def as DstHead>::Head;
        }

        // SAFETY: #[repr(transparent)] over its definition, whose Unsized it is
        unsafe impl<$($g)*> Unsized for $ty {
            type Elem = <$def as Unsized>::Elem;
            const TAIL: usize = <$def as Unsized>::TAIL;
            const MIN_BYTES: usize = <$def as Unsized>::MIN_BYTES;
            const ALIGN: usize = <$def as Unsized>::ALIGN;
            #[inline]
            fn from_raw(p: *const u8, bytes: usize) -> *const Self {
                let $p = <$def as Unsized>::from_raw(p, bytes);
                $of as *const Self
            }
            #[inline]
            fn from_raw_mut(p: *mut u8, bytes: usize) -> *mut Self {
                let $q = <$def as Unsized>::from_raw_mut(p, bytes);
                $of_mut as *mut Self
            }
        }
    }; };

    // Any bytes are one Unvalidated, as its definition's are - and only then:
    // a Validated or Whole one is had by validating
    (@plain $name:ident, Unvalidated, $def:ty) => {
        // SAFETY: as its definition is
        unsafe impl $crate::Plain for $name<$crate::Unvalidated>
            where $def: $crate::Plain {}
    };
    (@plain $name:ident, $st:ident, $def:ty) => {};

    // In place, Validated or Unvalidated: its DST in that state, @def<S>, as
    // long as its reference says - one impl over the state, so code generic
    // over it has one
    (@in_place $name:ident, $fam:ident, $def:ident) => {
        $crate::vstruct_family!(@unsized [S: $crate::InPlace] $name<S>, $def<S>,
            |p| S::of_ptr::<$fam>(p), |p| S::of_ptr_mut::<$fam>(p));
        $crate::vstruct_family!(@plain $name, Unvalidated, $def<$crate::Unvalidated>);
        $crate::vstruct_family!(@restate $name, Validated, Unvalidated);
    };

    // Laid out alike in place, Validated or Unvalidated: one definition,
    // generic over the state
    (@restate $name:ident, $($st:ident),*) => { $(
        // SAFETY: in place, both states are the one generic definition
        unsafe impl $crate::Restate for $name<$crate::$st> {
            type Unvalidated = $name<$crate::Unvalidated>;
        }
    )* };

    // An unsized type, in any state: made from a pointer to its header, @head,
    // as long as @len, of it, says
    (@self_sized $name:ident, $head:ident, |$h:ident| $len:expr) => { const _: () = {
        use $crate::*;

        // SAFETY: its header's count says how long it is, and that's a
        // private field - Deref is to the header, to read - in every state
        // alike
        unsafe impl<S: State> SelfSized for $name<S> {
            const ALIGN: usize = align_max(<Self as Unsized>::ALIGN, align_of::<<Self as Unsized>::Elem>());
            const MIN_BYTES: usize = <Self as Unsized>::MIN_BYTES;

            unsafe fn from_thin(p: *const ()) -> *const Self {
                let $h: &$head = unsafe { &*p.cast() };
                <Self as Unsized>::from_raw(p.cast(), $len)
            }

            fn len_in(b: &[u8]) -> Result<usize, VStructError> {
                len_at::<Self>(b, |$h: &$head| $len)
            }
        }
    }; };

    // An unsized type in state @st: made from bytes, or from the other state
    (@state $name:ident, $st:ident) => { const _: () = {
        use $crate::*;

        // every family's way in, whether or not this one's used
        #[allow(dead_code)]
        impl $name<$st> {
            $crate::vstruct_family!(@state_only $name, $st);
        }
    }; };

    (@state_only $name:ident, Unvalidated) => {
        /// It at the start of @bytes - off a device, from the kernel - as
        /// many as its count says: an error if they don't hold its header,
        /// aligned, or that many.
        pub fn from_bytes(bytes: &[u8]) -> Result<&Self, VStructError> {
            from_bytes::<Self>(bytes)
        }

        /// from_bytes(), mutably.
        pub fn from_bytes_mut(bytes: &mut [u8]) -> Result<&mut Self, VStructError> {
            from_bytes_mut::<Self>(bytes)
        }

        /// It, Validated - the unsafe way up: both states are laid out
        /// alike, so it's the same bytes, at the same length.
        ///
        /// # Safety
        /// What Validated says of it is true: validate passed.
        pub unsafe fn assume_validated(&self) -> &$name<Validated> {
            let p = <$name<Validated> as Unsized>::from_raw((self as *const Self).cast(), size_of_val(self));
            // SAFETY: its bytes, as long as they are; the caller's, that
            // they're Validated
            unsafe { &*p }
        }

        /// assume_validated(), mutably.
        ///
        /// # Safety
        /// As assume_validated()'s.
        pub unsafe fn assume_validated_mut(&mut self) -> &mut $name<Validated> {
            let p = <$name<Validated> as Unsized>::from_raw_mut((self as *mut Self).cast(), size_of_val(self));
            // SAFETY: as assume_validated()'s
            unsafe { &mut *p }
        }
    };

    (@state_only $name:ident, Validated) => {
        /// It, Unvalidated - the safe way down: both states are laid out
        /// alike, and an Unvalidated one trusts nothing - for what reads
        /// one that may not be valid, a printer.
        pub fn as_unvalidated(&self) -> &$name<Unvalidated> {
            let p = <$name<Unvalidated> as Unsized>::from_raw((self as *const Self).cast(), size_of_val(self));
            // SAFETY: its bytes, as long as they are
            unsafe { &*p }
        }
    };

    // X<Whole>, a sized type's: the struct @whole, with the value traits it
    // derives that are X<Whole>'s too
    (@whole $name:ident, $whole:ident $(, $derive:ident)*) => { const _: () = {
        use $crate::*;

        $crate::vstruct_family!(@unsized [] $name<Whole>, $whole, |p| p, |p| p);
        $crate::vstruct_family!(@sized_self_sized [] $name<Whole>);
        $($crate::vstruct_family!(@whole_derive $derive, $name, $whole);)*
    }; };

    // A sized type, as long as its type: with impl generics [$g]
    (@sized_self_sized [$($g:tt)*] $ty:ty) => {
        unsafe impl<$($g)*> $crate::SelfSized for $ty {
            const ALIGN: usize = ::core::mem::align_of::<Self>();
            const MIN_BYTES: usize = ::core::mem::size_of::<Self>();

            unsafe fn from_thin(p: *const ()) -> *const Self {
                p.cast()
            }

            fn len_in(b: &[u8]) -> Result<usize, $crate::VStructError> {
                $crate::sized_len_in::<Self>(b)
            }
        }
    };

    (@whole_derive Clone, $name:ident, $whole:ident) => {
        impl Clone for $name<Whole> {
            fn clone(&self) -> Self {
                $name { _state: ::core::marker::PhantomData, repr: self.repr.clone() }
            }
        }
    };
    (@whole_derive Copy, $name:ident, $whole:ident) => {
        impl Copy for $name<Whole> {}
    };
    (@whole_derive Default, $name:ident, $whole:ident) => {
        impl Default for $name<Whole> {
            fn default() -> Self {
                $name { _state: ::core::marker::PhantomData, repr: Default::default() }
            }
        }
    };
    // Plain, the struct: every byte of a Whole one initialized, to read - not
    // any bytes a Whole one, which is Validated
    (@whole_derive Plain, $name:ident, $whole:ident) => {
        // SAFETY: #[repr(transparent)] over the struct, which is Plain
        unsafe impl NoUninit for $name<Whole> {}
    };
    (@whole_derive TypeInfo, $name:ident, $whole:ident) => {
        impl $crate::typeinfo::TypeInfo for $name<Whole> {
            const INFO: &'static $crate::typeinfo::StructInfo = <$whole as $crate::typeinfo::TypeInfo>::INFO;
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_sections_bounds() {
        assert!(matches!(check_sections(8, 16, [("a", 1, Some(24..16))]),
                         Err(VStructError::Overrun { want: 24, have: 16, .. })));
        assert!(matches!(check_sections(8, 16, [("a", 1, Some(8..12)), ("b", 1, Some(4..16))]),
                         Err(VStructError::Overlap { at: 4, end: 12, .. })));
        assert!(matches!(check_sections(8, 16, [("a", 8, Some(8..14))]),
                         Err(VStructError::Ragged { len: 6, .. })));
        assert!(check_sections(8, 16, [("a", 4, Some(8..12)), ("b", 1, None), ("c", 8, Some(16..16))]).is_ok());
    }
}
