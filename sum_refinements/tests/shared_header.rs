// SPDX-License-Identifier: MIT OR Apache-2.0

//! A sum whose values its owner holds in types of its own, the tag in a
//! header the variants share - as a filesystem's keys are: a key, owned, or
//! read or edited in place, in a state. Its variants are an x-macro's rows.

use core::marker::PhantomData;
use measured::{HasSize, Measured, MeasuredTyped};
use named::{HasName, Named, Rename};
use resizable::{Resizable, Resize};
use sum_refinements::{summand, Form, Payload, Retype, SumRefinement};

pub trait State: 'static {}
pub struct Unvalidated;
pub struct Validated;
impl State for Unvalidated {}
impl State for Validated {}

#[summand(HasSize, Resize)]
pub struct Extent<S: State = Validated> { size: u32, _s: PhantomData<S> }
#[summand]
pub struct Inode<S: State = Validated> { _s: PhantomData<S> }
#[summand(HasSize, HasName, Rename)]
pub struct Dirent<S: State = Validated> { name: &'static str, _s: PhantomData<S> }

/// Any key's value, in state S.
pub struct AnyVal<S: State = Validated>(PhantomData<S>);

/// A refinement's type: a value of its keys, in state S.
macro_rules! refinement {
    ($vis:vis $name:ident: $tr:path) => {
        $vis struct $name<S: crate::State = crate::Validated>(::core::marker::PhantomData<S>);
    };
}
pub(crate) use refinement;

macro_rules! key_types {
    ($($cb:ident)::+ [$($pre:tt)*]) => {
        $($cb)::+ ! { [$($pre)*]
            (extent, 0, crate::Extent, [data]),
            (inode, 1, crate::Inode, []),
            (dirent, 3, crate::Dirent, []),
        }
    };
}

key_types!(sum_refinements::shared_header_sum
    [#[hook(crate::refinement)] #[payload(T<S>)] #[open(unknown)]
     #[forms(crate::Key<_, S>, for<'a> crate::KeyRef<'a, _, S>, for<'a> crate::KeyMut<'a, _, S>,
             for<'a> &'a crate::Key<_, S> => crate::KeyRef<'a, _, S>)]
     pub AnyVal<S: crate::State = crate::Validated>]);

/// A key as stored - the owner's business: here the tag is the enum's.
pub enum Stored<S: State> {
    Extent(Extent<S>),
    Inode(Inode<S>),
    Dirent(Dirent<S>),
    Other(u32),
}

impl<S: State> Stored<S> {
    fn tag(&self) -> u32 {
        match self {
            Stored::Extent(_) => 0,
            Stored::Inode(_)  => 1,
            Stored::Dirent(_) => 3,
            Stored::Other(t)  => *t,
        }
    }
}

/// A payload, as the owner finds it where it stores it: the owner's bound on
/// what its forms read.
pub trait Held<S: State> {
    fn get(s: &Stored<S>) -> Option<&Self>;
    fn get_mut(s: &mut Stored<S>) -> Option<&mut Self>;
}

macro_rules! payload {
    ($($v:ident),*) => { $(
        impl<S: State> Held<S> for $v<S> {
            fn get(s: &Stored<S>) -> Option<&Self> {
                match s { Stored::$v(x) => Some(x), _ => None }
            }

            fn get_mut(s: &mut Stored<S>) -> Option<&mut Self> {
                match s { Stored::$v(x) => Some(x), _ => None }
            }
        }
    )* };
}
payload!(Extent, Inode, Dirent);

// The forms: a key, owned, to read, and to edit - its value read as V, a
// refinement's or a summand's, which nothing in their definitions bounds: any
// form holds any W.

pub struct Key<V: ?Sized, S: State = Validated> { stored: Stored<S>, _v: PhantomData<V> }

pub struct KeyRef<'a, V: ?Sized, S: State = Validated> { stored: &'a Stored<S>, _v: PhantomData<V> }

pub struct KeyMut<'a, V: ?Sized, S: State = Validated> { stored: &'a mut Stored<S>, _v: PhantomData<V> }

