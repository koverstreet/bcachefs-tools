// SPDX-License-Identifier: MIT OR Apache-2.0

//! Shapes, generic over a state as a filesystem's values are: read from disk,
//! validated, or whole. The sums and their summands are in a module of their
//! own, the sums written by full path, so a refinement's module imports only
//! what it uses; a subtrait's refinement has its supertrait's methods, whose
//! signatures name a type the subtrait's module never imports.

use core::marker::PhantomData;
use holed::{HasHole, Holed};
use round::{IsRound, Radius, Round};
use shapes::{Circle, InPlaceShape, Ring, Shape, Square};
use sum_refinements::prelude::*;
use sum_refinements::{sum_match, sum_refinement, SumRefinement};

pub trait State: 'static {}
pub trait InPlace: State {}

pub struct Unvalidated;
pub struct Validated;
pub struct Whole;

impl State for Unvalidated {}
impl InPlace for Unvalidated {}
impl State for Validated {}
impl InPlace for Validated {}
impl State for Whole {}

mod shapes {
    use super::{State, Validated, Whole};
    use core::marker::PhantomData;
    use sum_refinements::{has_sum_refinements, summand};

    #[summand(IsRound, RadiusOf)]
    pub struct Circle<S: State = Validated> { pub r: u32, pub _s: PhantomData<S> }
    #[summand(Polygonal, HasSide)]
    pub struct Square<S: State = Validated> { pub side: u32, pub _s: PhantomData<S> }
    // a default of its own: a summand is named by its type in any instance
    #[summand(IsRound, HasHole, RadiusOf)]
    pub struct Ring<S: State = Whole> { pub r: u32, pub inner: u32, pub _s: PhantomData<S> }

    #[has_sum_refinements]
    #[repr(u8)]
    pub enum Shape<S: crate::State = crate::Validated> {
        Circle(crate::shapes::Circle<S>),
        Square(crate::shapes::Square<S>),
        Ring(crate::shapes::Ring<S>),
        Empty,
    }

    // some of the same summands, over the in-place states only
    #[has_sum_refinements]
    #[repr(u8)]
    pub enum InPlaceShape<S: crate::InPlace = crate::Validated> {
        Circle(crate::shapes::Circle<S>),
        Square(crate::shapes::Square<S>),
    }
}

mod round {
    use crate::shapes::{Circle, Ring};
    use sum_refinements::sum_refinement;

    #[derive(Debug, PartialEq)]
    pub struct Radius(pub u32);

    #[sum_refinement(crate::shapes::Shape => Round)]
    pub trait IsRound {
        fn radius(&self) -> Radius;
        fn radius_mut(&mut self) -> &mut u32;
        fn scaled(&self, by: u32) -> u32;
    }

    impl<S: crate::State> IsRound for Circle<S> {
        fn radius(&self) -> Radius { Radius(self.r) }
        fn radius_mut(&mut self) -> &mut u32 { &mut self.r }
        fn scaled(&self, by: u32) -> u32 { self.r * by }
    }

    impl<S: crate::State> IsRound for Ring<S> {
        fn radius(&self) -> Radius { Radius(self.r) }
        fn radius_mut(&mut self) -> &mut u32 { &mut self.r }
        fn scaled(&self, by: u32) -> u32 { (self.r - self.inner) * by }
    }
}

mod holed {
    use crate::shapes::{Ring, Shape};
    use sum_refinements::sum_refinement;

    // the sum imported: its macro comes with it. The supertrait by its
    // path, nothing of its module imported
    #[sum_refinement(Shape => Holed)]
    pub trait HasHole: crate::round::IsRound {
        fn hole(&self) -> u32;
    }

    impl<S: crate::State> HasHole for Ring<S> {
        fn hole(&self) -> u32 { self.inner }
    }
}

// a trait with a const of its own: the enum, and no impl of the trait
#[sum_refinement(Shape => Polygon)]
pub trait Polygonal {
    const SIDES: u32;
}

impl<S: State> Polygonal for Square<S> {
    const SIDES: u32 = 4;
}

// a refinement of the in-place sum, its impls bounded as the sum is
#[sum_refinement(InPlaceShape => Sided)]
pub trait HasSide {
    fn side(&self) -> u32;
}

impl<S: InPlace> HasSide for Square<S> {
    fn side(&self) -> u32 { self.side }
}

// a reference trait: on a reference to the summand, its methods taking it by
// value - reached through a reference to an enum, a form by the enum's
#[sum_refinement(Shape => Radiused)]
pub trait RadiusOf<'a> {
    fn radius_of(self) -> &'a u32;
}

impl<'a, S: State> RadiusOf<'a> for &'a Circle<S> {
    fn radius_of(self) -> &'a u32 { &self.r }
}

impl<'a, S: State> RadiusOf<'a> for &'a Ring<S> {
    fn radius_of(self) -> &'a u32 { &self.r }
}

fn circle<S: State>(r: u32) -> Shape<S> {
    Shape::Circle(Circle { r, _s: PhantomData })
}

fn square<S: State>(side: u32) -> Shape<S> {
    Shape::Square(Square { side, _s: PhantomData })
}

fn ring<S: State>(r: u32, inner: u32) -> Shape<S> {
    Shape::Ring(Ring { r, inner, _s: PhantomData })
}

