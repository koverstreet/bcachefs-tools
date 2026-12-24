// SPDX-License-Identifier: GPL-2.0
//! What vstructs/lib.rs's traits need of a type, from its
//! definition: #[derive(Plain)] - and #[bitfield], every one of which is -
//! #[derive(View)], its fields' projections on a View of it, and the
//! families, a type's X<S> in each state: #[unsized_vstruct], an unsized
//! vstruct's, and #[counted], a header and the array it counts - X<S> its own
//! definition in every state; #[whole] and #[grown], a sized type's, which in
//! place is a definition of its own.
//!
//! Plain is a promise: every bit pattern of the type's bytes is a value of
//! it, and every byte is a field's. These impls check it at compile time,
//! rather than take it on trust: each field's type is Plain, and the fields'
//! sizes add up to the type's, so there's no padding - zerocopy's FromBytes,
//! for the types we define.

use proc_macro2::{Ident, TokenStream, TokenTree};
use quote::{format_ident, quote, ToTokens};
use syn::parse::ParseStream;
use syn::punctuated::Punctuated;
use syn::{parse_quote, Token};

use crate::cstruct::{flex_elem, generic_arg, parse_cstruct, split_commas, FieldDef, StructKind, StructDef};
use crate::tokens::vs;

/// #[derive(Plain)], on a struct - not a union, whose bytes past a short
/// arm's end are no field's. An unsized vstruct's states aren't: they're its
/// definition's as written - #[unsized_vstruct]'s X_head - and then its tail's
/// elements, Plain too, as the attribute checks.
pub(crate) fn derive_plain(input: TokenStream) -> Result<TokenStream, String> {
    let item: syn::DeriveInput = syn::parse2(input.clone()).map_err(|e| e.to_string())?;
    if let syn::Data::Struct(s) = &item.data {
        if !matches!(s.fields, syn::Fields::Named(_)) || !item.generics.params.is_empty() {
            return plain_by_bounds(&item, &s.fields);
        }
    }
    let def = parse_cstruct(&input)?;
    let tys: Vec<&syn::Type> = def.fields.iter().map(|f| &f.ty).collect();
    Ok(match def.kind {
        StructKind::Struct => plain(&def.ident, &tys),
        StructKind::Union  => plain_union(&def.ident, &tys),
    })
}

