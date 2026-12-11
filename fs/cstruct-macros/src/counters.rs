// SPDX-License-Identifier: GPL-2.0
//! `#[derive(Counters)]`: os/percpu's Counters, for a struct of counters -
//! each method applied to each field, in place. A field is a counter, an
//! array of them, or another such struct: Counters is implemented for each.
//! add_cpu() takes each field of the other CPU's copy by percpu_field!(), so
//! a per-CPU sum reads a counter at a time and never copies a struct.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Data, DataStruct, DeriveInput, Error};

pub(crate) fn derive(input: DeriveInput) -> syn::Result<TokenStream> {
    let name = &input.ident;
    let Data::Struct(DataStruct { fields, .. }) = &input.data else {
        return Err(Error::new_spanned(&input, format!("{name}: #[derive(Counters)] is for a struct")));
    };
    if !input.generics.params.is_empty() {
        return Err(Error::new_spanned(&input.generics, format!("{name}: #[derive(Counters)] isn't for a generic struct")));
    }

    let mut add = Vec::new();
    let mut clamp = Vec::new();
    let mut add_cpu = Vec::new();
    for f in fields {
        let Some(field) = &f.ident else {
            return Err(Error::new_spanned(f, format!("{name}: #[derive(Counters)] is for named fields")));
        };
        if f.attrs.iter().any(|a| a.path().is_ident("members")) {
            return Err(Error::new_spanned(field,
                format!("{name}.{field}: #[derive(Counters)] can't see into a bitfield")));
        }
        let cfg: Vec<_> = f.attrs.iter().filter(|a| a.path().is_ident("cfg")).collect();
        add.push(quote!(#(#cfg)* C::wrapping_add_assign(&mut self.#field, &rhs.#field);));
        clamp.push(quote!(#(#cfg)* C::clamp_nonnegative(&mut self.#field);));
        add_cpu.push(quote!(#(#cfg)* C::add_cpu(&mut self.#field, crate::percpu_field!(src, #field));));
    }

    Ok(quote! {
        #[automatically_derived]
        impl crate::os::percpu::Counters for #name {
            #[inline]
            fn wrapping_add_assign(&mut self, rhs: &Self) {
                use crate::os::percpu::Counters as C;
                #(#add)*
            }

            #[inline]
            fn clamp_nonnegative(&mut self) {
                use crate::os::percpu::Counters as C;
                #(#clamp)*
            }

            #[inline]
            fn add_cpu(&mut self, src: crate::os::percpu::CpuCopy<'_, Self>) {
                use crate::os::percpu::Counters as C;
                #(#add_cpu)*
            }
        }
    })
}