macro_rules! form {
    ($form:ident $(<$l:lifetime>)?) => {
        impl<$($l,)? V: ?Sized + 'static, S: State> Form for $form<$($l,)? V, S> {
            type Sum = AnyVal<S>;
            type Holds = V;
            type As<W: ?Sized + 'static> = $form<$($l,)? W, S>;

            fn tag(&self) -> u32 {
                self.stored.tag()
            }
        }

        impl<$($l,)? V: ?Sized + 'static, W: ?Sized + 'static, S: State> Retype<W> for $form<$($l,)? V, S> {
            unsafe fn retype(self) -> $form<$($l,)? W, S> {
                $form { stored: self.stored, _v: PhantomData }
            }
        }
    };
}
form!(Key);
form!(KeyRef<'a>);
form!(KeyMut<'a>);

// Each form's payload, @r, as @get reaches it from the stored key: a
// reference trait's methods take the form by value, giving its lifetime, and
// the others' by reference - a reference to a key is a form by the key's
macro_rules! payload_of {
    ($($form:ty => $r:ty, |$k:ident| $get:expr;)*) => { $(
        impl<'a, V: ?Sized + 'static, W: Held<S> + 'a, S: State> Payload<'a, W> for $form {
            type Ref = $r;

            unsafe fn into_payload(self) -> $r {
                let $k = self;
                $get.expect("a key of its payload's tag")
            }
        }
    )* };
}
payload_of! {
    &'a Key<V, S>             => &'a W,     |k| W::get(&k.stored);
    &'a mut Key<V, S>         => &'a mut W, |k| W::get_mut(&mut k.stored);
    KeyRef<'a, V, S>          => &'a W,     |k| W::get(k.stored);
    KeyMut<'a, V, S>          => &'a mut W, |k| W::get_mut(k.stored);
    &'a KeyRef<'_, V, S>      => &'a W,     |k| W::get(k.stored);
    &'a KeyMut<'_, V, S>      => &'a W,     |k| W::get(k.stored);
    &'a mut KeyMut<'_, V, S>  => &'a mut W, |k| W::get_mut(k.stored);
}

impl<S: State> Key<AnyVal<S>, S> {
    fn new(stored: Stored<S>) -> Self {
        Key { stored, _v: PhantomData }
    }
}

impl<'a, V: ?Sized, S: State> From<&'a Key<V, S>> for KeyRef<'a, V, S> {
    fn from(k: &'a Key<V, S>) -> Self {
        KeyRef { stored: &k.stored, _v: PhantomData }
    }
}

impl<V: ?Sized, S: State> Key<V, S> {
    fn as_ref(&self) -> KeyRef<'_, V, S> {
        self.into()
    }

    fn as_mut(&mut self) -> KeyMut<'_, V, S> {
        KeyMut { stored: &mut self.stored, _v: PhantomData }
    }
}

mod measured {
    use crate::{Dirent, Extent, State};
    use core::marker::PhantomData;
    use sum_refinements::sum_refinement;

    /// A size in a state: a signature naming the sum's parameter.
    pub struct Size<S>(pub u32, PhantomData<S>);

    #[sum_refinement(crate::AnyVal => Measured)]
    pub trait HasSize<S: crate::State> {
        fn size(&self) -> Size<S>;
    }

    impl<S: State> HasSize<S> for Extent<S> {
        fn size(&self) -> Size<S> { Size(self.size, PhantomData) }
    }

    impl<S: State> HasSize<S> for Dirent<S> {
        fn size(&self) -> Size<S> { Size(self.name.len() as u32, PhantomData) }
    }
}

mod named {
    use crate::{AnyVal, Dirent, State};
    use sum_refinements::sum_refinement;

    // a reference trait: implemented on a reference to the summand, its
    // methods taking it by value - what one returns lives as long as it
    #[sum_refinement(AnyVal => Named)]
    pub trait HasName<'a> {
        fn name(self) -> &'a str;
    }

    impl<'a, S: State> HasName<'a> for &'a Dirent<S> {
        fn name(self) -> &'a str { self.name }
    }

    // and to edit, on &mut - of the same refinement, without a type of its
    // own
    #[sum_refinement(AnyVal)]
    pub trait Rename<'a> {
        fn rename(self, to: &'static str);
    }

    impl<'a, S: State> Rename<'a> for &'a mut Dirent<S> {
        fn rename(self, to: &'static str) { self.name = to }
    }
}

mod resizable {
    use crate::{AnyVal, Extent, State};
    use sum_refinements::sum_refinement;

    // an edit trait: only forms that edit have it
    #[sum_refinement(AnyVal => Resizable)]
    pub trait Resize<S: crate::State>: crate::measured::HasSize<S> {
        fn set_size(&mut self, n: u32);
    }

    impl<S: State> Resize<S> for Extent<S> {
        fn set_size(&mut self, n: u32) { self.size = n }
    }
}

fn extent<S: State>(size: u32) -> Key<AnyVal<S>, S> {
    Key::new(Stored::Extent(Extent { size, _s: PhantomData }))
}

