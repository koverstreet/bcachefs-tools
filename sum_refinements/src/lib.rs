// SPDX-License-Identifier: MIT OR Apache-2.0

//! Refinements of a sum type, by trait.
//!
//! A *refinement* of a sum type is the sum restricted to some of its
//! variants. This crate makes one from a trait: the variants whose payload
//! type - its *summand* - implements the trait. The refinement is an enum of
//! just those variants, laid out like the sum, so narrowing a reference is a
//! tag check. A summand is also a refinement, of its one variant, and the sum
//! the refinement of all of them.
//!
//! ```
//! use sum_refinements::prelude::*;
//! use sum_refinements::{has_sum_refinements, sum_match, sum_refinement, summand};
//!
//! #[summand(IsRound)]
//! pub struct Circle { r: f32 }
//! #[summand(IsRound)]
//! pub struct Ring { r: f32, inner: f32 }
//! #[summand]
//! pub struct Square { side: f32 }
//!
//! #[has_sum_refinements]
//! #[repr(u8)]
//! pub enum Shape {
//!     Circle(Circle),
//!     Ring(Ring),
//!     Square(Square),
//! }
//!
//! // Round: the enum of Shape's variants whose payload is IsRound
//! #[sum_refinement(Shape => Round)]
//! pub trait IsRound {
//!     fn radius(&self) -> f32;
//! }
//!
//! impl IsRound for Circle { fn radius(&self) -> f32 { self.r } }
//! impl IsRound for Ring   { fn radius(&self) -> f32 { self.r } }
//!
//! fn main() {
//!     let s = Shape::Ring(Ring { r: 2.0, inner: 1.0 });
//!
//!     // narrowing, to a refinement or to a summand
//!     let round = s.narrow_ref::<Round>().unwrap();
//!     assert_eq!(round.radius(), 2.0);                 // Ring's radius()
//!     assert!(s.narrow_ref::<Circle>().is_none());
//!     assert_eq!(s.narrow_ref::<Ring>().unwrap().inner, 1.0);
//!
//!     // a refinement is an enum of its own variants
//!     match round {
//!         Round::Circle(c) => assert_eq!(c.r, 2.0),
//!         Round::Ring(r) => assert_eq!(r.inner, 1.0),
//!     }
//!
//!     // widening
//!     let s: Shape = Round::from(Circle { r: 1.0 }).into();
//!
//!     // a match whose cases are refinements or summands
//!     let size = sum_match!(s,
//!         Round(r) => r.radius(),
//!         Square(sq) => sq.side);
//!     assert_eq!(size, 1.0);
//! }
//! ```
//!
//! # Declaring a sum
//!
//! [`#[has_sum_refinements]`](has_sum_refinements) on an enum makes it a
//! [`Sum`]. The enum needs an integer `repr` and nothing else in it, so
//! refinements can copy its layout; discriminants below 64; and each variant
//! either empty or with one payload whose type has [`#[summand]`](summand).
//!
//! `#[summand(Trait, ..)]` on a payload type lists the refinement traits it
//! implements. A macro can't see which traits a type implements, so the list
//! is checked against the impls, both ways, at compile time. A payload type
//! without `#[summand]` is reported as "cannot find macro".
//!
//! # Declaring a refinement
//!
//! [`#[sum_refinement(Sum => Name)]`](sum_refinement) on a trait generates
//! `Name`, and implements the trait for every [`Form`] of `Name`, or of any
//! refinement inside it, each method a match on the tag. So a subtrait's
//! refinement has its supertraits' methods.
//!
//! - Methods take `&self` or `&mut self`, aren't generic, and don't return
//!   `Self`.
//! - A trait with a lifetime is a *reference trait*: its methods take
//!   `self`, its summands implement it on `&'a T` or `&'a mut T`, and it's
//!   implemented for the forms that are references.
//! - A trait with associated types or constants gets `Name`, but no impl.
//! - Without `=> Name`, the trait gets no type of its own: for an edit trait
//!   beside a read trait, with the same summands.
//!
//! The trait may be generic over the sum's type parameters, by name. The
//! refinement is generated where it's declared, so whatever the sum names
//! must be nameable there; full paths always are.
//!
//! # Narrowing and widening
//!
//! [`Form::narrow`] narrows a value to a refinement or a summand by checking
//! the tag; [`Form::narrow_ref`] and `narrow_mut` narrow a reference. By
//! reference, an enum can't be retyped to a bigger one - from a refinement
//! back to the sum, say: that's a compile error.
//! Widening can't fail: `From` goes from a summand to a refinement and from a
//! refinement to the sum, and [`Form::widen`] to any refinement with all its
//! variants ([`Refines`]).
//!
//! # Generic sums
//!
//! A sum can be generic over types, such as a validation state. Its type
//! parameters need defaults and must be `'static`; lifetimes and constants
//! aren't supported. A refinement named without parameters means the
//! value's instance:
//!
//! ```
//! use core::marker::PhantomData;
//! use sum_refinements::prelude::*;
//! use sum_refinements::{has_sum_refinements, sum_refinement, summand};
//!
//! pub struct Unvalidated;
//! pub struct Validated;
//!
//! #[summand(HasData)]
//! pub struct Extent<S: 'static = Validated> { size: u32, _s: PhantomData<S> }
//! #[summand]
//! pub struct Inode<S: 'static = Validated>(PhantomData<S>);
//!
//! #[has_sum_refinements]
//! #[repr(u8)]
//! pub enum Key<S: 'static = Validated> { Extent(Extent<S>), Inode(Inode<S>) }
//!
//! #[sum_refinement(Key => Data)]
//! pub trait HasData { fn size(&self) -> u32; }
//!
//! impl<S> HasData for Extent<S> { fn size(&self) -> u32 { self.size } }
//!
//! fn main() {
//!     let k = Key::<Unvalidated>::Extent(Extent { size: 8, _s: PhantomData });
//!     let d: &Data<Unvalidated> = k.narrow_ref::<Data>().unwrap();    // not Data<Validated>
//!     assert_eq!(d.size(), 8);
//! }
//! ```
//!
//! # Sums with a shared header
//!
//! [`shared_header_sum!`] makes a sum that isn't a Rust enum: values its
//! owner holds in types of its own, a header with the tag followed by the
//! payload, like a filesystem's keys. The variants come from an x-macro's
//! rows. A hook macro the sum names declares each refinement's type.
//!
//! The owner's types are the sum's *forms* ([`Form`]): a form holding a
//! refinement is the same type with a different type parameter, `As<W>`,
//! retyped by [`Retype`], its payload given by [`Payload`]. A form is a
//! *value*, the key itself, possibly unsized, or a *reference type*, a
//! reference or a small type holding one, passed by value. `&K` and `&mut K`
//! are forms of any value form `K`, retyped in place; their `Retype` and
//! `Payload` are the owner's to write.
//!
//! `#[forms(..)]` lists the forms, and the conversions between them, for
//! generated `From` impls: one to each form of the sum, of each refinement
//! and of each summand, from anything [`Below`] it - generic in what it's
//! from, so a summand converts to any refinement of it, or the sum, in one
//! step. `#[order(Trait, mut EditTrait)]` orders the sum's instances,
//! `Sum<A>: Trait<Sum<B>, Out = Same | Less>`, and a conversion goes up that
//! order too - for the forms marked `mut`, that edit the value, only where
//! it's `EditTrait` too: elsewhere, a greater instance could write what the
//! lesser can't hold. The sum and each refinement get a view,
//! `NameTyped<K>`, an enum of their variants made by [`Form::typed`].
//! `#[open(name)]` adds a variant to the sum's view for a tag no row has.
//! With `in module;`, the sum's view has `Name_match!(view, T(k) => body,
//! name(k) => other)`, which runs one body on each variant, `T` its payload's
//! type at its defaults.
//!
//! # How it works
//!
//! A refinement expands through a macro named after its sum, which lists the
//! variants, then through each summand's macro, which lists its traits; with
//! all the answers in, it generates the refinement. The trait's impl is one
//! blanket impl over every [`Form`] whose contents [`Refines`] the
//! refinement, each method a match on the tag. `Refines` compares type-level
//! copies of the variant masks ([`SumRefinement::Tags`]), since a bound on the
//! constant itself would need `generic_const_exprs`. The impls are checked
//! against the lists by autoref specialization. It's all stable Rust.
//!
//! Narrowing tests the tag against a constant mask, `(1 << tag) & MASK`.

