// SPDX-License-Identifier: GPL-2.0
//! `#[derive(TypeInfo)]`: a `crate::typeinfo::TypeInfo` impl for a struct or
//! union - the runtime type information kvdb introspects values with.
//!
//! INFO describes every field: name, offset (`offset_of!`, so the compiler
//! guarantees it) and kind. The fields are cstruct.rs's parse, and a field's
//! kind is its type's, cstruct::field_type(). A #[whole] type's one section,
//! an array to the end of the value, comes from #[whole] as
//! #[typeinfo_tail_of] and is described after the fields, as a VarTail.
//!
//! Field types it can't describe - pointers, function pointers,
//! kernel-internal structs - are Opaque rather than an error, so deriving it
//! on a large in-memory struct is harmless. Unions get their size and no
//! fields. A field of a type with TypeInfo is described by that type's own
//! INFO (typeinfo::KindOf) - an integer's, its IntRepr's - one of a type
//! without it as Opaque.

use proc_macro2::{Ident, TokenStream};
use quote::quote;

use crate::cstruct::{field_type, flex_elem, generic_arg, parse_cstruct, StructKind, FieldType};

/// By its type's name: a family's definition, X_head, is X.
pub(crate) fn derive(input: TokenStream) -> Result<TokenStream, String> {
    let def = parse_cstruct(&input)?;
    let inst = &def.ident;

    let shape = match def.kind {
        StructKind::Struct => quote!(crate::typeinfo::Shape::Struct),
        StructKind::Union  => quote!(crate::typeinfo::Shape::Union),
    };

    let mut fields = Vec::new();
    if def.kind == StructKind::Struct {
        // a place's At is zero bytes of nothing: not described
        let described: Vec<_> = def.fields.iter().filter(|f| !crate::place::is_empty_at_field(f)).collect();
        let last = described.len().saturating_sub(1);
        let is_param = |ty: &syn::Type| def.generics.type_params().any(|p| matches!(ty,
            syn::Type::Path(t) if t.qself.is_none() && t.path.is_ident(&p.ident)));
        for (i, f) in described.into_iter().enumerate() {
            // a #[members] field is its bitfield's - a Cell's or a Volatile's,
            // the same bytes
            let kind = match f.bitfield {
                true => {
                    let ty = generic_arg(&f.ty, "Cell").or(generic_arg(&f.ty, "Volatile")).unwrap_or(&f.ty);
                    quote!(crate::typeinfo::FieldKind::Struct(<#ty as crate::typeinfo::TypeInfo>::INFO))
                }
                false if is_param(&f.ty) => quote!(crate::typeinfo::FieldKind::Opaque),
                false => kind(&f.ty, i == last),
            };
            let field = &f.ident;
            let name = field.to_string();
            fields.push(quote! {
                crate::typeinfo::FieldInfo {
                    name: #name,
                    offset: ::core::mem::offset_of!(Self, #field),
                    kind: #kind,
                }
            });
        }
        fields.extend(section_tail(&def)?);
    }

    Ok(info(inst, &def.generics, def.name(), shape, &fields))
}

/// Where sections.rs places it: the fields' end, rounded up to ELEM's
/// alignment.
fn section_tail(def: &crate::cstruct::StructDef) -> Result<Option<TokenStream>, String> {
    let Some(attr) = def.attrs.iter().find(|a| a.path().is_ident("typeinfo_tail_of")) else {
        return Ok(None);
    };
    let (name, elem) = attr.parse_args_with(|i: syn::parse::ParseStream<'_>| {
        let name: Ident = i.parse()?;
        i.parse::<syn::Token![:]>()?;
        Ok((name, i.parse::<syn::Type>()?))
    }).map_err(|e| format!("#[typeinfo_tail_of(NAME: ELEM)]: {e}"))?;

    let end = match def.fields.last() {
        Some(l) => {
            let (field, fty) = (&l.ident, &l.ty);
            quote!(::core::mem::offset_of!(Self, #field) + ::core::mem::size_of::<#fty>())
        }
        None => quote!(0usize),
    };
    let elem_kind = kind(&elem, false);
    let name = name.to_string();
    Ok(Some(quote! {
        crate::typeinfo::FieldInfo {
            name: #name,
            offset: (#end).next_multiple_of(::core::mem::align_of::<#elem>()),
            kind: crate::typeinfo::FieldKind::VarTail {
                elem: &#elem_kind,
                stride: ::core::mem::size_of::<#elem>(),
            },
        }
    }))
}

/// The TypeInfo impl for @ty, with @generics, named @name, its Shape @shape:
/// @fields its FieldInfo entries - none for a type described by its size
/// alone.
pub(crate) fn info(ty: &Ident, generics: &syn::Generics, name: &Ident, shape: TokenStream,
                   fields: &[TokenStream]) -> TokenStream {
    let name = name.to_string();
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    quote! {
        #[automatically_derived]
        impl #impl_generics crate::typeinfo::TypeInfo for #ty #ty_generics #where_clause {
            const INFO: &'static crate::typeinfo::StructInfo = &crate::typeinfo::StructInfo {
                name: #name,
                size: ::core::mem::size_of::<Self>(),
                shape: #shape,
                fields: &[#(#fields),*],
            };
        }
    }
}

/// The `FieldKind` expression for a field of Rust type @ty; @last: it's the
/// struct's last field, where `[T; 0]` is C's flexible array member, x[] -
/// as long as the value.
fn kind(ty: &syn::Type, last: bool) -> TokenStream {
    match field_type(ty) {
        FieldType::Array { elem, n } => {
            let elem_kind = kind(elem, false);
            let stride = quote!(::core::mem::size_of::<#elem>());
            if last && flex_elem(ty).is_some() {
                quote!(crate::typeinfo::FieldKind::VarTail { elem: &#elem_kind, stride: #stride })
            } else {
                quote!(crate::typeinfo::FieldKind::Array { elem: &#elem_kind, n: #n, stride: #stride })
            }
        }
        FieldType::Named => quote!({
            use crate::typeinfo::OpaqueKind as _;
            crate::typeinfo::KindOf::<#ty>::KIND
        }),
        FieldType::Opaque => quote!(crate::typeinfo::FieldKind::Opaque),
    }
}

