// SPDX-License-Identifier: GPL-2.0
//! data_structures/enum_array.rs's ArrayEnum: `#[derive(ArrayEnum)]` for a
//! fieldless enum, and #[stable_enum]'s, given #[nr]. A variant's slot is its
//! value - an EnumArray is laid out by value, as an array of them is on disk
//! or over an ioctl - so the values are 0..n, in order: an enum's that aren't
//! has no ArrayEnum.

use proc_macro2::{Ident, TokenStream};
use quote::quote;
use syn::{Data, DeriveInput, Error, Fields};

use crate::cstruct::int_of;

pub(crate) fn derive(input: DeriveInput) -> syn::Result<TokenStream> {
    let name = &input.ident;
    let Data::Enum(e) = &input.data else {
        return Err(Error::new_spanned(&input, "for an enum"));
    };
    if let Some(v) = e.variants.iter().find(|v| !matches!(v.fields, Fields::Unit)) {
        return Err(Error::new_spanned(v, format!("{name}::{}: a variant with fields", v.ident)));
    }
    let values = e.variants.iter().map(|v| v.discriminant.as_ref().map(|(_, x)| x));
    if let Some(i) = first_not_its_slot(values) {
        let v = &e.variants[i];
        return Err(Error::new_spanned(v, format!("{name}::{}: an ArrayEnum's values are 0..n, in order", v.ident)));
    }
    let variants: Vec<&Ident> = e.variants.iter().map(|v| &v.ident).collect();
    Ok(impl_for(name, &variants, false))
}

/// The first of @values - each written, or counted on from the last - that
/// isn't its place.
pub(crate) fn first_not_its_slot<'a>(values: impl Iterator<Item = Option<&'a syn::Expr>>) -> Option<usize> {
    values.enumerate().position(|(i, x)| x.is_some_and(|x| int_of(x) != Some(i as u64)))
}

/// ArrayEnum for @name, of @variants: an @open enum's has values with no
/// variant, and no slot.
pub(crate) fn impl_for(name: &Ident, variants: &[&Ident], open: bool) -> TokenStream {
    let nr = variants.len();
    let slot = if open {
        quote!(let i = self.0 as usize; (i < #nr).then_some(i))
    } else {
        quote!(Some(self as usize))
    };
    quote! {
        impl crate::data_structures::enum_array::ArrayEnum for #name {
            type Array<T> = [T; #nr];
            const ALL: &'static [Self] = &[#(Self::#variants),*];

            #[inline]
            fn slot(self) -> Option<usize> { #slot }

            fn array_from_fn<T>(f: impl FnMut(usize) -> T) -> [T; #nr] {
                core::array::from_fn(f)
            }
        }
    }
}