#[test]
fn membership_is_the_summands() {
    fn round<S: State>() -> u64 { <Round as SumRefinement<Shape<S>>>::TAGS }
    assert_eq!((round::<Unvalidated>(), round::<Validated>(), round::<Whole>()), (0b101, 0b101, 0b101));
    assert_eq!(<Holed as SumRefinement<Shape>>::TAGS, 0b100);
    assert_eq!(<Polygon as SumRefinement<Shape>>::TAGS, 0b010);
    assert_eq!(<Circle as SumRefinement<Shape>>::TAGS, 0b001);
    assert_eq!(<Sided as SumRefinement<InPlaceShape<Unvalidated>>>::TAGS, 0b10);
    // only the variants it has: as big as they need
    assert_eq!((size_of::<Polygon>(), size_of::<Shape>()), (8, 12));
}

#[test]
fn narrowing() {
    assert!(circle::<Unvalidated>(1).narrow::<Round>().is_ok());
    assert!(square::<Validated>(1).narrow::<Round>().is_err());
    assert!(Shape::<Whole>::Empty.narrow::<Round>().is_err());
    assert!(circle::<Validated>(1).narrow_ref::<Holed>().is_none());
}

// generic over the state, with no bounds of its own
fn radius<S: State>(s: &Shape<S>) -> Option<Radius> {
    s.narrow_ref::<Round>().map(|r| r.radius())
}

fn grow<S: State>(s: &mut Shape<S>) {
    if let Some(r) = s.narrow_mut::<Round>() {
        *r.radius_mut() += 1;
    }
}

#[test]
fn dispatch_reaches_the_summand() {
    assert_eq!(radius(&circle::<Unvalidated>(2)), Some(Radius(2)));
    assert_eq!(radius(&ring::<Validated>(3, 1)), Some(Radius(3)));
    assert_eq!(radius(&square::<Whole>(1)), None);
    assert_eq!(radius(&Shape::<Unvalidated>::Empty), None);

    let mut s = ring::<Whole>(3, 1);
    grow(&mut s);
    assert_eq!(radius(&s), Some(Radius(4)));
    assert_eq!(s.narrow_ref::<Round>().unwrap().scaled(2), 6);

    // a reference trait, through a reference to the enum
    let r: Radiused<Validated> = ring(5, 1).narrow::<Radiused>().ok().unwrap();
    assert_eq!(*(&r).radius_of(), 5);
}

#[test]
fn a_subtrait_refinement_has_its_supertraits() {
    let h: Holed<Unvalidated> = ring(3, 1).narrow::<Holed>().ok().unwrap();
    assert_eq!(h.hole(), 1);
    assert_eq!(h.radius(), Radius(3));
}

#[test]
fn a_refinement_is_written_in_place() {
    // any value of the enum is the refinement's
    let mut s = ring::<Validated>(3, 1);
    *s.narrow_mut::<Round>().unwrap() = Round::Circle(Circle { r: 9, _s: PhantomData });
    assert!(matches!(s, Shape::Circle(Circle { r: 9, .. })));
}

#[test]
fn a_summand_is_a_refinement() {
    let mut s = ring::<Unvalidated>(3, 1);
    // Ring is Ring<Whole>: it names the value's instance
    let r: &Ring<Unvalidated> = s.narrow_ref::<Ring>().unwrap();
    assert_eq!(r.inner, 1);
    assert!(s.narrow_ref::<Square>().is_none());
    s.narrow_mut::<Ring>().unwrap().inner = 2;
    let r: Ring<Unvalidated> = s.narrow::<Ring>().ok().unwrap();
    assert_eq!(r.inner, 2);

    // and the sum, of every variant
    assert!(circle::<Whole>(1).narrow::<Shape>().is_ok());
}

#[test]
fn a_refinement_without_an_impl() {
    let p: Polygon = square(2).narrow::<Polygon>().ok().unwrap();
    let Polygon::Square(sq) = p;
    assert_eq!(sq.side * <Square as Polygonal>::SIDES, 8);
}

fn describe<S: State>(s: &Shape<S>) -> u32 {
    sum_match!(*s,
        Holed(h) => h.hole(),
        Round(r) => r.radius().0,
        Square(sq) => sq.side,
        _ => 0)
}

#[test]
fn match_takes_summands_and_refinements() {
    assert_eq!(describe(&ring::<Whole>(3, 1)), 1);
    assert_eq!(describe(&circle::<Validated>(2)), 2);
    assert_eq!(describe(&square::<Unvalidated>(3)), 3);
    assert_eq!(describe(&Shape::<Validated>::Empty), 0);

    let mut s = square::<Validated>(3);
    sum_match!(mut s,
        Square(sq) => sq.side = 4,
        _ => ());
    assert_eq!(describe(&s), 4);
}

#[test]
fn match_without_wildcard_covers_every_variant() {
    fn side<S: InPlace>(s: InPlaceShape<S>) -> u32 {
        sum_match!(s,
            Circle(_) => 0,
            Sided(sq) => sq.side())
    }
    assert_eq!(side(InPlaceShape::<Unvalidated>::Circle(Circle { r: 1, _s: PhantomData })), 0);
    assert_eq!(side(InPlaceShape::<Validated>::Square(Square { side: 3, _s: PhantomData })), 3);
}
