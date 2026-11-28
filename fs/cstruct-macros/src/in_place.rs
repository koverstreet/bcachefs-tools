// SPDX-License-Identifier: GPL-2.0
//! #[in_place(Fut)]: an async fn whose future is named Fut, for what has to
//! say its task's type: the pool a task's box comes from, sized for it. Fut
//! is a type alias impl Trait, the fn its defining use, so a call is any call.
//!
//! By type, not by a size: a struct whose field's type holds the future's
//! size can't be asked whether it's Freeze without that size, and a read of
//! one of its fields in the fn asks, while the fn's MIR - the future's layout,
//! the size - is being optimized: a cycle. A type is answered without its
//! layout.
//!
//! The args are stored once, as #[args_stored_once] stores them: the task's
//! size is its struct's. Fut's generics are the fn's, and its visibility,
//! unless it says its own - #[in_place(pub(crate) Fut)], for a pool whose
//! owner is outside the fn's module.

use proc_macro2::TokenStream;
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::{parse_quote, Ident, ItemFn, Visibility};

pub(crate) struct Fut {
    vis:  Visibility,
    name: Ident,
}

impl Parse for Fut {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        Ok(Fut { vis: input.parse()?, name: input.parse()? })
    }
}

pub(crate) fn in_place(Fut { vis, name: fut }: Fut, mut f: ItemFn) -> syn::Result<TokenStream> {
    let ret = crate::args_stored_once::store_args_once(&mut f)?;
    let vis = if matches!(vis, Visibility::Inherited) { &f.vis } else { &vis };
    let (params, args, where_clause) = f.sig.generics.split_for_impl();
    let alias = quote! {
        #vis type #fut #params = impl ::core::future::Future<Output = #ret> + Send #where_clause;
    };
    f.sig.output = parse_quote!(-> #fut #args);
    // the defining use, named
    f.attrs.push(parse_quote!(#[define_opaque(#fut)]));
    Ok(quote!(#alias #f))
}