#![no_std]

use core::mem::{size_of, align_of, ManuallyDrop, MaybeUninit};
use core::ptr;

pub use sum_refinements_macros::{has_sum_refinements, shared_header_sum, sum_refinement, summand};

#[doc(hidden)]
pub use sum_refinements_macros::__collect;

/// The traits a refined value is used through.
pub mod prelude {
    pub use crate::Form;
}

/// A sum type.
pub trait Sum: 'static {}

/// A refinement of sum `S`: a refinement, a summand, or the sum itself. For a
/// generic sum, it's implemented for the type in any instance.
pub trait SumRefinement<S: ?Sized + Sum> {
    /// Its variants' tags, one bit each.
    const TAGS: u64;

    /// `TAGS` as a type, one bit per variant of `S`, so that [`Refines`] can
    /// be a bound. Replace with a bound on `TAGS` once `generic_const_exprs`
    /// is stable.
    type Tags;

    /// `Bit<false>` for a summand, `Bit<true>` for a refinement or the sum:
    /// a summand is below a refinement of the same variants.
    type Kind;

    /// This refinement in `S`'s instance; for a summand, its payload type.
    type Of: ?Sized + 'static;

    /// Whether `tag` is one of its variants.
    #[inline]
    fn has(tag: u32) -> bool {
        __private::has(Self::TAGS, tag)
    }
}

