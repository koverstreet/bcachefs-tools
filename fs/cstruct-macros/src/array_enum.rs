// SPDX-License-Identifier: GPL-2.0
//! data_structures/enum_array.rs's ArrayEnum: `#[derive(ArrayEnum)]` for a
//! fieldless enum, and #[stable_enum]'s, given #[nr]. A variant's slot is its
//! place in the declaration - not its value, which needn't be dense or in
//! order.

use proc_macro2::{Ident, TokenStream};
use quote::quote;
use syn::{Data, DeriveInput, Error, Fields};

pub(crate) fn derive(input: DeriveInput) -> syn::Result<TokenStream> {
    let name = &input.ident;
    let Data::Enum(e) = &input.data else {
        return Err(Error::new_spanned(&input, "for an enum"));
    };
    if let Some(v) = e.variants.iter().find(|v| !matches!(v.fields, Fields::Unit)) {
        return Err(Error::new_spanned(v, format!("{name}::{}: a variant with fields", v.ident)));
    }
    let variants: Vec<&Ident> = e.variants.iter().map(|v| &v.ident).collect();
    Ok(impl_for(name, &variants, None))
}

/// ArrayEnum for @name, of @variants: an open enum's, of integer @repr, has
/// values with no variant, and no slot.
pub(crate) fn impl_for(name: &Ident, variants: &[&Ident], open_repr: Option<&Ident>) -> TokenStream {
    let nr = variants.len();
    let slots = 0..nr;
    let slot = match open_repr {
        None => quote! {
            match self { #(Self::#variants => Some(#slots),)* }
        },
        // by value, as consts: a match on them is a jump table
        Some(repr) => quote! {
            #(const #variants: #repr = #name::#variants.0;)*
            match self.0 { #(#variants => Some(#slots),)* _ => None }
        },
    };
    quote! {
        impl crate::data_structures::enum_array::ArrayEnum for #name {
            type Array<T> = [T; #nr];
            const ALL: &'static [Self] = &[#(Self::#variants),*];

            #[inline]
            #[allow(non_upper_case_globals)]
            fn slot(self) -> Option<usize> { #slot }

            fn array_from_fn<T>(f: impl FnMut(usize) -> T) -> [T; #nr] {
                core::array::from_fn(f)
            }
        }
    }
}
