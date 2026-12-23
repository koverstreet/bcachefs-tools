// SPDX-License-Identifier: GPL-2.0

//! bcachefs-data-structures' heap, over our Vec.

pub use bcachefs_data_structures::heap::{Heap, Order, PeekMut, Stack};
use crate::data_structures::array_vec::LenUint;
use crate::util::alloc::{Alloc, AllocError, Vec};

impl<T, A: Alloc, L: LenUint> Stack for Vec<T, A, L> {
    type Elem = T;
    type Error = AllocError;

    fn as_slice(&self) -> &[T] {
        self
    }

    fn as_mut_slice(&mut self) -> &mut [T] {
        self
    }

    fn push_within_capacity(&mut self, t: T) -> Result<(), T> {
        Vec::push_within_capacity(self, t).map_err(|e| e.0)
    }

    fn pop(&mut self) -> Option<T> {
        Vec::pop(self)
    }

    fn reserve(&mut self, additional: usize) -> Result<(), AllocError> {
        Vec::reserve(self, additional)
    }
}
