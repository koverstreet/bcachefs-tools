// SPDX-License-Identifier: GPL-2.0

//! A heap: each element is before its children by an Order, and the first is
//! at index 0. Its storage is a Stack - our Vec, or std's. push() grows
//! it; push_within_capacity() doesn't, for a heap pushed to where allocating
//! isn't allowed, which reserves ahead.
//!
//! An Order is told each element's index as it moves, by placed(): a heap
//! whose elements track their own index - a timer base's - can remove or
//! resift one from the middle. A removed element isn't placed again: its
//! index is the remover's to clear.

use core::ops::{Deref, DerefMut};
use pin_init::Zeroable;

pub trait Order<T> {
    fn before(&mut self, a: &T, b: &T) -> bool;

    fn placed(&mut self, _t: &T, _i: usize) {}
}

impl<T, F: FnMut(&T, &T) -> bool> Order<T> for F {
    fn before(&mut self, a: &T, b: &T) -> bool {
        self(a, b)
    }
}

pub trait Stack {
    type Elem;
    type Error;

    fn as_slice(&self) -> &[Self::Elem];
    fn as_mut_slice(&mut self) -> &mut [Self::Elem];
    fn push_within_capacity(&mut self, t: Self::Elem) -> Result<(), Self::Elem>;
    fn pop(&mut self) -> Option<Self::Elem>;
    fn reserve(&mut self, additional: usize) -> Result<(), Self::Error>;
}

#[cfg(not(kernel))]
impl<T> Stack for std::vec::Vec<T> {
    type Elem = T;
    type Error = core::convert::Infallible;

    fn as_slice(&self) -> &[T] {
        self
    }

    fn as_mut_slice(&mut self) -> &mut [T] {
        self
    }

    fn push_within_capacity(&mut self, t: T) -> Result<(), T> {
        if self.len() == self.capacity() {
            return Err(t);
        }
        std::vec::Vec::push(self, t);
        Ok(())
    }

    fn pop(&mut self) -> Option<T> {
        std::vec::Vec::pop(self)
    }

    fn reserve(&mut self, additional: usize) -> Result<(), Self::Error> {
        std::vec::Vec::reserve(self, additional);
        Ok(())
    }
}

pub(crate) fn sift_down<T>(v: &mut [T], mut i: usize, order: &mut impl Order<T>) {
    loop {
        let (l, r) = (2 * i + 1, 2 * i + 2);
        let mut first = i;
        if l < v.len() && order.before(&v[l], &v[first]) {
            first = l;
        }
        if r < v.len() && order.before(&v[r], &v[first]) {
            first = r;
        }
        if first == i {
            return;
        }
        v.swap(i, first);
        order.placed(&v[i], i);
        order.placed(&v[first], first);
        i = first;
    }
}

fn sift_up<T>(v: &mut [T], mut i: usize, order: &mut impl Order<T>) {
    while i > 0 && order.before(&v[i], &v[(i - 1) / 2]) {
        let parent = (i - 1) / 2;
        v.swap(i, parent);
        order.placed(&v[i], i);
        order.placed(&v[parent], parent);
        i = parent;
    }
}

#[derive(Zeroable)]
pub struct Heap<S: Stack, O: Order<S::Elem>> {
    v:     S,
    order: O,
}

impl<S: Stack + Default, O: Order<S::Elem> + Default> Default for Heap<S, O> {
    fn default() -> Self {
        Heap::new(S::default(), O::default())
    }
}

impl<S: Stack, O: Order<S::Elem>> Heap<S, O> {
    pub fn new(v: S, mut order: O) -> Self {
        for (i, t) in v.as_slice().iter().enumerate() {
            order.placed(t, i);
        }
        let mut heap = Heap { v, order };
        for i in (0..heap.len() / 2).rev() {
            heap.sift_down(i);
        }
        heap
    }