/// Refinement or summand `W` of form `K`'s sum, in its instance.
pub type Of<K, W> = <W as SumRefinement<<K as Form>::Sum>>::Of;

/// How a sum's value is held. An enum's value is the enum itself; a
/// shared-header sum's is held by its owner's types - a value, possibly
/// unsized, or a reference type. The methods taking `self` need a sized
/// form: an unsized value narrows through `&K`.
pub trait Form {
    /// The sum it holds a value of.
    type Sum: ?Sized + Sum;

    /// The refinement or summand it holds.
    type Holds: ?Sized + 'static;

    /// The same form holding a `W`; for an enum, `W` itself.
    type As<W: ?Sized + 'static>: ?Sized;

    /// The value's tag.
    fn tag(&self) -> u32;

    /// Whether the value's variant is one of `W`'s. Unlike [`Form::narrow`],
    /// it doesn't check [`Retype::holds`].
    fn is<W: ?Sized + SumRefinement<Self::Sum>>(&self) -> bool {
        W::has(self.tag())
    }

    /// The same form holding `W`, if the value is one.
    fn narrow<W>(self) -> Result<Self::As<Of<Self, W>>, Self>
        where W: ?Sized + SumRefinement<Self::Sum>, Self: Sized + Retype<Of<Self, W>>, Self::As<Of<Self, W>>: Sized
    {
        __private::narrow::<_, Of<Self, W>>(self, W::TAGS)
    }

