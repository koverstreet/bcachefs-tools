// SPDX-License-Identifier: GPL-2.0
//! Sections: the arrays and lists that follow a #[whole] type's fields,
//! declared by `#[whole(sections(..))]` - vstructs' version of Cap'n Proto's
//! struct layout.
//!
//! A section is an array, `NAME: [E]`, or a List of entries, `NAME: List<E>`.
//! Positions are bytes from the start of the value, and no section starts
//! before the header's fields end. The header says where each section is:
//!
//!   Where it starts: right after the section before it, rounded up to its
//!   alignment - or at(FIELD), FIELD units of its alignment from the start
//!   of the value. An at() section is found without the lengths of the ones
//!   before it, so a version that can't size those still finds it; its
//!   offset is what validate has to check.
//!
//!   How long it is: len(FIELD), FIELD elements - a List's are u64s;
//!   len_if(EXPR), an Option of the header, `self`, None when this version
//!   can't know; or to_end, the rest of the value, for the last section.
//!   An array's elements may be per(FIELD) Es each, a size the header says.
//!   A List may stop early, end(FIELD), at an entry whose FIELD is zero.
//!
//! A type whose one section runs to_end - a key value's tail - has it as its
//! tail, typed [E] or the List, and NAME() returns it.
//!
//! Generated for each section:
//!  - __NAME_at(len): its byte range, in a value len bytes long. An Option
//!    when a len_if section before it, since the last at(), is unknown.
//!  - NAME() and NAME_mut(): the section. Of a Validated value, the section;
//!    of an Unvalidated one, a Result, the error a Partial with what's there
//!    when it runs past the value.
//!  - splice_NAME(), for a len(FIELD) array of a type whose sections are all
//!    known: a range of its elements replaced in place, through the Cursor of
//!    what holds the value - FIELD set, the sections after it moved, the
//!    holder's length set - as EntryCursor edits a List.
//!  - A const assert that its alignment fits the value's.
//!
//! The invariant: a Validated value's accessors don't check bounds, so
//! validate has to. Every value type is Sections, and bkey validate runs
//! check_sections() before the type's own validate: each section within the
//! value, none starting before the one before it ends. A value we make, we
//! lay out with __lay_out() - each section right after the one before, at
//! its alignment, the at() offsets set to match - in the constructor,
//! with_sections(), which also checks each len() section against its init,
//! and in splice_NAME(). The checks and the moves are vstructs', generic.

use proc_macro2::{Ident, TokenStream};
use quote::{format_ident, quote};
use syn::parse::ParseStream;
use syn::Token;

use crate::tokens::vs;

pub(crate) struct Section {
    name: Ident,
    elem: syn::Type,
    list: bool,
    at:   Option<Ident>,
    len:  Len,
    per:  Option<Ident>,
    end:  Option<Ident>,
}

enum Len {
    Count(Ident),
    CountIf(syn::Expr),
    ToEnd,
}