    pub fn len(&self) -> usize {
        self.v.as_slice().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn peek(&self) -> Option<&S::Elem> {
        self.v.as_slice().first()
    }

    pub fn as_slice(&self) -> &[S::Elem] {
        self.v.as_slice()
    }

    /// The first, to change in place: it's sifted back down when the PeekMut
    /// drops.
    pub fn peek_mut(&mut self) -> Option<PeekMut<'_, S, O>> {
        (!self.is_empty()).then(|| PeekMut { heap: Some(self) })
    }

    pub fn reserve(&mut self, additional: usize) -> Result<(), S::Error> {
        self.v.reserve(additional)
    }

    pub fn push(&mut self, t: S::Elem) -> Result<(), S::Error> {
        self.reserve(1)?;
        let Ok(()) = self.push_within_capacity(t) else { unreachable!("no room after reserve(1)") };
        Ok(())
    }

    pub fn push_within_capacity(&mut self, t: S::Elem) -> Result<(), S::Elem> {
        self.v.push_within_capacity(t)?;
        let i = self.len() - 1;
        self.order.placed(&self.v.as_slice()[i], i);
        sift_up(self.v.as_mut_slice(), i, &mut self.order);
        Ok(())
    }

    pub fn pop(&mut self) -> Option<S::Elem> {
        self.remove(0)
    }

    pub fn remove(&mut self, i: usize) -> Option<S::Elem> {
        let last = self.len().checked_sub(1)?;
        if i > last {
            return None;
        }
        self.v.as_mut_slice().swap(i, last);
        let t = self.v.pop();
        if i < last {
            self.order.placed(&self.v.as_slice()[i], i);
            self.resift(i);
        }
        t
    }

    pub fn resift(&mut self, i: usize) {
        self.sift_down(i);
        sift_up(self.v.as_mut_slice(), i, &mut self.order);
    }

    fn sift_down(&mut self, i: usize) {
        sift_down(self.v.as_mut_slice(), i, &mut self.order);
    }
}

pub struct PeekMut<'a, S: Stack, O: Order<S::Elem>> {
    /* None once popped: nothing left to sift */
    heap: Option<&'a mut Heap<S, O>>,
}

impl<S: Stack, O: Order<S::Elem>> PeekMut<'_, S, O> {
    pub fn pop(mut this: Self) -> S::Elem {
        let heap = this.heap.take().expect("a PeekMut's heap");
        heap.pop().expect("a PeekMut's heap is not empty")
    }

    fn heap(&self) -> &Heap<S, O> {
        self.heap.as_deref().expect("a PeekMut's heap")
    }
}

impl<S: Stack, O: Order<S::Elem>> Deref for PeekMut<'_, S, O> {
    type Target = S::Elem;

    fn deref(&self) -> &S::Elem {
        &self.heap().v.as_slice()[0]
    }
}

impl<S: Stack, O: Order<S::Elem>> DerefMut for PeekMut<'_, S, O> {
    fn deref_mut(&mut self) -> &mut S::Elem {
        &mut self.heap.as_deref_mut().expect("a PeekMut's heap").v.as_mut_slice()[0]
    }
}

impl<S: Stack, O: Order<S::Elem>> Drop for PeekMut<'_, S, O> {
    fn drop(&mut self) {
        if let Some(heap) = self.heap.take() {
            heap.sift_down(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Heap, PeekMut};

    #[test]
    fn heap_pops_in_order() {
        let mut s: u64 = 1;
        for n in 0..200 {
            let mut v = Vec::new();
            for _ in 0..n {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                v.push((s >> 40) as u32 % 50);
            }
            let mut want = v.clone();
            let mut heap = Heap::new(v, |l: &u32, r: &u32| l < r);

            if let Some(mut min) = heap.peek_mut() {
                let i = want.iter().position(|&x| x == *min).unwrap();
                *min += 25;
                want[i] = *min;
            }
            if heap.len() > 3 {
                let x = heap.remove(3).unwrap();
                want.remove(want.iter().position(|&y| y == x).unwrap());
            }
            let Ok(()) = heap.push(7);
            want.push(7);
            want.sort();

            let mut got = Vec::new();
            while let Some(min) = heap.peek_mut() {
                got.push(PeekMut::pop(min));
            }
            assert_eq!(got, want, "n = {n}");
        }
    }
}