    /// [`Form::narrow`], by reference: for a value form, whose `&K` and
    /// `&mut K` its owner retypes. An enum can't be retyped by reference to a
    /// bigger one:
    ///
    /// ```compile_fail
    /// use sum_refinements::prelude::*;
    /// use sum_refinements::{has_sum_refinements, sum_refinement, summand};
    /// #[summand(Small)] pub struct A(u8);
    /// #[summand] pub struct B(u64);
    /// #[has_sum_refinements] #[repr(u8)] pub enum E { A(A), B(B) }
    /// #[sum_refinement(E => Smalls)] pub trait Small {}
    /// fn main() { let s = Smalls::A(A(1)); let _: &E = (&s).widen(); }
    /// ```
    fn narrow_ref<'a, W>(&'a self) -> Option<<&'a Self as Form>::As<Of<Self, W>>>
        where W: ?Sized + SumRefinement<Self::Sum>, &'a Self: Retype<Of<Self, W>>,
              <&'a Self as Form>::As<Of<Self, W>>: Sized
    {
        __private::narrow::<_, Of<Self, W>>(self, W::TAGS).ok()
    }

    /// [`Form::narrow_ref`], mutably.
    fn narrow_mut<'a, W>(&'a mut self) -> Option<<&'a mut Self as Form>::As<Of<Self, W>>>
        where W: ?Sized + SumRefinement<Self::Sum>, &'a mut Self: Retype<Of<Self, W>>,
              <&'a mut Self as Form>::As<Of<Self, W>>: Sized
    {
        __private::narrow::<_, Of<Self, W>>(self, W::TAGS).ok()
    }

    /// The same form holding `W`, a refinement with all of these variants.
    ///
    /// ```
    /// use sum_refinements::prelude::*;
    /// use sum_refinements::{has_sum_refinements, sum_refinement, summand};
    /// #[summand(Named, Lettered)] pub struct A;
    /// #[summand(Named)] pub struct B;
    /// #[has_sum_refinements] #[repr(u8)] pub enum E { A(A), B(B) }
    /// #[sum_refinement(E => Name)] pub trait Named {}
    /// #[sum_refinement(E => Letter)] pub trait Lettered {}
    /// fn main() { let _: Name = Letter::from(A).widen(); }
    /// ```
    ///
    /// ```compile_fail
    /// use sum_refinements::prelude::*;
    /// use sum_refinements::{has_sum_refinements, sum_refinement, summand};
    /// #[summand(Named, Lettered)] pub struct A;
    /// #[summand(Named)] pub struct B;
    /// #[has_sum_refinements] #[repr(u8)] pub enum E { A(A), B(B) }
    /// #[sum_refinement(E => Name)] pub trait Named {}
    /// #[sum_refinement(E => Letter)] pub trait Lettered {}
    /// fn main() { let _: Letter = Name::from(B).widen(); }
    /// ```
    fn widen<W>(self) -> Self::As<W>
        where Self: Sized + Retype<W>, W: ?Sized + SumRefinement<Self::Sum, Of = W>,
              Self::Holds: Refines<Self::Sum, W>, Self::As<W>: Sized
    {
        unsafe { Retype::<W>::retype(self) }
    }

    /// The same form holding the whole sum. Unlike [`Form::widen`], this
    /// works for a form generic over what it holds.
    fn untyped(self) -> Self::As<Self::Sum>
        where Self: Sized + Retype<<Self as Form>::Sum>, Self::As<Self::Sum>: Sized
    {
        unsafe { Retype::<Self::Sum>::retype(self) }
    }

    /// The value's variant: a shared-header sum's or refinement's view, an
    /// enum of its variants, each the same form holding that payload.
    fn typed(self) -> <Self::Holds as Typed<Self>>::View
        where Self: Sized, Self::Holds: Typed<Self>
    {
        <Self::Holds as Typed<Self>>::view(self)
    }
}

/// Retyping a form to hold `W`, as narrowing, widening and the views do. The
/// owner implements it for each `W`, with whatever bounds it needs.
pub trait Retype<W: ?Sized + 'static>: Form {
    /// Whether a value whose tag is one of `W`'s, `tags`, really is a `W`:
    /// for an owner that checks more than the tag, such as a key read from
    /// disk being long enough for its type. Where `tags` is one tag, the
    /// value's is known without reading it.
    fn holds(&self, _tags: u64) -> bool {
        true
    }

    /// # Safety
    ///
    /// The value is a `W`: its tag is one of `W`'s, and [`Self::holds`].
    unsafe fn retype(self) -> Self::As<W> where Self: Sized, Self::As<W>: Sized;
}