/// #[sized_val]: a key value that's itself in place, the struct as written -
/// X<S>, generic over its state, Validated unless named. What reads it the
/// same in either state is written once, on X<S>; what trusts validation, on
/// X<Validated>. X<Unvalidated> is bytes from outside, any of which are one -
/// each field Plain - and X<Validated> what validating one makes it: so the
/// struct's Plain is X<Unvalidated>'s, not the generic struct's.
pub(crate) fn sized_val(attr: TokenStream, item: TokenStream) -> Result<TokenStream, String> {
    if !attr.is_empty() {
        return Err("#[sized_val] takes no arguments".into());
    }
    let mut s: syn::ItemStruct = syn::parse2(item).map_err(|e| e.to_string())?;
    let (name, vs) = (s.ident.clone(), vs());
    if !s.generics.params.is_empty() {
        return Err(format!("{name}: #[sized_val] of a generic type"));
    }
    let syn::Fields::Named(fields) = &mut s.fields else {
        return Err(format!("{name}: #[sized_val] is for a struct with named fields"));
    };
    let tys: Vec<syn::Type> = fields.named.iter().map(|f| f.ty.clone()).collect();
    fields.named.push(syn::parse::Parser::parse2(syn::Field::parse_named,
        quote!(#[doc(hidden)] pub _state: ::core::marker::PhantomData<S>)).map_err(|e| e.to_string())?);
    s.generics.params.push(parse_quote!(S: #vs::State = #vs::Validated));

    let mut plain = false;
    for a in s.attrs.iter_mut().filter(|a| a.path().is_ident("derive")) {
        let derives = a.parse_args_with(Punctuated::<syn::Path, Token![,]>::parse_terminated)
            .map_err(|e| e.to_string())?;
        let (p, kept): (Vec<_>, Vec<_>) = derives.into_iter()
            .partition(|p| p.segments.last().is_some_and(|l| l.ident == "Plain"));
        plain |= !p.is_empty();
        *a = parse_quote!(#[derive(#(#kept),*)]);
    }

    // #[derive(Plain)] as written: no padding - every byte of a value in any
    // state initialized - and any bytes an X<Unvalidated>
    let plain_impls = plain.then(|| {
        let msg = format!("{name}: padding between its fields - it isn't Plain");
        quote! {
            const _: () = assert!(::core::mem::size_of::<#name>() == 0 #(+ ::core::mem::size_of::<#tys>())*, #msg);

            // SAFETY: no padding, its fields each Plain, as asserted
            unsafe impl<S: #vs::State> #vs::NoUninit for #name<S> {}
            unsafe impl #vs::Plain for #name<#vs::Unvalidated> {}
        }
    });

    Ok(quote! {
        #plain_impls

        #s

        impl<S: #vs::State> #vs::InState for #name<S> {
            type In<T: #vs::State> = #name<T>;
            type State = S;
        }

        crate::vstruct_family!(@sized_self_sized [S: #vs::State] #name<S>);
        crate::vstruct_family!(@whole_init #name);

        const _: () = { #(#vs::assert_plain::<#tys>();)* };

        // edited in place only without padding, which a write would put over
        // what follows it
        impl<S: #vs::State> #vs::SizedArm for #name<S> {
            const WRITABLE: bool = ::core::mem::size_of::<Self>() == 0 #(+ ::core::mem::size_of::<#tys>())*;
        }

        // SAFETY: Min is all of it
        unsafe impl crate::util::projections::Floored for #name<#vs::Unvalidated> {
            type Min = Self;
        }

        // SAFETY: one struct in every state, S a PhantomData
        unsafe impl #vs::Restate for #name<#vs::Unvalidated> {
            type Unvalidated = Self;
        }
        unsafe impl #vs::Restate for #name<#vs::Validated> {
            type Unvalidated = #name<#vs::Unvalidated>;
        }

        // SAFETY: its fields each Plain, as asserted above: a shorter value,
        // zero padded, has the fields it had
        unsafe impl crate::btree::bkey::SizedVal for #name {}
        unsafe impl crate::util::projections::Floored for #name {
            type Min = Self;
        }
    })
}

/// Plain for @name, whose fields are of types @tys: the impl, and the
/// checks that make it sound - a compile error if it isn't. Native too, as
/// itself.
pub(crate) fn plain(name: &Ident, tys: &[impl ToTokens]) -> TokenStream {
    let msg = format!("{name}: padding between its fields - it isn't Plain");
    plain_impls(name, quote! {
        #(crate::util::vstructs::assert_plain::<#tys>();)*
        assert!(::core::mem::size_of::<#name>() == 0 #(+ ::core::mem::size_of::<#tys>())*, #msg);
    })
}

/// #[derive(Plain)] on a tuple struct, or a generic one: each field Plain as
/// a bound on the impls, which a generic type's can't be checked by in a
/// const - and no padding, by a const for one that isn't generic, and for one
/// that is, by being #[repr(transparent)]. #[plain(own_native)]: its Native
/// is its own, not itself - a little-endian integer's.
fn plain_by_bounds(item: &syn::DeriveInput, fields: &syn::Fields) -> Result<TokenStream, String> {
    let name = &item.ident;
    let tys: Vec<&syn::Type> = fields.iter().map(|f| &f.ty).collect();
    let padding = if !item.generics.params.is_empty() {
        if !has_attr(item, "repr", "transparent") {
            return Err(format!("{name}: generic, and not #[repr(transparent)] - its padding can't be checked"));
        }
        quote!()
    } else {
        no_padding(name, &tys, "Plain")
    };
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
    let bounded = |tr: TokenStream| bounded(where_clause, &tys, tr);
    let plain = bounded(quote!(crate::util::vstructs::Plain));
    let (from_bytes, as_bytes) = (bounded(quote!(::kernel::transmute::FromBytes)),
                                  bounded(quote!(::kernel::transmute::AsBytes)));
    let own_native = has_attr(item, "plain", "own_native");
    let native = (!own_native).then(|| quote! {
        impl #impl_generics crate::util::vstructs::Native for #name #ty_generics #where_clause {
            type Native = Self;
            fn to_native(self) -> Self { self }
            fn from_native(n: Self) -> Self { n }
        }
    });
    Ok(quote! {
        unsafe impl #impl_generics crate::util::vstructs::Plain for #name #ty_generics #plain {}
        #[cfg(kernel)]
        unsafe impl #impl_generics ::kernel::transmute::FromBytes for #name #ty_generics #from_bytes {}
        #[cfg(kernel)]
        unsafe impl #impl_generics ::kernel::transmute::AsBytes for #name #ty_generics #as_bytes {}
        #native
        #padding
    })
}

/// #[derive(NoUninit)], on a struct: each field NoUninit, and no padding
/// between them, as Plain's checks - a compile error if not.
pub(crate) fn derive_no_uninit(input: TokenStream) -> Result<TokenStream, String> {
    let item: syn::DeriveInput = syn::parse2(input).map_err(|e| e.to_string())?;
    let name = &item.ident;
    let syn::Data::Struct(s) = &item.data else {
        return Err(format!("{name}: not a struct - a union's shorter arm, written, leaves bytes uninitialized"));
    };
    // laid out as its field, with no padding of its own to check: so it can
    // be generic
    if has_attr(&item, "repr", "transparent") {
        let word = transparent_word(&item)?;
        let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
        let where_clause = bounded(where_clause, &[word], quote!(crate::util::vstructs::NoUninit));
        return Ok(quote! {
            unsafe impl #impl_generics crate::util::vstructs::NoUninit for #name #ty_generics #where_clause {}
        });
    }
    if !item.generics.params.is_empty() {
        return Err(format!("{name}: generic - NoUninit is derived for one concrete type, or a #[repr(transparent)] one"));
    }
    let tys: Vec<&syn::Type> = s.fields.iter().map(|f| &f.ty).collect();
    let padding = no_padding(name, &tys, "NoUninit");
    Ok(quote! {
        unsafe impl crate::util::vstructs::NoUninit for #name {}
        const _: () = { #(crate::util::vstructs::assert_no_uninit::<#tys>();)* };
        #padding
    })
}

/// #[derive(NonZeroWord)]: on a #[repr(transparent)] struct whose first field
/// is a NonZeroWord and whose others are PhantomData - so it's that field, all
/// of it, and an Option of it is laid out as the field's, as the language
/// promises. Checked: an impl only where the field is one. pin_init's
/// ZeroableOption too, which says the same - None all zeroes - and which a
/// blanket impl over NonZeroWord can't give: it's another crate's trait.
pub(crate) fn derive_non_zero_word(input: TokenStream) -> Result<TokenStream, String> {
    let item: syn::DeriveInput = syn::parse2(input).map_err(|e| e.to_string())?;
    let word = transparent_word(&item)?;
    let name = &item.ident;
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
    let where_clause = bounded(where_clause, &[word], quote!(crate::util::vstructs::NonZeroWord));
    Ok(quote! {
        unsafe impl #impl_generics crate::util::vstructs::NonZeroWord for #name #ty_generics #where_clause {}
        unsafe impl #impl_generics ::pin_init::ZeroableOption for #name #ty_generics #where_clause {}
    })
}

/// #[derive(NonZeroPlain)]: as NonZeroWord's, its field a NonZeroPlain - so
/// every bit pattern but zeroes is one of it, as it is of the field.
pub(crate) fn derive_non_zero_plain(input: TokenStream) -> Result<TokenStream, String> {
    let item: syn::DeriveInput = syn::parse2(input).map_err(|e| e.to_string())?;
    let word = transparent_word(&item)?;
    let name = &item.ident;
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
    let where_clause = bounded(where_clause, &[word], quote!(crate::util::vstructs::NonZeroPlain));
    Ok(quote! {
        unsafe impl #impl_generics crate::util::vstructs::NonZeroPlain for #name #ty_generics #where_clause {}
    })
}

/// The field a #[repr(transparent)] struct is: its first, the others
/// PhantomData.
fn transparent_word(item: &syn::DeriveInput) -> Result<&syn::Type, String> {
    let name = &item.ident;
    if !has_attr(item, "repr", "transparent") {
        return Err(format!("{name}: not #[repr(transparent)] - nothing promises it's laid out as its field"));
    }
    let syn::Data::Struct(s) = &item.data else {
        return Err(format!("{name}: not a struct"));
    };
    let mut fields = s.fields.iter();
    let word = &fields.next().ok_or_else(|| format!("{name}: no field"))?.ty;
    for f in fields {
        let phantom = matches!(&f.ty, syn::Type::Path(p)
            if p.path.segments.last().is_some_and(|s| s.ident == "PhantomData"));
        if !phantom {
            return Err(format!("{name}: a field after the first that isn't PhantomData"));
        }
    }
    Ok(word)
}

/// #[derive(VolatileValue)], on a struct: a Volatile of it loads and stores it
/// field by field - an array's element by element - each as its own Volatile
/// would, so a torn one is each field of some value, and its padding is never
/// read. That its readers can take one is what deriving it says.
///
/// And a getter on the Volatile for each field not an array, named for it:
/// that field's load alone, where get() would load them all to read one - a
/// field projection, faked until the language has them (util/projections.rs).
pub(crate) fn derive_volatile_value(input: TokenStream) -> Result<TokenStream, String> {
    let item: syn::DeriveInput = syn::parse2(input).map_err(|e| e.to_string())?;
    let name = &item.ident;
    let syn::Data::Struct(s) = &item.data else {
        return Err(format!("{name}: not a struct"));
    };
    let vv = quote!(crate::util::projections::VolatileValue);
    let (loads, stores): (Vec<_>, Vec<_>) = s.fields.iter().enumerate().map(|(i, f)| {
        let m: syn::Member = f.ident.clone().map_or_else(|| syn::Index::from(i).into(), Into::into);
        match &f.ty {
            syn::Type::Array(a) => {
                let elem = &a.elem;
                (quote!(#m: ::core::array::from_fn(|i| #vv::load((&raw mut (*p).#m).cast::<#elem>().add(i)))),
                 quote!(for (i, e) in v.#m.into_iter().enumerate() {
                     #vv::store((&raw mut (*p).#m).cast::<#elem>().add(i), e)
                 }))
            }
            _ => (quote!(#m: #vv::load(&raw mut (*p).#m)), quote!(#vv::store(&raw mut (*p).#m, v.#m);)),
        }
    }).unzip();
    let getters = s.fields.iter().filter_map(|f| {
        let (vis, m, ty) = (&f.vis, f.ident.as_ref()?, &f.ty);
        (!matches!(ty, syn::Type::Array(_))).then(|| quote! {
            #vis fn #m(&self) -> #ty {
                let p = self.as_ptr();
                unsafe { #vv::load(&raw mut (*p).#m) }
            }
        })
    });
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
    Ok(quote! {
        unsafe impl #impl_generics #vv for #name #ty_generics #where_clause {
            unsafe fn load(p: *mut Self) -> Self {
                unsafe { Self { #(#loads),* } }
            }
            unsafe fn store(p: *mut Self, v: Self) {
                unsafe { #(#stores)* }
            }
        }

        #[allow(dead_code)]
        impl #impl_generics crate::util::projections::Volatile<#name #ty_generics> #where_clause {
            #(#getters)*
        }
    })
}

/// #[derive(Publish)], on a #[repr(C)] struct of Publish fields: its
/// Peek and Mut, NamePeek and NameMut - each field as its type's - laid out
/// as it is, and checked. An #[unpublished] field is in neither, but an
/// Unpublished<T> where it is.
pub(crate) fn derive_publish(input: TokenStream) -> Result<TokenStream, String> {
    let item: syn::DeriveInput = syn::parse2(input).map_err(|e| e.to_string())?;
    let name = &item.ident;
    if !has_attr(&item, "repr", "C") {
        return Err(format!("{name}: not #[repr(C)] - its Peek and Mut are laid out as it is only if all three are as written"));
    }
    let syn::Data::Struct(syn::DataStruct { fields: syn::Fields::Named(fields), .. }) = &item.data else {
        return Err(format!("{name}: not a struct with named fields"));
    };
    let p = quote!(crate::locking::Publish);
    let (vis, peek, mutn) = (&item.vis, format_ident!("{name}Peek"), format_ident!("{name}Mut"));
    // a field it's built without is one its mirrors are
    let fcfg: Vec<Vec<_>> = fields.named.iter()
        .map(|f| f.attrs.iter().filter(|a| a.path().is_ident("cfg")).collect())
        .collect();
    let fvis: Vec<_> = fields.named.iter().map(|f| &f.vis).collect();
    let fname: Vec<_> = fields.named.iter().map(|f| &f.ident).collect();
    let published = |f: &syn::Field| !f.attrs.iter().any(|a| a.path().is_ident("unpublished"));
    let pty: Vec<_> = fields.named.iter().filter(|f| published(f)).map(|f| &f.ty).collect();
    let generics = &item.generics;
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    let where_clause = bounded(where_clause, &pty, p.clone());
    let views = [(&peek, quote!(Peek), "as anyone reads it without its lock"),
                 (&mutn, quote!(Mut), "as its lock's holder stores to it")].map(|(v, view, what)| {
        let doc = format!("{name}, {what}.");
        let mty = fields.named.iter().map(|f| {
            let ty = &f.ty;
            if published(f) { quote!(<#ty as #p>::#view) } else { quote!(crate::locking::Unpublished<#ty>) }
        });
        quote! {
            #[doc = #doc]
            #[repr(C)]
            #vis struct #v #generics #where_clause {
                #(#(#fcfg)* #fvis #fname: #mty),*
            }
        }
    });
    // a generic one's are laid out as it is by repr(C), each field's by its
    // type's Publish: there's no one type to check, but its default if every
    // parameter has one
    let defaulted = generics.params.iter().all(|p| matches!(p, syn::GenericParam::Type(t) if t.default.is_some()));
    let checked = [&peek, &mutn].into_iter().filter(|_| defaulted).map(|v| quote! {
        const _: () = {
            assert!(::core::mem::size_of::<#name>() == ::core::mem::size_of::<#v>() &&
                    ::core::mem::align_of::<#name>() == ::core::mem::align_of::<#v>());
            #(#(#fcfg)* assert!(::core::mem::offset_of!(#name, #fname) == ::core::mem::offset_of!(#v, #fname));)*
        };
    });
    Ok(quote! {
        #(#views)*
        #(#checked)*

        unsafe impl #impl_generics #p for #name #ty_generics #where_clause {
            type Peek = #peek #ty_generics;
            type Mut = #mutn #ty_generics;
        }
    })
}

/// #[derive(SelfSized)], on a #[repr(C)] struct ending in a SelfSized DST of
/// ours: as long as that says, its fields before it sized. Its offset is
/// LAST_AT, the last field's name uppercased: where its sized fields end, in
/// a twin of them, rounded up to its alignment.
pub(crate) fn derive_self_sized(input: TokenStream) -> Result<TokenStream, String> {
    let item: syn::DeriveInput = syn::parse2(input).map_err(|e| e.to_string())?;
    let name = &item.ident;
    if !has_attr(&item, "repr", "C") {
        return Err(format!("{name}: not #[repr(C)] - its last field's offset is its twin's only if laid out as written"));
    }
    if has_attr(&item, "repr", "packed") {
        return Err(format!("{name}: #[repr(packed)] - its fields aren't where its twin's are"));
    }
    if !item.generics.params.is_empty() {
        return Err(format!("{name}: generic - a twin can't be made of it"));
    }
    let syn::Data::Struct(syn::DataStruct { fields: syn::Fields::Named(f), .. }) = &item.data else {
        return Err(format!("{name}: not a struct with named fields"));
    };
    let (last, sized) = f.named.iter().collect::<Vec<_>>().split_last()
        .map(|(l, s)| (*l, s.to_vec()))
        .ok_or_else(|| format!("{name}: no fields"))?;
    let (last_ident, last_ty) = (last.ident.as_ref().expect("a named field"), &last.ty);
    if let Some(a) = f.named.iter().flat_map(|f| &f.attrs).find(|a| a.path().is_ident("cfg_attr")) {
        return Err(format!("{name}: {} - what it expands to can't be put on its twin", a.to_token_stream()));
    }
    if last.attrs.iter().any(|a| a.path().is_ident("cfg")) {
        return Err(format!("{name}: its last field, {last_ident}, is #[cfg] - it's the DST it ends in"));
    }
    // as many as the struct has, where it has them: a field it's built without
    // is one its twin is
    let cfgs = |f: &syn::Field| f.attrs.iter().filter(|a| a.path().is_ident("cfg")).cloned().collect::<Vec<_>>();
    let init_fields: Vec<_> = sized.iter().map(|f| {
        let (c, v, i, t) = (cfgs(f), &f.vis, &f.ident, &f.ty);
        quote!(#(#c)* #v #i: #t)
    }).collect();
    let init_writes: Vec<_> = sized.iter().map(|f| {
        let (c, i) = (cfgs(f), &f.ident);
        quote!(#(#c)* (&raw mut (*slot).#i).write(self.#i);)
    }).collect();
    let sized: Vec<_> = sized.iter().map(|f| {
        let (c, i, t) = (cfgs(f), &f.ident, &f.ty);
        quote!(#(#c)* #i: #t)
    }).collect();
    let at = format_ident!("{}_AT", last_ident.to_string().to_uppercase());
    let vis = &item.vis;
    let last_vis = &last.vis;
    let init_name = format_ident!("{}Init", name);
    let init_doc = format!("A {name} as its struct literal makes it, its last field, {last_ident}, made by its \
                            constructor.");
    let vs = vs();
    // its sized fields, laid out as they are in it, and where they end
    let twin = quote! {
        #[allow(dead_code)]
        #[repr(C)]
        struct Twin { #(#sized,)* __end: [u8; 0] }
    };
    Ok(quote! {
        impl #name {
            #vis const #at: usize = {
                #twin
                ::core::mem::offset_of!(Twin, __end).next_multiple_of(<#last_ty as #vs::SelfSized>::ALIGN)
            };
        }

        unsafe impl #vs::SelfSized for #name {
            const ALIGN: usize = {
                #twin
                #vs::align_max(::core::mem::align_of::<Twin>(), <#last_ty as #vs::SelfSized>::ALIGN)
            };
            const MIN_BYTES: usize =
                (Self::#at + <#last_ty as #vs::SelfSized>::MIN_BYTES).next_multiple_of(<Self as #vs::SelfSized>::ALIGN);

            unsafe fn from_thin(p: *const ()) -> *const Self {
                let last = unsafe { <#last_ty as #vs::SelfSized>::from_thin(p.byte_add(Self::#at)) };
                ::core::ptr::slice_from_raw_parts(p, (last as *const [()]).len()) as *const Self
            }

            fn len_in(b: &[u8]) -> Result<usize, #vs::VStructError> {
                let ty = ::core::any::type_name::<Self>();
                let align = <Self as #vs::SelfSized>::ALIGN;
                if b.as_ptr() as usize % align != 0 {
                    return Err(#vs::VStructError::Misaligned { ty, align });
                }
                let last = b.get(Self::#at..)
                    .ok_or(#vs::VStructError::Overrun { ty, want: Self::#at, have: b.len() })?;
                let len = (Self::#at + <#last_ty as #vs::SelfSized>::len_in(last)?).next_multiple_of(align);
                if len > b.len() {
                    return Err(#vs::VStructError::Overrun { ty, want: len, have: b.len() });
                }
                Ok(len)
            }
        }

        #[doc = #init_doc]
        #vis struct #init_name<I> {
            #(#init_fields,)*
            #last_vis #last_ident: I,
        }

        unsafe impl<I: #vs::dst_room::DstInit<#last_ty>> #vs::dst_room::DstInit<#name> for #init_name<I> {
            fn size_at(&self, at: usize) -> Result<usize, #vs::dst_room::NoRoom> {
                #vs::dst_room::round_end::<#last_ty>(self.#last_ident.size_at(at + #name::#at)?, #name::#at,
                                                     <#name as #vs::SelfSized>::ALIGN)
            }

            fn init<R: #vs::dst_room::Room>(self, room: &mut R, at: usize) -> Result<usize, R::Err> {
                room.reserve(at, #name::#at)?;
                let made = #name::#at + self.#last_ident.init(room, at + #name::#at)?;
                let end = #vs::dst_room::round_end::<#last_ty>(made, #name::#at, <#name as #vs::SelfSized>::ALIGN)?;
                let mut slot = room.slot::<#name>(at, end)?;
                unsafe {
                    let slot = slot.as_ptr(end);
                    // the padding between its sized fields too, and past its last
                    slot.cast::<u8>().write_bytes(0, #name::#at);
                    slot.cast::<u8>().add(made).write_bytes(0, end - made);
                    #(#init_writes)*
                }
                Ok(end)
            }
        }

        // laid out as its last field is, past its sized ones: as BkeyI is,
        // past its Bkey
        unsafe impl #vs::Unsized for #name {
            type Elem = <#last_ty as #vs::Unsized>::Elem;
            const TAIL: usize = Self::#at + <#last_ty as #vs::Unsized>::TAIL;
            const MIN_BYTES: usize = <Self as #vs::SelfSized>::MIN_BYTES;
            const ALIGN: usize = <Self as #vs::SelfSized>::ALIGN;

            fn from_raw(p: *const u8, bytes: usize) -> *const Self {
                let last = <#last_ty as #vs::Unsized>::from_raw(p.wrapping_add(Self::#at),
                                                                 bytes.saturating_sub(Self::#at));
                ::core::ptr::slice_from_raw_parts(p, (last as *const [()]).len()) as *const Self
            }

            fn from_raw_mut(p: *mut u8, bytes: usize) -> *mut Self {
                let last = <#last_ty as #vs::Unsized>::from_raw_mut(p.wrapping_add(Self::#at),
                                                                     bytes.saturating_sub(Self::#at));
                ::core::ptr::slice_from_raw_parts_mut(p, (last as *mut [()]).len()) as *mut Self
            }
        }
    })
}

/// Whether @item has #[@attr(.., @arg, ..)] - @arg bare, or with arguments of
/// its own: repr(C, align(8)) has C, and align.
fn has_attr(item: &syn::DeriveInput, attr: &str, arg: &str) -> bool {
    item.attrs.iter().filter(|a| a.path().is_ident(attr)).any(|a| {
        a.parse_args_with(Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
            .is_ok_and(|args| args.iter().any(|m| m.path().is_ident(arg)))
    })
}

fn bounded(where_clause: Option<&syn::WhereClause>, tys: &[&syn::Type], tr: TokenStream) -> syn::WhereClause {
    let mut w = where_clause.cloned().unwrap_or_else(|| parse_quote!(where));
    w.predicates.extend(tys.iter().map(|t| -> syn::WherePredicate { parse_quote!(#t: #tr) }));
    w
}

fn no_padding(name: &Ident, tys: &[&syn::Type], what: &str) -> TokenStream {
    let msg = format!("{name}: padding between its fields - it isn't {what}");
    quote!(const _: () = assert!(::core::mem::size_of::<#name>() == 0 #(+ ::core::mem::size_of::<#tys>())*, #msg);)
}

/// Plain for union @name, whose arms are of types @tys: each Plain, and as
/// long as the union - a shorter one, written, leaves the rest of its bytes
/// uninitialized.
fn plain_union(name: &Ident, tys: &[impl ToTokens]) -> TokenStream {
    let msg = format!("{name}: an arm shorter than the union - it isn't Plain");
    plain_impls(name, quote! {
        #(crate::util::vstructs::assert_plain::<#tys>();)*
        #(assert!(::core::mem::size_of::<#tys>() == ::core::mem::size_of::<#name>(), #msg);)*
    })
}

/// The impls, and @checks, a const block of what makes them sound.
fn plain_impls(name: &Ident, checks: TokenStream) -> TokenStream {
    // and Native as itself: a struct reads as a struct. In-kernel, the
    // kernel's own FromBytes and AsBytes - what uaccess's UserSlice reads and
    // writes - whose conditions are Plain's: any bytes are one, every byte is
    // a field's, and no field is a cell
    quote! {
        unsafe impl crate::util::vstructs::Plain for #name {}
        #[cfg(kernel)]
        unsafe impl ::kernel::transmute::FromBytes for #name {}
        #[cfg(kernel)]
        unsafe impl ::kernel::transmute::AsBytes for #name {}
        impl crate::util::vstructs::Native for #name {
            type Native = Self;
            fn to_native(self) -> Self { self }
            fn from_native(n: Self) -> Self { n }
        }
        const _: () = { #checks };
    }
}

/// A View's own methods, which a field's projection can't be named.
const VIEW_METHODS: &[&str] = &["new", "get", "set", "whole", "whole_mut", "project", "as_view", "as_bytes"];

/// #[derive(View)], on a Plain struct: a projection for each field, on View
/// and ViewMut - `v.field()`, a View of the field, until field projections
/// make it `v.field`. Not for fields named `_..`, padding and internals,
/// or a trailing `[T; 0]`: a flexible array is View::as_bytes()'s.
pub(crate) fn derive_view(input: TokenStream) -> Result<TokenStream, String> {
    let def = parse_cstruct(&input)?;
    if def.kind != StructKind::Struct {
        return Err(format!("{}: a View is of a struct", def.name()));
    }
    let name = &def.ident;
    let (mut fields, mut tys) = (Vec::new(), Vec::new());
    for f in &def.fields {
        let field = &f.ident;
        if field.to_string().starts_with('_') || flex_elem(&f.ty).is_some() {
            continue;
        }
        if VIEW_METHODS.iter().any(|m| field == m) {
            return Err(format!("{name}.{field}: a View's own method is named {field} - \
                                its projection would be hidden"));
        }
        fields.push(field);
        tys.push(&f.ty);
    }
    let names: Vec<String> = fields.iter().map(ToString::to_string).collect();
    /* View is the library's: incoherent impls, from the crates above it */
    Ok(quote! {
        impl<'a> crate::util::projections::View<'a, #name> {
            #(#[rustc_allow_incoherent_impl]
              pub fn #fields(&self) -> crate::util::projections::View<'a, #tys> {
                self.project(::core::mem::offset_of!(#name, #fields), #names)
            })*
        }
        impl<'a> crate::util::projections::ViewMut<'a, #name> {
            #(#[rustc_allow_incoherent_impl]
              pub fn #fields(&mut self) -> crate::util::projections::ViewMut<'_, #tys> {
                self.project(::core::mem::offset_of!(#name, #fields), #names)
            })*
        }
    })
}

// ---- Families: a type in each state, X<S> (vstructs/lib.rs' Family) ----

/// A family attribute's arguments: `#[counted(PATH, tail = ..)]`,
/// `#[unsized_vstruct(tail = ..)]`, `#[grown(from = FIELD)]`; `bkey`, for a
/// key's value; and a vstruct's `u64s = ..`, `start = ..`, `entries = ..`.
#[derive(Default)]
struct FamilyArgs {
    /// The one argument that isn't `key = value`: the count, a field or a
    /// field's, FIELD.COUNT.
    count: Option<Vec<Ident>>,
    /// `tail = [E]` or `tail = NAME: [E]`: the tail's name, if it's named,
    /// and E.
    tail: Option<(Option<Ident>, syn::Type)>,
    /// `tail = NAME: X`: the tail is a value, X<S> in the container's state,
    /// at its field NAME - an embedded vstruct, its header there.
    tail_value: Option<(Ident, syn::Type)>,
    /// `from = FIELD`.
    from: Option<Ident>,
    /// `bkey`: a key's value - its btree/bkey/types.rs impls too.
    bkey: bool,
    /// `u64s = PATH[, start = EXPR]`: a vstruct's count of u64s, and where
    /// they start if not past its header - vstruct!()'s.
    u64s: Option<TokenStream>,
    start: Option<TokenStream>,
    /// `bytes = FIELD`: an unsized type's length in bytes, its header's
    /// included - an ioctl reply record's reclen.
    bytes: Option<Ident>,
    /// `entries = E`: what its entries are - its tail a List of them.
    entries: Option<TokenStream>,
    /// `end = FIELD`: where its List ends - at an entry whose FIELD is zero.
    end: Option<Ident>,
}

/// @attr, a family attribute's arguments: an error for one it doesn't take -
/// @takes, of "count", "tail", "from", "bkey", "u64s", "start", "bytes",
/// "entries" and "end" -
/// or one not written as its kind is. The caller names the attribute and the
/// struct.
fn family_args(attr: TokenStream, takes: &[&str]) -> Result<FamilyArgs, String> {
    let mut args = FamilyArgs::default();
    for part in split_commas(attr) {
        let toks: Vec<TokenTree> = part.clone().into_iter().collect();
        let (kind, set) = match toks.as_slice() {
            [] => continue,
            [TokenTree::Ident(k), TokenTree::Punct(eq), v @ ..] if eq.as_char() == '=' => {
                let v: TokenStream = v.iter().cloned().collect();
                match k.to_string().as_str() {
                    "tail" => {
                        let (name, ty) = syn::parse::Parser::parse2(|i: ParseStream<'_>| {
                            let name = match i.peek2(Token![:]) {
                                true => {
                                    let n: Ident = i.parse()?;
                                    i.parse::<Token![:]>()?;
                                    Some(n)
                                }
                                false => None,
                            };
                            Ok((name, i.parse::<syn::Type>()?))
                        }, v.clone()).map_err(|_| format!("tail = [E], NAME: [E] or NAME: X - not tail = {v}"))?;
                        let set = args.tail.is_some() || args.tail_value.is_some();
                        match (name, ty) {
                            (name, syn::Type::Slice(s)) => args.tail = Some((name, *s.elem)),
                            (Some(name), ty) => args.tail_value = Some((name, ty)),
                            (None, _) => return Err(format!("tail = {v}: a value tail is named, NAME: X")),
                        }
                        ("tail", set)
                    }
                    "from" => {
                        let from = syn::parse2(v).map_err(|_| format!("({part}): from = FIELD"))?;
                        ("from", args.from.replace(from).is_some())
                    }
                    "u64s"    => ("u64s", args.u64s.replace(v).is_some()),
                    "start"   => ("start", args.start.replace(v).is_some()),
                    "bytes"   => {
                        let bytes = syn::parse2(v).map_err(|_| format!("({part}): bytes = FIELD"))?;
                        ("bytes", args.bytes.replace(bytes).is_some())
                    }
                    "entries" => ("entries", args.entries.replace(v).is_some()),
                    "end"     => {
                        let end = syn::parse2(v).map_err(|_| format!("({part}): end = FIELD"))?;
                        ("end", args.end.replace(end).is_some())
                    }
                    k => return Err(format!("no argument {k}")),
                }
            }
            [TokenTree::Ident(k)] if k == "bkey" => ("bkey", core::mem::replace(&mut args.bkey, true)),
            _ => {
                let path = syn::parse::Parser::parse2(Punctuated::<Ident, Token![.]>::parse_separated_nonempty,
                                                      part.clone())
                    .map_err(|_| format!("({part}): the count is a field, or a field's, FIELD.COUNT"))?;
                ("count", args.count.replace(path.into_iter().collect()).is_some())
            }
        };
        if !takes.contains(&kind) {
            return Err(format!("doesn't take ({part})"));
        }
        if set {
            return Err(format!("{kind} given twice"));
        }
    }
    Ok(args)
}

/// How long an unsized vstruct is, of its header @h, @head: its `u64s =
/// PATH[, start = EXPR]` - u64s from where its header ends, or past the
/// header it embeds, or from @start - or its `bytes = FIELD`.
fn vstruct_len(name: &Ident, head: &Ident, args: &FamilyArgs) -> Result<TokenStream, String> {
    let vs = vs();
    if let Some(c) = &args.bytes {
        return Ok(quote!(#vs::Count::count(&{ h.#c })));
    }
    let u64s = args.u64s.as_ref().ok_or_else(|| format!("{name}: an unsized vstruct counts itself - u64s = or bytes ="))?;
    let path: Vec<Ident> = syn::parse::Parser::parse2(Punctuated::<Ident, Token![.]>::parse_separated_nonempty,
                                                      u64s.clone())
        .map_err(|_| format!("{name}: u64s = {u64s} - a field, or a field's, FIELD.COUNT"))?
        .into_iter().collect();
    // the count by value: a packed header's field can't be borrowed
    let count = quote!(#vs::Count::count(&{ h.#(#path).* }) * 8);
    Ok(match (&args.start, path.as_slice()) {
        (Some(start), _) => quote!((#start) + #count),
        (None, [_]) => quote!(::core::mem::size_of::<#head>() + #count),
        (None, [hdr, _]) => quote!(::core::mem::offset_of!(#head, #hdr)
                                   + crate::util::vstructs::field_size(|p: #head| p.#hdr) as usize + #count),
        _ => return Err(format!("{name}: u64s = {u64s} - a field, or a field's, FIELD.COUNT")),
    })
}

/// @name's SetLen, from its attribute's `u64s = PATH[, start = EXPR]`: the
/// inverse of vstruct_len()'s length - its count set to what's past where it
/// counts from. None for a `bytes = FIELD` length.
fn vstruct_set_len(name: &Ident, head: &Ident, args: &FamilyArgs) -> Result<TokenStream, String> {
    let vs = vs();
    let Some(u64s) = &args.u64s else { return Ok(quote!()) };
    let path: Vec<Ident> = syn::parse::Parser::parse2(Punctuated::<Ident, Token![.]>::parse_separated_nonempty,
                                                      u64s.clone())
        .map_err(|_| format!("{name}: u64s = {u64s} - a field, or a field's, FIELD.COUNT"))?
        .into_iter().collect();
    let (base, set) = match (&args.start, path.as_slice()) {
        (Some(start), [_]) => (quote!(((#start) as usize)), quote!(h.set_u64s(u64s))),
        (None, [_]) => (quote!(::core::mem::size_of::<#head>()), quote!(h.set_u64s(u64s))),
        (None, [hdr, _]) => (quote!(::core::mem::offset_of!(#head, #hdr)
                                    + #vs::field_size(|p: #head| p.#hdr) as usize),
                             quote!(h.#hdr.set_u64s(u64s))),
        _ => return Err(format!("{name}: u64s = {u64s} - a field, or a field's, FIELD.COUNT")),
    };
    Ok(quote! {
        impl<S: #vs::State> #vs::SetLen for #name<S>
        where
            #name<S>: #vs::SelfSized,
        {
            const MAX_BYTES: usize = (#base).saturating_add(#vs::count_max(|p: #head| p.#(#path).*).saturating_mul(8));

            fn set_len(h: &mut #head, bytes: usize) {
                let u64s = (bytes - (#base)) / ::core::mem::size_of::<u64>();
                #set
            }
        }
    })
}

/// @name's vstruct!(), from its attribute's `u64s = PATH[, start = EXPR]`: an
/// unsized type's, with @head, counted by its header. A `bytes = FIELD`
/// length is vstruct_len()'s alone.
fn vstruct_of(name: &Ident, head: &Ident, args: &FamilyArgs) -> Result<TokenStream, String> {
    let vs = vs();
    if args.start.is_some() && args.u64s.is_none() {
        return Err(format!("{name}: start = without u64s = - it's where the u64s count from"));
    }
    if args.bytes.is_some() && args.u64s.is_some() {
        return Err(format!("{name}: bytes = and u64s = - its length is one or the other"));
    }
    let start = args.start.as_ref().map(|s| quote!(, start = #s));
    let set_len = vstruct_set_len(name, head, args)?;
    let u64s = args.u64s.as_ref().map(|c| quote! {
        #vs::vstruct!(unsized #head, #c #start);

        impl<S: #vs::State> #vs::VStruct for #name<S> {
            fn as_bytes(&self) -> &[u8] {
                Self::as_bytes(self)
            }
        }

        #set_len
    });
    Ok(quote!(#u64s))
}

/// A field of the struct as written, as a state's definition has it, inline:
/// pub only where it's pub and holds no count - not the count, written
/// private or pub(crate), nor an embedded header, Head<..> or an array of
/// them, whose own count it is, nor one of @private, which the family names:
/// a counted type's count. Those read through the definition's Deref to its
/// head, and can't be written: a count changes only through what holds the
/// value.
fn inline_field(f: &FieldDef, private: &[Ident]) -> TokenStream {
    let public = matches!(f.vis, syn::Visibility::Public(_));
    let elem = match &f.ty {
        syn::Type::Array(a) => &*a.elem,
        t => t,
    };
    let vis = (public && generic_arg(elem, "Head").is_none() && !private.contains(&f.ident)).then(|| quote!(pub));
    let (field, ty) = (&f.ident, &f.ty);
    quote!(#vis #field: #ty,)
}

/// The tail of @def, the struct as written of a type whose count is its own,
/// and the fields before it: its trailing [E; 0], or what #[@attr(tail = ..)]
/// says - `[E]`, the states' `_tail`, or `NAME: [E]` - after all of them.
fn own_tail<'a>(def: &'a StructDef, tail: Option<(Option<Ident>, syn::Type)>, attr: &str)
    -> Result<(Ident, syn::Type, &'a [FieldDef]), String>
{
    let name = &def.ident;
    if let Some((tail, elem)) = tail {
        return Ok((tail.unwrap_or_else(|| format_ident!("_tail")), elem, &def.fields[..]));
    }
    let (last, fields) = def.fields.split_last().ok_or_else(|| format!("{name}: #[{attr}] is for a struct with fields"))?;
    let elem = flex_elem(&last.ty).ok_or_else(|| format!("{name}: its last field, {}, isn't a flexible array, \
                                                         [E; 0] - #[{attr}(tail = [E])] says what its tail is",
                                                        last.ident))?;
    Ok((last.ident.clone(), elem.clone(), fields))
}

/// The item's #[repr]s, as written.
fn repr_attrs(def: &StructDef) -> TokenStream {
    let repr = def.attrs.iter().filter(|a| a.path().is_ident("repr"));
    quote!(#(#repr)*)
}

/// @item, its #[repr]s without align(), and the align() they said: the
/// struct of an unsized vstruct's fields, which the type it's the head of -
/// laid out by the #[repr]s as written - aligns. Its fields alone, aligned,
/// would be padded: a packed key's three bytes.
fn take_align(item: TokenStream) -> Result<(TokenStream, Option<syn::Expr>), String> {
    let mut s: syn::ItemStruct = syn::parse2(item).map_err(|e| e.to_string())?;
    let mut align = None;
    for a in s.attrs.iter_mut().filter(|a| a.path().is_ident("repr")) {
        let reprs = a.parse_args_with(Punctuated::<syn::Meta, Token![,]>::parse_terminated)
            .map_err(|e| e.to_string())?;
        let (aligns, kept): (Vec<_>, Vec<_>) = reprs.into_iter().partition(|m| m.path().is_ident("align"));
        if let Some(syn::Meta::List(l)) = aligns.into_iter().next() {
            align = Some(syn::parse2(l.tokens).map_err(|e| e.to_string())?);
        }
        *a = parse_quote!(#[repr(#(#kept),*)]);
    }
    Ok((s.into_token_stream(), align))
}

/// What a state's definition is laid out as, for dst().
struct Shape<'a> {
    /// The item's #[repr]s, as written.
    repr:    TokenStream,
    /// The fields it has inline, at @head's offsets.
    fields:  &'a [FieldDef],
    /// Those the family makes private: a counted type's count.
    private: Vec<Ident>,
    /// What precedes the tail: the struct as written, or a grown type's floor.
    head:    Ident,
    /// What it derefs to, #[repr(transparent)] over @head if not @head
    /// itself: a #[whole] type's X<Whole>, where X's methods are.
    deref:   Ident,
    /// After the fields: @tail, a slice of @elem - or a List of @list's
    /// entries, in its state, over @elem, ending where @end's FIELD is zero
    /// if not at the end; or @value, a value in its state, its tail ours.
    tail:    Ident,
    elem:    syn::Type,
    list:    Option<TokenStream>,
    end:     Option<Ident>,
    value:   Option<syn::Type>,
    /// Where the tail starts, if not where the head ends: inside it, the
    /// head being the struct as written, rounded up into the tail's first
    /// bytes - a key value's (#[whole(tail = ..)]).
    tail_at: Option<TokenStream>,
    /// Its alignment, if more than @head's: an unsized vstruct's, which
    /// its #[repr] says and its head - its fields alone - can't be padded to.
    align:   Option<syn::Expr>,
}

/// A type in place, @ty<S> - in every state laid out alike - as @shape: a
/// DST, its fields inline, those that hold a count private (inline_field()),
/// then its tail.
///
/// Its fields are its head's, at the head's offsets - asserted - so it derefs
/// to the head: reads, and the head's methods, written once there. Its own
/// fields that hold a count are private, and it's unsized, so it can't be
/// assigned or swapped whole. Its impls are vstruct_family!(dst ..)'s. @doc
/// is its own; @methods, more of them.
fn dst(ty: &Ident, doc: &str, shape: &Shape<'_>, methods: TokenStream) -> TokenStream {
    let vs = vs();
    let (decl, params, args, state) = (quote!(<S: #vs::State = #vs::Validated>), quote!(S: #vs::State),
                                       quote!(<S>), quote!(_state: ::core::marker::PhantomData<S>,));
    let Shape { repr, fields, private, head, deref, tail, elem, list, end, value, tail_at, align } = shape;
    let end_ty = crate::tokens::derived(ty, "end");
    let tail_ty = match (list, end, value) {
        (Some(e), Some(_), _) => quote!(#vs::List<#e<S>, S, #end_ty>),
        (Some(e), None, _)    => quote!(#vs::List<#e<S>, S>),
        (_, _, Some(v))       => quote!(#v<S>),
        _                     => quote!([#elem]),
    };
    // a List's words are u64s, at its container's offset: say so, and that an
    // entry asks for no more alignment than they have
    let list_impls = list.as_ref().map(|e| {
        let (head_msg, at_msg, entry_msg) = (
            format!("{ty}: its entries' List is of u64s - its head, where it starts, 8 aligned"),
            format!("{ty}: its entries' List starts on a u64"),
            format!("{ty}: its entries are aligned to more than its List's u64s"));
        let ends = end.as_ref().map(|field| quote! {
            #[doc(hidden)]
            #[allow(non_camel_case_types)]
            pub struct #end_ty;

            // C's for_each: the entries up to the first whose field is zeroes -
            // or the List's padding, too short to be one: its entries are
            // counted in bytes, not u64s, and C reads only the field, zeroes,
            // there
            impl<S: #vs::State> #vs::ListEnd<#e<S>> for #end_ty {
                #[inline]
                fn ends(e: &#e<S>) -> bool {
                    #vs::plain_bytes(&{ e.#field }).iter().all(|&b| b == 0)
                }

                #[inline(always)]
                fn padding(rest: &[u8]) -> bool {
                    rest.len() < <#e<S> as #vs::SelfSized>::MIN_BYTES
                }
            }
        });
        quote! {
            #ends

            const _: () = {
                assert!(<#ty as #vs::Unsized>::ALIGN == 8, #head_msg);
                assert!(<#ty as #vs::Unsized>::TAIL % 8 == 0, #at_msg);
                assert!(<#e<#vs::Validated> as #vs::Unsized>::ALIGN <= 8, #entry_msg);
            };
        }
    });
    // a value tail's own tail is ours, past its header: TAIL is where that
    // starts, and the bytes are a value Unvalidated only where its are
    let (inner_tail, plain_where) = match value {
        Some(v) => (quote!(<#v as #vs::Unsized>::TAIL), quote!(where #v<#vs::Unvalidated>: #vs::Plain)),
        None    => (quote!(0usize), quote!()),
    };
    let tail_at = tail_at.clone().unwrap_or_else(|| quote!(::core::mem::size_of::<#head>()));
    let align = match align {
        Some(n) => quote!(#vs::align_max(::core::mem::align_of::<#head>(), #n)),
        None    => quote!(::core::mem::align_of::<#head>()),
    };
    let plain_fields = fields.iter().map(|f| {
        let ty = &f.ty;
        quote!(#vs::assert_plain::<#ty>();)
    });
    let inline = fields.iter().map(|f| inline_field(f, private));
    let offsets = fields.iter().map(|f| {
        let field = &f.ident;
        let msg = format!("{ty}.{field}: not at {head}'s offset");
        quote!(assert!(::core::mem::offset_of!(#ty, #field) == ::core::mem::offset_of!(#head, #field), #msg);)
    });
    let tail_start = match fields.last() {
        Some(l) => {
            let (field, fty) = (&l.ident, &l.ty);
            quote!(::core::mem::offset_of!(#ty, #field) + ::core::mem::size_of::<#fty>())
        }
        None => quote!(0usize),
    };
    let sizes = fields.iter().map(|f| {
        let fty = &f.ty;
        quote!(::core::mem::size_of::<#fty>())
    });
    let pad_msg = format!("{ty}: padding between its fields - its bytes aren't all its fields'");
    let tail_msg = format!("{ty}: its tail starts where its fields end, at TAIL");
    quote! {
        #[doc = #doc]
        #repr
        #[allow(non_camel_case_types)]
        pub struct #ty #decl {
            #state
            #(#inline)*
            pub #tail: #tail_ty,
        }

        crate::vstruct_family!(dst [#params] #ty #args, #head, #deref, #elem, #tail_at, #align);

        // its head's fields and its tail each Plain, asserted below: any bytes
        // are one Unvalidated, what bytes from outside are
        unsafe impl #vs::Plain for #ty<#vs::Unvalidated> #plain_where {}

        const _: () = {
            #(#plain_fields)*
            #(#offsets)*
            assert!(#tail_start == 0 #(+ #sizes)*, #pad_msg);
            // its tail starts at TAIL - where its head ends, or inside it:
            // from_raw()'s length counts on it - and right after its fields,
            // so as_bytes() reads no padding
            assert!(#tail_start + #inner_tail == <#ty as #vs::Unsized>::TAIL, #tail_msg);
        };

        #list_impls

        #methods
    }
}

/// @name's family, @name_family - its definition in place, @in_place<S>,
/// and its Whole. Every family has @name_unvalidated and @name_validated -
/// @in_place in each state, an alias where it isn't the name itself - so a
/// container's ArmOf impls can name each state's: concrete types, not
/// projections.
fn family(name: &Ident, in_place: &Ident, whole: &TokenStream) -> TokenStream {
    let vs = vs();
    let fam = crate::tokens::derived(name, "family");
    let aliases = ["Unvalidated", "Validated"].into_iter()
        .map(|st| (crate::tokens::derived(name, &st.to_lowercase()), format_ident!("{st}")))
        .filter(|(alias, _)| alias != in_place)
        .map(|(alias, st)| quote! {
            #[allow(non_camel_case_types)]
            pub type #alias = #in_place<#vs::#st>;
        });
    quote! {
        #[doc(hidden)]
        #[allow(non_camel_case_types)]
        pub struct #fam;

        impl #vs::Family for #fam {
            type InPlace<S: #vs::InPlace> = #in_place<S>;
            type Whole = #whole;
        }

        #(#aliases)*
    }
}

/// A #[members] field's members on each of @defs too - a family's definitions
/// in place, with its fields inline, each `[impl generics] type`: their Deref
/// to the struct as written can't reach its setters.
fn members_on(name: &Ident, fields: &[FieldDef], defs: &[TokenStream]) -> Result<TokenStream, String> {
    let mut out = TokenStream::new();
    for f in fields.iter().filter(|f| f.bitfield) {
        if let Some(fwd) = crate::bitfield::members_forwarder(name, f)? {
            let field = &f.ident;
            out.extend(defs.iter().map(|d| quote!(#fwd!(#d, #field);)));
        }
    }
    Ok(out)
}

/// The family of a type whose count is its own - an unsized vstruct's, a
/// #[counted] type's: its states are laid out alike, as @shape, so X<S> is
/// its definition in each - Unvalidated, bytes from outside, its count
/// checked against them; Validated, its count trusted, validate's; and
/// Validated its Whole, the header never having grown.
fn own_count_family(name: &Ident, shape: &Shape<'_>, len: TokenStream) -> Result<TokenStream, String> {
    let vs = vs();
    let doc = format!(" {name}, in state S - Validated unless named: its fields - those that\n \
                       hold a count private - then its tail, as long as its count says, so\n \
                       a reference to one reaches every byte of it and none past. It\n \
                       derefs to its head, Head<{name}>, to read. Unvalidated, it's bytes\n \
                       from outside - off a device, from the kernel - its count checked\n \
                       against them when it's made.");
    let mut out = dst(name, &doc, shape, TokenStream::new());
    let head = &shape.head;
    out.extend(quote!(crate::vstruct_family!(unsized #name, #head, |h| #len);));
    out.extend(members_on(name, shape.fields, &[quote!([<S: #vs::State>] #name<S>)])?);
    out.extend(family(name, name, &quote!(#name<#vs::Validated>)));
    Ok(out)
}

/// #[unsized_vstruct]: an unsized vstruct's family (vstructs/lib.rs'
/// Family), from the struct as written.
///
/// The item is the header, renamed X_head, with #[type_name(X)]: Head<X>.
/// X<S> is the type in state S, Validated unless named: a DST, the header
/// and then its tail, as long as its count says - which derefs to the
/// header, where its fields and methods are, written once. Its header never
/// grew: Validated is whole.
///
/// The tail is the item's trailing flexible array, `NAME: [E; 0]` - X's is
/// `NAME: [E]` - or, where the header doesn't end in one, what the attribute
/// says: `tail = [E]`, X's `_tail`, the raw rest - a superblock field's, past
/// its header - or `tail = NAME: [E]`, an array X calls NAME; or `tail = NAME:
/// Y`, its last field, the header of Y, an unsized vstruct embedded: the tail
/// is Y<S>, in X's state - a btree node's, its bset.
///
/// `u64s = PATH[, start = EXPR]` is its count, vstruct!()'s; `bytes = FIELD`,
/// its length in bytes, its header's included, FIELD private in each state's
/// definition as a #[counted] count is; `entries = E`, what its entries
/// are, with `tail =`: its tail a List of them - and `end = FIELD`, where the List
/// ends if not at its end: at an entry whose FIELD is zero.
pub(crate) fn unsized_vstruct(attr: TokenStream, item: TokenStream) -> Result<TokenStream, String> {
    let def = parse_cstruct(&item)?;
    let name = &def.ident;
    let last = def.fields.last().ok_or_else(|| format!("{name}: an unsized vstruct has fields"))?;
    let args = family_args(attr, &["tail", "u64s", "start", "bytes", "entries", "end"])
        .map_err(|e| format!("{name}: {e}"))?;
    let written = crate::tokens::derived(name, "head");
    let vstruct = vstruct_of(name, &written, &args)?;
    let len = vstruct_len(name, &written, &args)?;
    let private = args.bytes.iter().cloned().collect();
    let list = args.entries.clone();
    let (tail, elem, fields, value, tail_at) = match (&list, args.tail, args.tail_value) {
        (Some(_), Some(tail), None) => {
            let (tail, elem, fields) = own_tail(&def, Some(tail), "unsized_vstruct")?;
            (tail, elem, fields, None, None)
        }
        (Some(_), None, None) => return Err(format!("{name}: entries = without tail = - its entries are in its \
                                                     tail")),
        (Some(_), _, _) => return Err(format!("{name}: entries = and a value tail - its entries are its tail")),
        (None, None, Some((tail, v))) => {
            let (field, fields) = def.fields.split_last().expect("fields, checked above");
            if field.ident != tail {
                return Err(format!("{name}: tail = {tail}: X, but its last field is {} - a value tail is \
                                    its last field, its header", field.ident));
            }
            let vs = vs();
            let (elem, at) = (parse_quote!(<#v as #vs::Unsized>::Elem),
                              quote!(::core::mem::offset_of!(#written, #tail) + <#v as #vs::Unsized>::TAIL));
            (tail, elem, fields, Some(v), Some(at))
        }
        (None, tail, _) => {
            let (tail, elem, fields) = own_tail(&def, tail, "unsized_vstruct")?;
            (tail, elem, fields, None, None)
        }
    };
    let last = &last.ident;
    if args.end.is_some() && list.is_none() {
        return Err(format!("{name}: end = without entries = - it's where its entries end"));
    }
    let (item, align) = take_align(item)?;
    let shape = Shape { repr: repr_attrs(&def), fields, private, head: written.clone(),
                        deref: written.clone(), tail, elem, list, end: args.end, value, tail_at, align };

    let mut out = rename_struct(item, &def, &written)?;
    let msg = format!("{name}: its tail starts where its header ends");
    out.extend(quote! {
        const _: () = {
            // the struct as written ends at its last field - its flexible
            // array, or an embedded vstruct's header, which ends where that
            // one's tail starts
            assert!(::core::mem::offset_of!(#written, #last) + crate::util::vstructs::field_size(
                        |p: #written| p.#last) as usize
                    == ::core::mem::size_of::<#written>(),
                    #msg);
        };
    });
    out.extend(own_count_family(name, &shape, len)?);
    out.extend(vstruct);

    // a List counted in u64s by a field of its own, from where its header
    // ends: edited as a Vec is, by what holds it
    let count = args.u64s.as_ref().and_then(|c| syn::parse2::<Ident>(c.clone()).ok());
    if let (Some(e), Some(_), None) = (&shape.list, count, &args.start) {
        let (vs, tail) = (vs(), &shape.tail);
        out.extend(quote! {
            #[cstruct_macros::incoherent]
            impl<B: #vs::dst_room::Storage> #vs::dst_room::DstRoomIn<#name<#vs::Validated>, B> {
                /// The entries @keep says to, in order, moved down, the rest
                /// dropped: Vec::retain(), its count following - its room's
                /// zeroes past them.
                pub fn retain(&mut self, keep: impl FnMut(&#e<#vs::Validated>) -> bool) {
                    let kept = (**self).#tail.retain_front(keep);
                    (**self).set_u64s(kept / ::core::mem::size_of::<u64>());
                }
            }
        });
    }
    Ok(out)
}

/// #[counted], #[counted(PATH)], #[counted(PATH, tail = ..)]: the family of a
/// type that's a header and an array it counts in elements - an ioctl's
/// reply, a replicas usage record. Not a vstruct: no u64s, no entries to
/// walk; its tail is just the array.
///
/// PATH is the count, as vstruct!'s is - a field, or a field of one it
/// embeds (r.nr_devs) - and nr_entries if not named, the convention. Its
/// first field holds the count, so that's private in each state's
/// definition; the head keeps it as written, so a header can still be
/// built standalone. The array is the item's trailing [E; 0], or what the
/// attribute says - as #[unsized_vstruct]'s, `tail = [E]`, the states'
/// `_tail`, or `tail = NAME: [E]`, a field of a field the states call NAME.
///
/// The head gets CountedHead: the way to its definitions from what holds its
/// bytes, and the count, for what has the head apart from its array.
pub(crate) fn counted(attr: TokenStream, item: TokenStream) -> Result<TokenStream, String> {
    let vs = vs();
    let def = parse_cstruct(&item)?;
    let name = &def.ident;
    let written = crate::tokens::derived(name, "head");

    let args = family_args(attr, &["count", "tail"]).map_err(|e| format!("{name}: {e}"))?;
    if args.tail_value.is_some() {
        return Err(format!("{name}: #[counted(tail = NAME: X)] - a counted type's tail is an array"));
    }
    let count = args.count.unwrap_or_else(|| vec![format_ident!("nr_entries")]);
    let count_field = &count[0];
    if !def.fields.iter().any(|f| f.ident == *count_field) {
        let count = quote!(#(#count).*);
        return Err(format!("{name}: #[counted({count})], but {name} has no field {count_field} - \
                            name its count, #[counted(FIELD)] or #[counted(FIELD.COUNT)]"));
    }

    // the array: a trailing [E; 0], or a field of a field - after the head,
    // where dst() asserts its tail starts
    let named = args.tail.is_some();
    let (tail, elem, fields) = own_tail(&def, args.tail, "counted")?;
    let tail_at = match named {
        true => quote!(::core::mem::size_of::<#written>()),
        false => quote!(::core::mem::offset_of!(#written, #tail)),
    };
    let shape = Shape { repr: repr_attrs(&def), fields, private: vec![count_field.clone()], head: written.clone(),
                        deref: written.clone(), tail, elem: elem.clone(), list: None, end: None, value: None,
                        tail_at: None, align: None };

    let mut out = rename_struct(item, &def, &written)?;
    let msg = format!("{name}: its elements aren't a whole number of its alignment");
    let count_path = quote!(#(#count).*);
    out.extend(quote! {
        impl<S: #vs::State> #vs::FlexArray for #name<S> {
            type Elem = #elem;

            fn nr(&self) -> usize {
                // the count by value: a packed header's field can't be borrowed
                #vs::Count::count(&{ (**self).#count_path })
            }
        }

        impl<S: #vs::State> #vs::VStruct for #name<S> {
            fn as_bytes(&self) -> &[u8] {
                Self::as_bytes(self)
            }
        }

        impl #vs::CountedHead for #written {
            type Of<S: #vs::State> = #name<S>;

            #[inline]
            fn nr(&self) -> usize {
                // the count by value: a packed header's field can't be borrowed
                #vs::Count::count(&{ self.#count_path })
            }
        }

        // a reference as long as its count says is a whole number of its
        // alignment only if its elements are: else it claims bytes past it
        const _: () = assert!(::core::mem::size_of::<#elem>() % ::core::mem::align_of::<#written>() == 0, #msg);

        // zeroed, its head is zeroes - a count of none - and its elements
        // zeroes too, if they're as long as that's held
        unsafe impl<S: #vs::State> ::pin_init::Zeroable for #name<S>
        where
            #name<S>: #vs::DstHead + #vs::FlexArray,
            <#name<S> as #vs::DstHead>::Head: ::pin_init::Zeroable,
            <#name<S> as #vs::FlexArray>::Elem: ::pin_init::Zeroable,
        {}
    });
    let msg = format!("{name}: padding past its head, which a length would count as elements");
    let set_msg = format!("{name}: a length its {count_path} can't say");
    out.extend(quote! {
        impl<S: #vs::State> #vs::SetLen for #name<S> {
            const MAX_BYTES: usize = (#tail_at).saturating_add(
                #vs::count_max(|p: #written| p.#count_path).saturating_mul(::core::mem::size_of::<#elem>()));

            fn set_len(h: &mut #written, bytes: usize) {
                const { assert!(#tail_at == ::core::mem::size_of::<#written>(), #msg) };
                h.#count_path = #vs::Count::from_count((bytes - (#tail_at)) / ::core::mem::size_of::<#elem>())
                    .expect(#set_msg);
            }
        }
    });
    let len = quote!((#tail_at) + #vs::Count::count(&{ h.#count_path }) * ::core::mem::size_of::<#elem>());
    out.extend(own_count_family(name, &shape, len)?);
    Ok(out)
}

/// #[grown(from = FIELD)]: the family of a type that grew between format
/// versions, from the struct as written - FIELD the first field a valid
/// value may lack, written by a version from before it.
///
/// X<S> is a generic struct over its definition in state S. X<Whole> - X -
/// is the whole struct, every field a field: the item, renamed X_whole with
/// #[type_name(X)]. X_floor is the fields before FIELD, every valid
/// value's. X<Validated> - Unvalidated too, as the cast checks the floor - is
/// a value in place, a DST: the floor's fields, then the bytes there are, at
/// exactly the value's length; it derefs to the floor, to read. A field from
/// FIELD on is a getter, zero past the end; a Validated one's whole() is all
/// of it, X, if it's all there.
pub(crate) fn grown(attr: TokenStream, item: TokenStream) -> Result<TokenStream, String> {
    let def = parse_cstruct(&item)?;
    let name = def.name();
    let args = family_args(attr, &["from", "bkey"]).map_err(|e| format!("{name}: {e}"))?;
    let from = args.from.as_ref()
        .ok_or_else(|| format!("{name}: #[grown(from = FIELD)], FIELD the first field an older \
                                version's value may lack"))?;
    let at = def.fields.iter().position(|f| f.ident == *from)
        .ok_or_else(|| format!("{name}: #[grown(from = {from})], but {name} has no field {from}"))?;
    if at == 0 {
        return Err(format!("{name}: #[grown(from = {from})]: every valid value has at least one field"));
    }
    sized_family(&def, item, Some((from, at)), None, args.bkey)
}

/// #[whole]: the family of a type every valid value of which has all of it -
/// validate rejects one shorter - though it may be longer, written by a
/// version since: a superblock section or journal entry of fixed fields.
///
/// X<S> is a generic struct over its definition in state S. X<Whole> - X -
/// is the struct: the item, renamed X_whole with #[type_name(X)].
/// X<Validated> and X<Unvalidated> are a value in place, a DST: X's fields,
/// those that hold a count private, then the bytes past them there are, at
/// exactly the value's length; it derefs to X, to read, and X's methods.
///
/// Or `#[whole(tail = NAME: [E])]`: the struct ends in NAME: [E; 0] - and
/// perhaps other zero-length arrays, other names for where it starts - a
/// header and the array after it: a key value, its length the key's. The
/// tail is NAME, from where the struct has it: inside the struct, if align
/// rounds the struct up into the array's first bytes - bch_inode's fields end
/// at 14, its size is 16 - which the deref to the struct reaches, a value
/// being no shorter than that.
///
/// Or `tail = NAME: [u8]`, over any zero-length array: the bytes from where
/// it starts, for a tail that's more than that array - bch_stripe's
/// pointers, then checksums and sector counts its header sizes.
///
/// With a tail of u64s, `entries = E`: what its entries are, from where its
/// fields end to the value's end - its tail, not written, a List of them; and
/// `end = FIELD`, where the List ends if not at the value's end: at an entry
/// whose FIELD is zero.
pub(crate) fn whole(attr: TokenStream, item: TokenStream) -> Result<TokenStream, String> {
    let def = parse_cstruct(&item)?;
    let name = def.name();
    let args = family_args(attr, &["tail", "bkey", "entries", "end"]).map_err(|e| format!("{name}: {e}"))?;
    if args.tail_value.is_some() {
        return Err(format!("{name}: #[whole(tail = NAME: X)] - a whole type's tail is an array"));
    }
    if args.entries.is_some() && args.tail.is_none() {
        return Err(format!("{name}: #[whole(entries = ..)] without tail = - its entries are in its tail"));
    }
    let words: syn::Type = parse_quote!(u64);
    let list = match (&args.entries, &args.tail) {
        (Some(e), Some((_, elem))) if *elem == words => Some((e.clone(), args.end.clone())),
        (Some(_), _) => return Err(format!("{name}: #[whole(entries = ..)] with a tail that isn't [u64] - \
                                            its entries are a List of u64s")),
        (None, _) if args.end.is_some() => return Err(format!("{name}: end = without entries = - it's where \
                                                               its entries end")),
        (None, _) => None,
    };
    let tail = match args.tail {
        None => None,
        Some((None, _)) => return Err(format!("{name}: #[whole(tail = NAME: [E])] - the tail is the struct's last \
                                               field, NAME: [E; 0], named")),
        Some((Some(tail), _)) if list.is_some() => {
            if def.fields.iter().any(|f| f.ident == tail) {
                return Err(format!("{name}: #[whole(entries = ..)] and a field {tail} - its entries are its \
                                    tail, after its fields, not written"));
            }
            Some((tail, words, list))
        }
        Some((Some(tail), elem)) => {
            let at = def.fields.iter().position(|f| f.ident == tail)
                .ok_or_else(|| format!("{name}: #[whole(tail = {tail}: ..)], but it has no field {tail}"))?;
            // [E; 0] - or any zero-length array, for a tail of bytes
            let bytes: syn::Type = parse_quote!(u8);
            match flex_elem(&def.fields[at].ty) {
                Some(e) if *e == elem || elem == bytes => {}
                _ => {
                    let elem = quote!(#elem);
                    return Err(format!("{name}: #[whole(tail = {tail}: [{elem}])], but its field {tail} \
                                        isn't [{elem}; 0]"));
                }
            }
            // after it, only other names for where it starts
            for f in &def.fields[at + 1..] {
                if flex_elem(&f.ty).is_none() {
                    return Err(format!("{name}.{}: after the tail, {tail}, a field that isn't a \
                                        zero-length array - another name for its start", f.ident));
                }
            }
            Some((tail, elem, list))
        }
    };
    sized_family(&def, item, None, tail, args.bkey)
}

/// #[grown] and #[whole]: the family of sized struct @def, written @item -
/// @grew, the first field an older version's value may lack and its index,
/// if it grew.
///
/// Both have X_whole, the struct as written, every field inline - Whole -
/// and X_validated<S>, a value in place in state S, generic over it.
fn sized_family(def: &StructDef, item: TokenStream, grew: Option<(&Ident, usize)>,
                tail: Option<(Ident, syn::Type, Option<(TokenStream, Option<Ident>)>)>, bkey: bool)
    -> Result<TokenStream, String>
{
    let vs = vs();
    let name = &def.ident;
    // A key's value: what a mutable copy of a key read as one is - and a
    // grown type's struct, had by value
    let bkey_impls = match (bkey, grew) {
        (false, _) => quote!(),
        (true, None) => quote! {
            // SAFETY: every valid value has its head
            unsafe impl crate::btree::bkey::MutBkey for #name<#vs::Validated> {
                type Mut = Self;
                const MIN_BYTES: usize = 0;
            }
        },
        (true, Some(_)) => quote! {
            // SAFETY: Plain, as #[grown] requires: no padding, any bytes a value
            unsafe impl crate::btree::bkey::BkeyWhole for #name {}

            // SAFETY: a BkeyWhole, its key whole
            unsafe impl crate::btree::bkey::MutBkey for #name<#vs::Validated> {
                type Mut = #name;
                const MIN_BYTES: usize = ::core::mem::size_of::<crate::btree::bkey::BkeyI<#name>>();
            }
        },
    };
    // and a key holding one in place is as long as its header says
    let bkey_impls = match bkey {
        false => bkey_impls,
        true => quote! {
            #bkey_impls
            crate::btree::bkey::key_self_sized!([] #name<#vs::Validated>);
            crate::btree::bkey::key_self_sized!([] #name<#vs::Unvalidated>);
        },
    };
    // The struct as written, renamed X_whole: X<Whole>'s representation
    let written = crate::tokens::derived(name, "whole");
    // A value in place, as long as what holds it says: for a grown type the
    // floor and the bytes there are; else all of its fields, then the bytes
    // past them
    let ty = crate::tokens::derived(name, "validated");
    let derives = derive_names(def);
    // X is generated: a derive vstruct_family! doesn't forward would be
    // X_whole's alone, out of X's reach. Ours of the struct as written are
    // X_whole's
    let of_whole = ["MaybeZeroable", "BitfieldMembers"];
    if let Some(d) = derives.iter()
        .find(|d| !of_whole.iter().chain(WHOLE_DERIVES).any(|w| d == w)) {
        return Err(format!("{name}: #[derive({d})], but {name} - {name}<Whole> - is generated, and has \
                            only the derives it forwards to X<Whole>: {}", WHOLE_DERIVES.join(", ")));
    }
    let is_plain = derives.iter().any(|d| d == "Plain");
    let fl = crate::tokens::derived(name, "floor");

    let mut out = rename_struct(item, def, &written)?;
    let (shape, methods, doc, generic_doc) = match grew {
        None => whole_in_place(def, &written, tail),
        Some((from, at)) => {
            if !is_plain {
                return Err(format!("{name}: #[grown] without Plain - the struct is a value in place, every \
                                    byte of it read, so it can't have padding"));
            }
            let (floor, later) = def.fields.split_at(at);
            out.extend(floor_struct(name, &fl, &written, floor, from));
            grown_in_place(name, &fl, &ty, &written, floor, later)?
        }
    };
    out.extend(dst(&ty, &doc, &shape, methods));
    // a grown type's in place definition derefs to the floor: a floor
    // #[members] field's getters there, its setters on the definition
    let defs = [quote!([] #fl), quote!([<S: #vs::State>] #ty<S>)];
    out.extend(members_on(name, shape.fields, if grew.is_some() { &defs } else { &defs[1..] })?);
    out.extend(family(name, &ty, &quote!(#written)));
    out.extend(quote! {
        // edited in place only if it's Plain - padding would be written over
        // its tail
        impl crate::util::vstructs::SizedArm for #written {
            const WRITABLE: bool = #is_plain;
        }

        // what holds one - its key, its union - says how long it is
        impl<S: #vs::InPlace> #vs::SetLen for #name<S> {
            const MAX_BYTES: usize = usize::MAX;

            fn set_len(_: &mut Self::Head, _: usize) {}
        }
    });
    // X<S>: Whole, the struct, with the value traits it derives that are
    // X<Whole>'s too; in place, the DST
    let fam = crate::tokens::derived(name, "family");
    let x_derives = derives.iter().filter(|d| WHOLE_DERIVES.iter().any(|w| d == w));
    out.extend(quote! {
        crate::vstruct_family!(sized #name, #fam, #ty, #written, #generic_doc, [#(#x_derives),*]);
    });
    if grew.is_some() {
        // all of it is a value in place, every field there: X's methods, on
        // X<Validated>, are the struct's too
        out.extend(quote! {
            impl ::core::ops::Deref for #written {
                type Target = #name<#vs::Validated>;
                #[inline]
                fn deref(&self) -> &Self::Target {
                    // SAFETY: all of its bytes - Plain, each a field's - which a value in
                    // place is as long as
                    unsafe { &*<Self::Target as #vs::Unsized>::from_raw(
                        (self as *const Self).cast(), ::core::mem::size_of::<Self>()) }
                }
            }

            impl ::core::ops::DerefMut for #written {
                #[inline]
                fn deref_mut(&mut self) -> &mut Self::Target {
                    // SAFETY: as deref()'s
                    unsafe { &mut *<Self::Target as #vs::Unsized>::from_raw_mut(
                        (self as *mut Self).cast(), ::core::mem::size_of::<Self>()) }
                }
            }
        });
    }
    out.extend(bkey_impls);
    Ok(out)
}

/// A #[whole] type's value in place: every valid value has all of it - its
/// fields, then @tail, from where the struct has it, or the bytes past them.
/// Its Shape, its methods, its doc and X<S>'s.
fn whole_in_place<'a>(def: &'a StructDef, written: &Ident, tail: Option<(Ident, syn::Type, Option<(TokenStream, Option<Ident>)>)>)
    -> (Shape<'a>, TokenStream, String, String)
{
    let name = &def.ident;
    let (fields, tail_name, elem, list, tail_at, doc) = match tail {
        Some((t, e, list)) => {
            let at = def.fields.iter().position(|f| f.ident == t);
            let tail_at = at.map(|_| quote!(::core::mem::offset_of!(#written, #t)));
            let doc = format!(" {name} in place: its fields - those that hold a count private -\n \
                               then {t}, from where the struct has it, as long as the value is. It\n \
                               derefs to the struct as written, to read.");
            (&def.fields[..at.unwrap_or(def.fields.len())], t.clone(), e, list, tail_at, doc)
        }
        None => {
            let doc = format!(" {name} in place: its fields - those that hold a count private - then\n \
                               the bytes past them there are, written by a version since, at\n \
                               exactly the value's length. It derefs to the struct as written, to\n \
                               read.");
            (&def.fields[..], format_ident!("_rest"), parse_quote!(u8), None, None, doc)
        }
    };
    // In place it derefs to the struct as written, its definition, which
    // reads the same in any state; a Whole one, every field a field, is a
    // Validated one's alone
    let (list, end) = list.map_or((None, None), |(e, end)| (Some(e), end));
    let shape = Shape { repr: repr_attrs(def), fields, private: Vec::new(), head: written.clone(),
                        deref: written.clone(), tail: tail_name, elem, list, end, value: None, tail_at,
                        align: None };
    let vs = vs();
    let methods = match derive_names(def).iter().any(|d| d == "Clone") {
        true => quote! {
            impl #name<#vs::Validated> {
                /// All of it, by value: every valid one has all of its fields.
                pub fn to_whole(&self) -> #name {
                    let w: &#written = self;
                    #name { _state: ::core::marker::PhantomData, repr: w.clone() }
                }
            }
        },
        false => TokenStream::new(),
    };
    let generic_doc = format!(" {name}, in state S - Whole unless named: the struct, every field a field.\n \
                               Validated or Unvalidated, a value in place - all its fields, then\n \
                               the bytes past them a version since wrote, at the value's length.");
    (shape, methods, doc, generic_doc)
}

/// A #[grown] type's floor, @fl: @floor, the fields before @from, at
/// @written's offsets.
fn floor_struct(name: &Ident, fl: &Ident, written: &Ident, floor: &[FieldDef], from: &Ident) -> TokenStream {
    let floor_fields = floor.iter().map(|f| {
        let (field, fty) = (&f.ident, &f.ty);
        quote!(pub #field: #fty,)
    });
    let floor_tys: Vec<&syn::Type> = floor.iter().map(|f| &f.ty).collect();
    let floor_offsets = floor.iter().map(|f| {
        let field = &f.ident;
        quote!(assert!(::core::mem::offset_of!(#fl, #field) == ::core::mem::offset_of!(#written, #field));)
    });
    let floor_doc = format!(" {name}'s floor: the fields every valid one has - all it had before\n \
                             it grew, from {from} on.");
    let floor_msg = format!("{name}: its floor ends where {from} starts");
    let mut out = quote! {
        #[doc = #floor_doc]
        #[repr(C)]
        #[derive(Clone, Copy)]
        #[allow(non_camel_case_types)]
        pub struct #fl {
            #(#floor_fields)*
        }
    };
    out.extend(plain(fl, &floor_tys));
    out.extend(quote! {
        const _: () = {
            #(#floor_offsets)*
            assert!(::core::mem::size_of::<#fl>() == ::core::mem::offset_of!(#written, #from), #floor_msg);
        };
    });
    out
}

/// A #[grown] type's value in place, @ty: @floor's fields, then the bytes
/// there are - @later's fields getters, zero past the end. Its Shape, its
/// methods, its doc and X<S>'s.
fn grown_in_place<'a>(name: &Ident, fl: &Ident, ty: &Ident, written: &Ident, floor: &'a [FieldDef],
                      later: &[FieldDef])
    -> Result<(Shape<'a>, TokenStream, String, String), String>
{
    let vs = vs();
    const METHODS: &[&str] = &["whole", "whole_mut", "as_bytes", "as_bytes_mut"];
    let mut getters = TokenStream::new();
    for f in later {
        let (field, fty) = (&f.ident, &f.ty);
        if METHODS.iter().any(|m| field == m) {
            return Err(format!("{name}.{field}: {ty}'s own method is named {field} - its getter \
                                would be hidden"));
        }
        let doc = format!(" {field}, or zero where the value ends before it: one written\n before {name} had it.");
        let field_mut = format_ident!("{field}_mut");
        let doc_mut = format!(" {field}, to edit: None where the value ends before it.");
        getters.extend(quote! {
            #[doc = #doc]
            pub fn #field(&self) -> #fty {
                #vs::read_past::<#fty>(&self._rest,
                    ::core::mem::offset_of!(#written, #field) - ::core::mem::size_of::<#fl>())
            }

            #[doc = #doc_mut]
            pub fn #field_mut(&mut self) -> Option<&mut #fty> {
                let at = ::core::mem::offset_of!(#written, #field) - ::core::mem::size_of::<#fl>();
                #vs::cast_plain_mut(self._rest.get_mut(at..at + ::core::mem::size_of::<#fty>())?)
            }
        });
    }

    // whole() is Validated's: all of an Unvalidated one is still Unvalidated
    let methods = quote! {
        impl<S: #vs::State> #ty<S> {
            #getters
        }

        impl #name<#vs::Validated> {
            /// All of it, if it's all there - every field a field.
            pub fn whole(&self) -> Option<&#name> {
                // SAFETY: X is #[repr(transparent)] over X_whole
                #vs::cast_plain::<#written>(self.as_bytes())
                    .map(|w| unsafe { &*(w as *const #written as *const #name) })
            }

            /// whole(), to edit.
            pub fn whole_mut(&mut self) -> Option<&mut #name> {
                self.whole()?;
                Some(unsafe { &mut *(self as *mut Self).cast::<#name>() })
            }
        }
    };

    let dst_doc = format!(" A {name} as it was written, by any version since it had its floor:\n \
                           the floor's fields, those that hold a count private, then the\n \
                           bytes there are, at exactly the value's length. It derefs to the\n \
                           floor, to read. A field it gained later is a getter, zero where\n \
                           the value ends before it.");
    let generic_doc = format!(" {name}, in state S - Whole unless named: the struct, every field a field.\n \
                               Validated or Unvalidated, a value in place, from any version since\n \
                               it had its floor: the floor's fields, then the bytes there are; a\n \
                               field it gained later is a getter, zero where the value ends.");
    let shape = Shape { repr: quote!(#[repr(C)]), fields: floor, private: Vec::new(), head: fl.clone(),
                        deref: fl.clone(), tail: format_ident!("_rest"), elem: parse_quote!(u8), list: None, end: None,
                        value: None, tail_at: None, align: None };
    Ok((shape, methods, dst_doc, generic_doc))
}

/// The traits @def derives.
fn derive_names(def: &StructDef) -> Vec<Ident> {
    def.attrs.iter()
        .filter(|a| a.path().is_ident("derive"))
        .filter_map(|a| a.parse_args_with(Punctuated::<syn::Path, Token![,]>::parse_terminated).ok())
        .flatten()
        .filter_map(|p| p.segments.last().map(|s| s.ident.clone()))
        .collect()
}

/// The derives vstruct_family! gives X<Whole> as the struct has them.
const WHOLE_DERIVES: &[&str] = &["Clone", "Copy", "Default", "Plain", "TypeInfo"];

/// @item, a struct, as @to - with #[type_name], its own name, before its
/// other attributes, so it expands before the derives among them.
fn rename_struct(item: TokenStream, def: &StructDef, to: &Ident) -> Result<TokenStream, String> {
    let name = &def.ident;
    let mut tts: Vec<TokenTree> = item.into_iter().collect();
    let at = tts.windows(2)
        .position(|w| matches!((&w[0], &w[1]), (TokenTree::Ident(s), TokenTree::Ident(n))
                               if s == "struct" && n == name))
        .ok_or_else(|| format!("{name}: a family is made from a struct"))?;
    let mut to = to.clone();
    to.set_span(tts[at + 1].span());
    tts[at + 1] = TokenTree::Ident(to);
    let mut out = TokenStream::new();
    if def.type_name.is_none() {
        out.extend(quote!(#[::cstruct_macros::type_name(#name)]));
    }
    out.extend(tts);
    Ok(out)
}
