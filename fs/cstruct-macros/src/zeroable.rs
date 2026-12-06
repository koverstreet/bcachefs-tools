// SPDX-License-Identifier: GPL-2.0
//! #[derive(MaybeZeroable)]: Zeroable when every field is.

use proc_macro2::TokenStream;
use quote::quote;
use syn::punctuated::Punctuated;

use crate::cstruct::{self, generic_arg};

/// Zeroable when every field is - pin_init's #[derive(MaybeZeroable)], done
/// the same way: the for<'__dummy> makes each
/// bound a condition on the impl, not an error where it doesn't hold. So a
/// struct holding a Rust type with invariants - a lock - isn't, and
/// #[derive(Init)] can't zero it. core's atomics are, as their integers are,
/// though pin_init has no impl for them, and the orphan rule allows none
/// here: their fields aren't bounds. Nor has it one for Cell, whose zeroes
/// are its T's: a Cell's bound is its T's.
pub(crate) fn maybe_zeroable(def: &cstruct::StructDef) -> TokenStream {
    let mut generics = def.generics.clone();
    generics.make_where_clause().predicates.extend(def.fields.iter()
        .filter(|f| !is_core_atomic(&f.ty))
        .map(|f| generic_arg(&f.ty, "Cell").unwrap_or(&f.ty))
        .map(|ty| -> syn::WherePredicate { syn::parse_quote!(#ty: for<'__dummy> ::pin_init::Zeroable) }));
    let (generics, over, whr) = generics.split_for_impl();
    let name = &def.ident;
    quote! {
        // SAFETY: every field is Zeroable, and padding may be zero
        #[automatically_derived]
        unsafe impl #generics ::pin_init::Zeroable for #name #over #whr {}
    }
}

/// An enum's, by its repr: C's or an integer's puts its tag first, so zeroed
/// it's the variant whose discriminant is 0 - the first, unless it says
/// otherwise, or one that says `= 0` - Zeroable when that one's fields are.
pub(crate) fn maybe_zeroable_enum(item: &syn::DeriveInput, e: &syn::DataEnum) -> syn::Result<TokenStream> {
    let tagged = item.attrs.iter().filter(|a| a.path().is_ident("repr")).any(|a| {
        a.parse_args_with(Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated).is_ok_and(|args| {
            args.iter().filter_map(|m| m.path().get_ident()).any(|i| matches!(i.to_string().as_str(),
                "C" | "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32" | "i64" | "isize"))
        })
    });
    if !tagged {
        return Err(syn::Error::new_spanned(&item.ident,
            "an enum without #[repr(C)] or an integer #[repr]: neither its tag's place nor its zero is defined"));
    }

    let is_zero = |(i, v): &(usize, &syn::Variant)| match &v.discriminant {
        None => *i == 0,
        Some((_, syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(n), .. }))) => n.base10_digits() == "0",
        Some(_) => false,
    };
    let Some((_, zero)) = e.variants.iter().enumerate().find(is_zero) else {
        return Err(syn::Error::new_spanned(&item.ident, "no variant whose discriminant is 0: the first, or one `= 0`"));
    };

    let mut generics = item.generics.clone();
    generics.make_where_clause().predicates.extend(zero.fields.iter()
        .map(|f| &f.ty)
        .map(|ty| -> syn::WherePredicate { syn::parse_quote!(#ty: for<'__dummy> ::pin_init::Zeroable) }));
    let (generics, over, whr) = generics.split_for_impl();
    let name = &item.ident;
    Ok(quote! {
        // SAFETY: zeroed, its tag is the zero variant's, and that one's fields
        // Zeroable
        #[automatically_derived]
        unsafe impl #generics ::pin_init::Zeroable for #name #over #whr {}
    })
}

/// One of core::sync::atomic's integer, bool or pointer atomics, by any path
/// - or an array or EnumArray of one, of any depth - or
/// data_structures/bitmap.rs's AtomicULong, AtomicUsize as C's unsigned long.
pub(crate) fn is_core_atomic(ty: &syn::Type) -> bool {
    if let Some([_, syn::GenericArgument::Type(t)]) = cstruct::generic_args(ty, "EnumArray").as_deref() {
        return is_core_atomic(t);
    }
    match ty {
        syn::Type::Array(a) => is_core_atomic(&a.elem),
        syn::Type::Path(p) => p.path.segments.last().is_some_and(|s| matches!(s.ident.to_string().as_str(),
            "AtomicBool" | "AtomicPtr" | "AtomicU8" | "AtomicI8" | "AtomicU16" | "AtomicI16" |
            "AtomicU32" | "AtomicI32" | "AtomicU64" | "AtomicI64" | "AtomicUsize" | "AtomicIsize" |
            "AtomicULong")),
        _ => false,
    }
}