/// A reference-type form's payload as summand `W`: `&'a W` to read, `&'a mut
/// W` to edit, so what a reference trait's methods return lives for `'a`. A
/// value form's payload is given by `&K` and `&mut K`, for its `&self` and
/// `&mut self` methods. The owner implements it for each summand.
pub trait Payload<'a, W: ?Sized>: Form {
    type Ref;

    /// # Safety
    ///
    /// The value's tag is `W`'s.
    unsafe fn into_payload(self) -> Self::Ref;
}

// `&K` and `&mut K` of a value form `K` are reference-type forms. Their
// Retype and Payload are left to K's owner: a blanket Payload here would
// match a reference to any summand, where reference traits are implemented,
// and a trait's blanket impl checking one would recurse.

impl<'a, K: ?Sized + Form + 'a> Form for &'a K {
    type Sum = K::Sum;
    type Holds = K::Holds;
    type As<W: ?Sized + 'static> = &'a K::As<W>;

    #[inline]
    fn tag(&self) -> u32 {
        K::tag(self)
    }
}

impl<'a, K: ?Sized + Form + 'a> Form for &'a mut K {
    type Sum = K::Sum;
    type Holds = K::Holds;
    type As<W: ?Sized + 'static> = &'a mut K::As<W>;

    #[inline]
    fn tag(&self) -> u32 {
        K::tag(self)
    }
}

/// The view [`Form::typed`] makes of form `K`: implemented by a shared-header
/// sum and each of its refinements.
pub trait Typed<K: Form> {
    type View;

    fn view(k: K) -> Self::View;
}

/// A refinement of `S` whose variants are all `W`'s.
pub trait Refines<S: ?Sized + Sum, W: ?Sized>: SumRefinement<S> {}

impl<S: ?Sized + Sum, R: ?Sized + SumRefinement<S>, W: ?Sized + SumRefinement<S>> Refines<S, W> for R
    where R::Tags: __private::Cmp<W::Tags, S>
{}

/// A refinement of `S` strictly below `W`, where its instance compares to
/// `W`'s as `O`: fewer variants, or a summand where `W` is a refinement of
/// the same, or the same refinement in a lesser instance. What a
/// shared-header sum's conversions go by - never to the same type, which
/// `From<T> for T` is.
pub trait Below<S: ?Sized + Sum, W: ?Sized, O = Same>: SumRefinement<S> {}

impl<S: ?Sized + Sum, R: ?Sized + SumRefinement<S>, W: ?Sized + SumRefinement<S>, O> Below<S, W, O> for R
    where (R::Kind, R::Tags): __private::Cmp<(W::Kind, W::Tags), S,
                                             Out: __private::Join<O, S, Out: __private::IsLess<S>>>
{}

/// How two things compare: the same, or the first less. An order the owner
/// gives a sum's instances, `#[order(..)]`, says which by its `Out`.
pub struct Same;
pub struct Less;

/// An enum of some of a sum's variants, laid out like the sum: a refinement,
/// or the sum itself. A sum value whose variant is one of these is a value
/// of this enum, in place. It's a value [`Form`], retyped to another such
/// enum by copying, or in place if that one is no bigger.
///
/// # Safety
///
/// `Self` and `Sum` have the same integer `repr`; each of `Self`'s variants
/// is one of `Sum`'s, with the same discriminant and field types; and its
/// [`SumRefinement`] has exactly those variants.
pub unsafe trait SubsetEnum: Sized + Form<Holds = Self> {}