pub(crate) fn parse(g: TokenStream) -> Result<Vec<Section>, String> {
    let list_elem = |i: ParseStream<'_>, seg: &syn::PathSegment| match &seg.arguments {
        syn::PathArguments::AngleBracketed(a) if a.args.len() == 1 => match &a.args[0] {
            syn::GenericArgument::Type(e) => Ok(e.clone()),
            _ => Err(i.error("a list section is List<E>, E its entries")),
        },
        _ => Err(i.error("a list section is List<E>, E its entries")),
    };
    let parse = |i: ParseStream<'_>| {
        let mut out = Vec::new();
        while !i.is_empty() {
            let name: Ident = i.parse()?;
            i.parse::<Token![:]>()?;
            let (elem, list) = match i.parse::<syn::Type>()? {
                syn::Type::Slice(s) => (*s.elem, false),
                syn::Type::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "List") =>
                    (list_elem(i, p.path.segments.last().unwrap())?, true),
                _ => return Err(i.error("a section is NAME: [E] or NAME: List<E>")),
            };
            let (mut at, mut len, mut per, mut end) = (None, None, None, None);
            while i.peek(syn::Ident) {
                let k: Ident = i.parse()?;
                if k == "to_end" {
                    len = Some(Len::ToEnd);
                    continue;
                }
                let arg;
                syn::parenthesized!(arg in i);
                match k.to_string().as_str() {
                    "at"     => at = Some(arg.parse()?),
                    "len"    => len = Some(Len::Count(arg.parse()?)),
                    "len_if" => len = Some(Len::CountIf(arg.parse()?)),
                    "per" if !list => per = Some(arg.parse()?),
                    "end" if list => end = Some(arg.parse()?),
                    _ => return Err(syn::Error::new(k.span(), "at(FIELD), len(FIELD), len_if(EXPR), to_end, an \
                                                               array's per(FIELD), or a List's end(FIELD)")),
                }
            }
            let len = len.ok_or_else(|| i.error(format!("section {name}: len(FIELD), len_if(EXPR) or to_end")))?;
            out.push(Section { name, elem, list, at, len, per, end });
            if !i.is_empty() {
                i.parse::<Token![,]>()?;
            }
        }
        Ok(out)
    };
    let sections: Vec<Section> = syn::parse::Parser::parse2(parse, g).map_err(|e| format!("sections(..): {e}"))?;
    for (i, s) in sections.iter().enumerate() {
        let next = sections.get(i + 1);
        match s.len {
            Len::ToEnd if next.is_some() =>
                return Err(format!("sections(..): {} runs to_end, so it's the last", s.name)),
            _ if s.end.is_some() && tail(&sections).is_none() =>
                return Err(format!("sections(..): {} ends at end(..), which only the one section to_end can",
                                   s.name)),
            _ => {}
        }
    }
    Ok(sections)
}

