// SPDX-License-Identifier: GPL-2.0
//! #[derive(MaybeZeroable)]: Zeroable when every field is.

use proc_macro2::TokenStream;
use quote::quote;
use syn::punctuated::Punctuated;
use syn::visit_mut::{self, VisitMut};

use crate::cstruct::{self, generic_arg};

/// Zeroable when every field is - pin_init's #[derive(MaybeZeroable)], done
/// the same way: the for<'__dummy> makes each
/// bound a condition on the impl, not an error where it doesn't hold. So a
/// struct holding a Rust type with invariants - a lock - isn't, and
/// #[derive(Init)] can't zero it. A field with core's atomics in it is
/// bounded as it is with their integers (atomics_as_integers()). pin_init
/// has no impl for Cell either, whose zeroes are its T's: a Cell's bound is
/// its T's.
pub(crate) fn maybe_zeroable<'a>(name: &syn::Ident, generics: &syn::Generics,
                                 fields: impl Iterator<Item = &'a syn::Type>) -> TokenStream {
    let mut generics = generics.clone();
    generics.make_where_clause().predicates.extend(fields
        .map(|ty| generic_arg(ty, "Cell").unwrap_or(ty))
        .map(|ty| atomics_as_integers(ty).unwrap_or_else(|| ty.clone()))
        .map(|ty| -> syn::WherePredicate { syn::parse_quote!(#ty: for<'__dummy> ::pin_init::Zeroable) }));
    let (generics, over, whr) = generics.split_for_impl();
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

/// @ty with each of core's atomics in it as its integer - AtomicU64 as u64,
/// AtomicPtr<T> as *mut T - or None if it has none: what it's Zeroable as. An
/// atomic has its integer's representation, but pin_init has no Zeroable for
/// it, and the orphan rule allows none here.
pub(crate) fn atomics_as_integers(ty: &syn::Type) -> Option<syn::Type> {
    struct Rewrite(bool);

    impl VisitMut for Rewrite {
        fn visit_type_mut(&mut self, ty: &mut syn::Type) {
            match atomic_integer(ty) {
                Some(int) => (*ty, self.0) = (int, true),
                None => visit_mut::visit_type_mut(self, ty),
            }
        }
    }

    let (mut ty, mut r) = (ty.clone(), Rewrite(false));
    r.visit_type_mut(&mut ty);
    r.0.then_some(ty)
}

/// @ty's integer, if it's one of core's atomics, by any path - or
/// data_structures/bitmap.rs's AtomicULong, an AtomicUsize.
fn atomic_integer(ty: &syn::Type) -> Option<syn::Type> {
    let syn::Type::Path(p) = ty else { return None };
    match p.path.segments.last()?.ident.to_string().as_str() {
        "AtomicPtr" => match cstruct::generic_args(ty, "AtomicPtr").as_deref() {
            Some([syn::GenericArgument::Type(t)]) => Some(syn::parse_quote!(*mut #t)),
            _ => None,
        },
        "AtomicULong" => Some(syn::parse_quote!(usize)),
        a => {
            let int = a.strip_prefix("Atomic")?.to_lowercase();
            matches!(int.as_str(), "bool" | "u8" | "i8" | "u16" | "i16" | "u32" | "i32" | "u64" | "i64" |
                                   "usize" | "isize")
                .then(|| syn::parse_str(&int).expect("an integer type"))
        }
    }
}