/// A `match` on a sum's value whose cases are refinements or summands. The
/// first case the value is in is taken, binding it narrowed by `&`, or by
/// `&mut` with `sum_match!(mut ..)`. Without `_`, the cases must cover every
/// variant, checked at compile time; only `_` covers a variant without a
/// payload. Up to 16 cases.
///
/// ```
/// use sum_refinements::{has_sum_refinements, sum_match, summand};
/// #[summand] pub struct A(u32);
/// #[summand] pub struct B(u32);
/// #[has_sum_refinements] #[repr(u8)] pub enum E { A(A), B(B) }
/// fn f(e: E) -> u32 { sum_match!(e, A(a) => a.0, B(b) => b.0) }
/// fn main() { assert_eq!(f(E::B(B(2))), 2); }
/// ```
///
/// ```compile_fail
/// use sum_refinements::{has_sum_refinements, sum_match, summand};
/// #[summand] pub struct A(u32);
/// #[summand] pub struct B(u32);
/// #[has_sum_refinements] #[repr(u8)] pub enum E { A(A), B(B) }
/// fn f(e: E) -> u32 { sum_match!(e, A(a) => a.0) }
/// fn main() { f(E::A(A(1))); }
/// ```
#[macro_export]
macro_rules! sum_match {
    (mut $e:expr, $($cases:tt)+) => { $crate::sum_match!(@ narrow_mut, &mut $e, $($cases)+) };
    (@ $narrow:ident, $s:expr, $($($r:ident)::+ ($p:pat) => $body:expr),+ , _ => $default:expr $(,)?) => {{
        #[allow(unused_imports)]
        use $crate::Form as _;
        let s = $s;
        $(if let Some($p) = s.$narrow::<$($r)::+>() { $body } else)+ { $default }
    }};
    (@ $narrow:ident, $s:expr, $($($r:ident)::+ ($p:pat) => $body:expr),+ $(,)?) => {{
        #[allow(unused_imports)]
        use $crate::{Form as _, __private::Covered as _};
        let s = $s;
        s.__covered_by::<($($($r)::+,)+)>();
        $(if let Some($p) = s.$narrow::<$($r)::+>() { $body } else)+
        { unreachable!("a sum_match!'s cases cover every variant") }
    }};
    ($e:expr, $($cases:tt)+) => { $crate::sum_match!(@ narrow_ref, &$e, $($cases)+) };
}

/// Used by the generated code; not an interface.
#[doc(hidden)]
pub mod __private {
    use super::*;

    /// Whether @tag is one of @tags.
    #[inline(always)]
    pub fn has(tags: u64, tag: u32) -> bool {
        tags.checked_shr(tag).is_some_and(|t| t & 1 != 0)
    }

    /// [`Form::narrow`], to the type @tags are of, `W`.
    #[inline(always)]
    pub fn narrow<K: Retype<W>, W: ?Sized + 'static>(k: K, tags: u64) -> Result<K::As<W>, K>
        where K::As<W>: Sized
    {
        if has(tags, k.tag()) && k.holds(tags) { Ok(unsafe { k.retype() }) } else { Err(k) }
    }

    /// A [`SubsetEnum`]'s retype: `t` as `W`.
    ///
    /// # Safety
    ///
    /// `T` and `W` are enums of the same sum, and `t`'s variant is one of
    /// `W`'s. Both lay that variant out alike, within the smaller of the two;
    /// past that, the bigger one's bytes are padding.
    #[inline(always)]
    pub unsafe fn recast<T, W>(t: T) -> W {
        let t = ManuallyDrop::new(t);
        let mut w = MaybeUninit::<W>::uninit();
        unsafe {
            ptr::copy_nonoverlapping(ptr::from_ref(&*t).cast::<u8>(), w.as_mut_ptr().cast::<u8>(),
                                     size_of::<T>().min(size_of::<W>()));
            w.assume_init()
        }
    }

    /// [`recast`], in place: for a `W` no bigger than `T`, checked at
    /// compile time.
    ///
    /// # Safety
    ///
    /// As [`recast`]'s.
    #[inline(always)]
    pub unsafe fn recast_ref<T, W>(t: &T) -> &W {
        const { assert!(size_of::<W>() <= size_of::<T>() && align_of::<W>() <= align_of::<T>(),
                        "retyping a reference to a bigger enum") };
        unsafe { &*ptr::from_ref(t).cast::<W>() }
    }