/// If @sections is one, from the fields to the end: the tail's element - a
/// List's u64s - its entries if a List, and their end(FIELD).
pub(crate) fn tail(sections: &[Section]) -> Option<(syn::Type, Option<TokenStream>, Option<Ident>)> {
    let [s] = sections else { return None };
    if s.at.is_some() || !matches!(s.len, Len::ToEnd) {
        return None;
    }
    let e = &s.elem;
    Some(match s.list {
        true  => (syn::parse_quote!(u64), Some(quote!(#e)), s.end.clone()),
        false => (e.clone(), None, None),
    })
}

struct Plan<'a> {
    s:        &'a Section,
    ty:       TokenStream,
    ty_v:     TokenStream,
    align:    TokenStream,
    optional: bool,
    at_fn:    Ident,
}

impl Plan<'_> {
    /// An element's size, of the head @of: a List's u64, an E, or per(FIELD) Es.
    fn size(&self, of: TokenStream) -> TokenStream {
        let (vs, e) = (vs(), &self.s.elem);
        match (self.s.list, &self.s.per) {
            (true, _)        => quote!(8usize),
            (false, None)    => quote!(::core::mem::size_of::<#e>()),
            (false, Some(f)) => quote!((::core::mem::size_of::<#e>() * #vs::Count::count(&{ #of.#f }))),
        }
    }
}

fn plans(sections: &[Section]) -> Vec<Plan<'_>> {
    let vs = vs();
    let mut optional = false;
    sections.iter().map(|s| {
        let elem = &s.elem;
        let (ty, ty_v, align) = match s.list {
            true  => (quote!(#vs::List<#elem<S>, S>), quote!(#vs::List<#elem<#vs::Validated>, #vs::Validated>),
                      quote!(8usize)),
            false => (quote!([#elem]), quote!([#elem]), quote!(::core::mem::align_of::<#elem>())),
        };
        optional = (optional && s.at.is_none()) || matches!(s.len, Len::CountIf(_));
        Plan { s, ty, ty_v, align, optional, at_fn: format_ident!("__{}_at", s.name) }
    }).collect()
}

/// What's generated for @sections, of #[whole] type @name, the struct as
/// written @written, in place @ty.
pub(crate) fn generate(name: &Ident, written: &Ident, ty: &Ident, sections: &[Section]) -> TokenStream {
    let vs = vs();
    if let (Some(_), [s]) = (self::tail(sections), sections) {
        let (n, n_mut, e) = (&s.name, format_ident!("{}_mut", s.name), &s.elem);
        let end = s.end.as_ref().map(|_| crate::tokens::derived(ty, "end")).map(|e| quote!(, #e));
        let tail_ty = match s.list {
            true  => quote!(#vs::List<#e<S>, S #end>),
            false => quote!([#e]),
        };
        return quote! {
            impl<S: #vs::InPlace> #name<S> {
                #[inline(always)]
                pub fn #n(&self) -> &#tail_ty {
                    &self._sections
                }

                #[inline(always)]
                pub fn #n_mut(&mut self) -> &mut #tail_ty {
                    &mut self._sections
                }
            }

            impl<S: #vs::State> #vs::Sections for #name<S> {}
        };
    }
    if sections.is_empty() {
        return quote!(impl<S: #vs::State> #vs::Sections for #name<S> {});
    }
    let tail = quote!(<#ty as #vs::Unsized>::TAIL);
    let plans = plans(sections);
    let mut out = TokenStream::new();
    let all_known = plans.iter().all(|p| !p.optional);
    for k in 0..plans.len() {
        out.extend(align_assert(name, ty, &plans[k]));
        out.extend(range(&tail, written, &plans, k));
        out.extend(accessors(&tail, name, &plans[k]));
        if let (Len::Count(f), false, true) = (&plans[k].s.len, plans[k].s.list, all_known) {
            out.extend(splice(&tail, name, ty, &plans, k, f));
        }
    }
    out.extend(lay_out(&tail, name, written, &plans));
    out.extend(check(&tail, name, &plans));
    out.extend(constructor(&tail, name, written, &plans));
    out
}

fn align_assert(name: &Ident, ty: &Ident, p: &Plan<'_>) -> TokenStream {
    let vs = vs();
    let (align, e) = (&p.align, &p.s.elem);
    let elem_align = match p.s.list {
        true  => quote!(::core::mem::align_of::<u64>()),
        false => quote!(::core::mem::align_of::<#e>()),
    };
    let msg = format!("{name}.{}: aligned more than its value, or less than its elements", p.s.name);
    quote!(const _: () = assert!(<#ty as #vs::Unsized>::ALIGN % #align == 0 && #align % #elem_align == 0, #msg);)
}

fn range(tail: &TokenStream, written: &Ident, plans: &[Plan<'_>], k: usize) -> TokenStream {
    let vs = vs();
    let Plan { s, align, optional, at_fn, .. } = &plans[k];
    let size = plans[k].size(quote!(self));
    let start = match (&s.at, k) {
        (Some(f), _) => quote!(#vs::Count::count(&{ self.#f }) * #align),
        (None, 0)    => quote!(#tail.next_multiple_of(#align)),
        (None, _)    => {
            let prev = &plans[k - 1];
            let (prev_at, q) = (&prev.at_fn, prev.optional.then(|| quote!(?)));
            quote!(self.#prev_at(len)#q.end.next_multiple_of(#align))
        }
    };
    let end = match &s.len {
        Len::Count(f)   => quote!(start + #vs::Count::count(&{ self.#f }) * #size),
        Len::CountIf(n) => quote!(start + { let n: usize = (#n)?; n } * #size),
        Len::ToEnd      => quote!(len),
    };
    let (ret_ty, ret) = match optional {
        true  => (quote!(Option<::core::ops::Range<usize>>), quote!(Some(start..end))),
        false => (quote!(::core::ops::Range<usize>), quote!(start..end)),
    };
    quote! {
        impl #written {
            #[inline(always)]
            #[allow(unused_variables)]
            fn #at_fn(&self, len: usize) -> #ret_ty {
                let start: usize = #start;
                let end: usize = #end;
                #ret
            }
        }
    }
}

fn accessors(tail: &TokenStream, name: &Ident, p: &Plan<'_>) -> TokenStream {
    let vs = vs();
    let Plan { s, ty, optional, at_fn, .. } = p;
    let (n, n_mut) = (&s.name, format_ident!("{}_mut", s.name));
    let get = quote!(unsafe { #vs::section::<S, #ty>(&self._sections, #tail, r) });
    let get_mut = quote!(unsafe { #vs::section_mut::<S, #ty>(&mut self._sections, #tail, r) });
    let (ret, ret_mut, q, some) = match optional {
        false => (quote!(S::Checked<&#ty, #vs::Partial<&#ty>>),
                  quote!(S::Checked<&mut #ty, #vs::Partial<&mut #ty>>), quote!(), quote!()),
        true  => (quote!(Option<S::Checked<&#ty, #vs::Partial<&#ty>>>),
                  quote!(Option<S::Checked<&mut #ty, #vs::Partial<&mut #ty>>>), quote!(?), quote!(Some)),
    };
    quote! {
        impl<S: #vs::InPlace> #name<S> {
            #[inline]
            pub fn #n(&self) -> #ret {
                let r = self.#at_fn(#tail + self._sections.len())#q;
                #some(S::checked(#get))
            }

            #[inline]
            pub fn #n_mut(&mut self) -> #ret_mut {
                let r = self.#at_fn(#tail + self._sections.len())#q;
                #some(S::checked(#get_mut))
            }
        }
    }
}

fn lay_out(tail: &TokenStream, name: &Ident, written: &Ident, plans: &[Plan<'_>]) -> TokenStream {
    let vs = vs();
    let n = plans.len();
    let steps = plans.iter().enumerate().map(|(i, p)| {
        let (align, s, e) = (&p.align, format_ident!("__s{i}"), format_ident!("__e{i}"));
        let prev = match i {
            0 => tail.clone(),
            _ => {
                let e = format_ident!("__e{}", i - 1);
                quote!(#e)
            }
        };
        let at = p.s.at.as_ref().map(|f| {
            let msg = format!("{name}.{}: at an offset its field can't say", p.s.name);
            quote!(self.#f = #vs::Count::from_count(#s / #align).expect(#msg);)
        });
        quote! {
            let #s = #prev.next_multiple_of(#align);
            #at
            let #e = #s + lens[#i];
        }
    });
    let ranges = (0..n).map(|i| {
        let (s, e) = (format_ident!("__s{i}"), format_ident!("__e{i}"));
        quote!(#s..#e)
    });
    quote! {
        impl #written {
            #[inline]
            fn __lay_out(&mut self, lens: [usize; #n]) -> [::core::ops::Range<usize>; #n] {
                #(#steps)*
                [#(#ranges),*]
            }
        }
    }
}

fn splice(tail: &TokenStream, name: &Ident, ty: &Ident, plans: &[Plan<'_>], k: usize, f: &Ident) -> TokenStream {
    let vs = vs();
    let (p, last) = (&plans[k], plans.len() - 1);
    let (e, splice) = (&p.s.elem, format_ident!("splice_{}", p.s.name));
    let old = plans.iter().map(|p| {
        let a = &p.at_fn;
        quote!(v.#a(len))
    });
    let lens = plans.iter().enumerate().map(|(j, p)| match &p.s.len {
        Len::Count(f) => {
            let size = p.size(quote!(v));
            quote!(#vs::Count::count(&{ v.#f }) * #size)
        }
        _ => quote!(old[#j].len()),
    });
    let size = p.size(quote!(v));
    let range_msg = format!("{name}.{}: a splice past its elements", p.s.name);
    let count_msg = format!("{name}.{}: more elements than {f} can count", p.s.name);
    let end_msg = format!("{name}: a splice of a value not at its holder's end");
    quote! {
        impl #name<#vs::Validated> {
            pub fn #splice<C, T, L>(c: &mut C, x: L, r: ::core::ops::Range<usize>,
                                    init: impl #vs::dst_room::DstInit<[#e]>) -> Result<(), C::Err>
            where
                C: ?Sized + #vs::dst_room::Cursor<T>,
                T: ?Sized + #vs::SelfSized + #vs::Unsized + #vs::SetLen<Head: #vs::Plain>,
                L: FnOnce(&mut T) -> &mut Self,
            {
                let t: &mut T = c.room_mut();
                let (t_at, t_len) = ((&raw const *t).cast::<u8>() as usize, ::core::mem::size_of_val(t));
                let v = x(t);
                let x_at = (&raw const *v).cast::<u8>() as usize - t_at;
                let len = #tail + v._sections.len();
                assert!(x_at + len == t_len, #end_msg);

                let old = [#(#old),*];
                let n = #vs::Count::count(&{ v.#f });
                assert!(r.start <= r.end && r.end <= n, #range_msg);
                let size: usize = #size;
                v.#f = #vs::Count::from_count(n - r.len() + #vs::dst_room::DstInit::size(&init) / size)
                    .expect(#count_msg);
                let lens = [#(#lens),*];
                let new = v.__lay_out(lens);
                let new_len = new[#last].end.next_multiple_of(<#ty as #vs::Unsized>::ALIGN);
                #vs::dst_room::splice_section(c, x_at, #tail, &old, &new, #k, r.start * size..r.end * size, init,
                                              new_len)
            }
        }
    }
}

fn check(tail: &TokenStream, name: &Ident, plans: &[Plan<'_>]) -> TokenStream {
    let vs = vs();
    let ranges = plans.iter().map(|p| {
        let (at_fn, what) = (&p.at_fn, format!("{name}.{}", p.s.name));
        match p.optional {
            true  => quote!((#what, self.#at_fn(len))),
            false => quote!((#what, Some(self.#at_fn(len)))),
        }
    });
    quote! {
        impl<S: #vs::InPlace> #vs::Sections for #name<S> {
            fn check_sections(&self) -> Result<(), #vs::VStructError> {
                let len = #tail + self._sections.len();
                #vs::check_sections(#tail, len, [#(#ranges),*])
            }
        }
    }
}

fn constructor(tail: &TokenStream, name: &Ident, written: &Ident, plans: &[Plan<'_>]) -> TokenStream {
    let vs = vs();
    let last = plans.len() - 1;
    let (mut params, mut args, mut sizes, mut asserts) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (i, p) in plans.iter().enumerate() {
        let Plan { s, ty_v, optional, at_fn, .. } = p;
        let (n, init) = (&s.name, format_ident!("I{i}"));
        params.push(quote!(#init: #vs::dst_room::DstInit<#ty_v> + 'a));
        args.push(quote!(#n: #init));
        sizes.push(quote!(#vs::dst_room::DstInit::size(&#n)));

        if matches!(s.len, Len::Count(_) | Len::CountIf(_)) {
            let want = match optional {
                true  => quote!(Some(r[#i].clone())),
                false => quote!(r[#i].clone()),
            };
            let msg = format!("{name}.{n}: its init made it as long as its head doesn't say");
            asserts.push(quote!(assert!(head.#at_fn(r[#last].end) == #want, #msg);));
        }
    }
    let chain = plans.iter().enumerate().rev().fold(quote!(::core::iter::empty::<u8>()), |rest, (i, p)| {
        let (ty_v, n) = (&p.ty_v, &p.s.name);
        let prev = match i {
            0 => tail.clone(),
            _ => {
                let j = i - 1;
                quote!(r[#j].end)
            }
        };
        quote!(#vs::dst_room::SectionsInit::<#ty_v, _, _>::new(#prev, r[#i].start, #n, #rest))
    });
    quote! {
        impl #name {
            #[allow(clippy::too_many_arguments)]
            pub fn with_sections<'a, #(#params),*>(mut head: #written, #(#args),*)
                -> impl #vs::dst_room::DstInit<<Self as #vs::InState>::In<#vs::Validated>> + 'a
            {
                let r = head.__lay_out([#(#sizes),*]);
                #(#asserts)*
                #vs::dst_room::collect(head, #chain)
            }
        }
    }
}