fn dirent<S: State>(name: &'static str) -> Key<AnyVal<S>, S> {
    Key::new(Stored::Dirent(Dirent { name, _s: PhantomData }))
}

#[test]
fn membership_is_the_summands() {
    assert_eq!(<Measured as SumRefinement<AnyVal>>::TAGS, 0b1001);
    assert_eq!(<Resizable as SumRefinement<AnyVal>>::TAGS, 0b0001);
    assert_eq!(<Inode as SumRefinement<AnyVal>>::TAGS, 0b0010);
    assert_eq!(<AnyVal as SumRefinement<AnyVal>>::TAGS, 0b1011);
}

// generic over the state, with no bounds of its own
fn size<S: State>(k: KeyRef<'_, Measured<S>, S>) -> u32 {
    k.size().0
}

#[test]
fn dispatch_through_every_form() {
    // Measured, named without its parameter, is the key's: Measured<Unvalidated>
    let mut k = dirent::<Unvalidated>("four").narrow::<Measured>().ok().unwrap();
    assert_eq!(k.size().0, 4);
    assert_eq!(size(k.as_ref()), 4);
    assert_eq!(k.as_mut().size().0, 4);
}

#[test]
fn editing_through_the_forms_that_edit() {
    let mut k = extent::<Validated>(2).narrow::<Resizable>().ok().unwrap();
    k.as_mut().set_size(3);
    assert_eq!(k.as_ref().size().0, 3);
    k.set_size(5);
    assert_eq!(size(k.widen::<Measured>().as_ref()), 5);
}

#[test]
fn narrowing_by_the_tag() {
    assert!(extent::<Validated>(1).narrow::<Measured>().is_ok());
    assert!(dirent::<Validated>("x").narrow::<Resizable>().is_err());
    assert!(Key::new(Stored::<Validated>::Inode(Inode { _s: PhantomData })).narrow::<Measured>().is_err());
    assert!(Key::new(Stored::<Validated>::Other(7)).narrow::<Measured>().is_err());
}

#[test]
fn views_over_a_form() {
    match extent::<Validated>(3).typed() {
        AnyValTyped::extent(e) => assert_eq!(e.size().0, 3),
        _ => panic!("an extent's view isn't its variant"),
    }
    assert!(matches!(Key::new(Stored::<Validated>::Other(7)).typed(), AnyValTyped::unknown(_)));

    // a refinement's: its variants only
    let k = dirent::<Validated>("ab").narrow::<Measured>().ok().unwrap();
    let n = match k.as_ref().typed() {
        MeasuredTyped::extent(e) => e.size().0,
        MeasuredTyped::dirent(d) => d.size().0,
    };
    assert_eq!(n, 2);
}

// what it returns outlives the form it's called on
fn name_of<'a, S: State>(k: KeyRef<'a, Named<S>, S>) -> &'a str {
    k.name()
}

#[test]
fn reference_traits_by_value() {
    let mut k = dirent::<Validated>("ab").narrow::<Named>().ok().unwrap();
    assert_eq!(name_of(k.as_ref()), "ab");
    k.as_mut().rename("cd");
    assert_eq!(k.as_ref().name(), "cd");

    // and on a reference to the key, a form by the key's
    (&mut k).rename("ef");
    assert_eq!((&k).name(), "ef");
    assert!(k.is::<Dirent>());
}

#[test]
fn widening_by_from() {
    // a summand to its refinements, a subtrait's refinement to its
    // supertrait's, and any of them to the sum
    let k: Key<Extent> = extent(1).narrow::<Extent>().ok().unwrap();
    let k: Key<Resizable> = k.into();
    let k: Key<Measured> = k.into();
    assert_eq!(k.size().0, 1);
    let k: Key<AnyVal> = k.into();
    assert!(k.narrow::<Resizable>().is_ok());

    let mut d = dirent::<Validated>("ab").narrow::<Dirent>().ok().unwrap();
    let r: KeyRef<'_, Measured> = d.as_ref().into();
    assert_eq!(r.size().0, 2);
    let m: KeyMut<'_, AnyVal> = d.as_mut().into();
    assert!(matches!(m.typed(), AnyValTyped::dirent(_)));

    // and between forms, as the owner converts them
    let r: KeyRef<'_, Measured> = (&d).into();
    assert_eq!(r.size().0, 2);
}

#[test]
fn widening_by_refines() {
    let k: Key<Extent> = extent(1).narrow::<Extent>().ok().unwrap();
    let k: Key<Resizable> = k.widen();
    let k: Key<Measured> = k.widen();
    assert_eq!(k.size().0, 1);
}