    /// [`recast_ref`], mutably.
    ///
    /// # Safety
    ///
    /// As [`recast`]'s.
    #[inline(always)]
    pub unsafe fn recast_mut<T, W>(t: &mut T) -> &mut W {
        const { assert!(size_of::<W>() <= size_of::<T>() && align_of::<W>() <= align_of::<T>(),
                        "retyping a reference to a bigger enum") };
        unsafe { &mut *ptr::from_mut(t).cast::<W>() }
    }

    /// One variant's bit in [`SumRefinement::Tags`].
    pub struct Bit<const B: bool>;

    use super::{Less, Same};

    // Each of these is generic over the sum, `S`, the owner's type: so the
    // owner's crate could implement them, and coherence takes the impls here
    // as all there are. Without it, `Same: IsLess` might be added upstream,
    // and a conversion's impl From anything below a refinement would overlap
    // `From<T> for T`.

    /// `Self`'s bits against `B`'s, each no more: Same if they're all equal.
    // A refinement used where a narrower one is expected fails here, at its
    // first variant the narrower one hasn't: this is the error to make read
    // well.
    #[diagnostic::on_unimplemented(message = "a refinement with variants the refinement it's used as hasn't",
                                   label = "has a variant the refinement its bound names hasn't")]
    pub trait Cmp<B, S: ?Sized> {
        type Out;
    }

    impl<S: ?Sized> Cmp<Bit<false>, S> for Bit<false> { type Out = Same; }
    impl<S: ?Sized> Cmp<Bit<true>, S> for Bit<false> { type Out = Less; }
    impl<S: ?Sized> Cmp<Bit<true>, S> for Bit<true> { type Out = Same; }
    impl<S: ?Sized> Cmp<(), S> for () { type Out = Same; }

    impl<S: ?Sized, A: Cmp<B, S>, As: Cmp<Bs, S>, B, Bs> Cmp<(B, Bs), S> for (A, As)
        where A::Out: Join<As::Out, S>
    {
        type Out = <A::Out as Join<As::Out, S>>::Out;
    }

    /// Two [`Cmp`]s together: Same only if both are.
    pub trait Join<B, S: ?Sized> {
        type Out;
    }

    impl<S: ?Sized, B> Join<B, S> for Same { type Out = B; }
    impl<S: ?Sized, B> Join<B, S> for Less { type Out = Less; }

    #[diagnostic::on_unimplemented(message = "a conversion to the type it's from",
                                   label = "the same refinement: `From<T> for T` is that conversion")]
    pub trait IsLess<S: ?Sized> {}

    impl<S: ?Sized> IsLess<S> for Less {}

    /// A probe's `IS` where the summand doesn't implement the trait. Where
    /// it does, the probe's inherent `IS` is found first.
    pub trait NotImpl {
        const IS: bool = false;
    }

    /// `sum_match!`'s cases, as a tuple: the variants they cover.
    pub trait Cases<S: Sum> {
        const TAGS: u64;
    }

    macro_rules! cases {
        () => {};
        ($r:ident $($rest:ident)*) => {
            impl<S: Sum, $r: SumRefinement<S> $(, $rest: SumRefinement<S>)*> Cases<S> for ($r, $($rest,)*) {
                const TAGS: u64 = $r::TAGS $(| $rest::TAGS)*;
            }
            cases!($($rest)*);
        };
    }
    cases!(A B C D E F G H I J K L M N O P);

    /// `sum_match!` without `_`: its cases, `L`, cover every variant. A
    /// method, so the value is auto-derefed to the sum.
    pub trait Covered: Sum + Sized + SumRefinement<Self> {
        fn __covered_by<L: Cases<Self>>(&self) {
            const { assert!(L::TAGS == <Self as SumRefinement<Self>>::TAGS,
                            "a sum_match! without _ whose cases miss a variant") };
        }
    }

    impl<S: SumRefinement<S> + Sum> Covered for S {}
}
