// SPDX-License-Identifier: GPL-2.0
//! `#[derive(Options)]`: bch_opts, the options - a field each, described by
//! its `#[opt(...)]` and its doc comment, the option's help:
//!
//! ```text
//! /// Filesystem block size
//! #[opt(uint(512, 1 << 15), flags = fs | format | human_readable, sb = Sb.block_size,
//!       default = 4 << 10, hint = "size")]
//! pub block_size: u16,
//! ```
//!
//! The struct holds each value; OptsGiven, which it makes, those given, each
//! an Option.
//!
//! The type first: `bool`, `uint(min, max)`, `str(Enum)`, `str_nolimit(Enum)`,
//! `bitfield(Enum[, allowed])`, `with(OPT_FN)`, `str_member(member_field)` -
//! a string or bitfield option's choices are its enum's Names. Then, each
//! optional: `flags`, its OptFlags; `sb`, its
//! superblock field - `struct.field`, a little-endian integer, or by its
//! getter, `struct::getter`, its setter set_getter, or `struct::getter /
//! setter`; `default`; `hint`.
//!
//! It makes, from the fields in order - each one's index():
//!
//! ```text
//! NR                       how many there are
//! opt::name                each option, a unit type, and its impl Opt: its
//!                          index() - INDEX, to match on
//! bch_opts::TABLE          each option, a &dyn Opt (opts.rs), by index()
//! bch_opts::FLAGS, C_NAMES each one's flags and name, for const tables
//! bch_opts::DEFAULTS       each one's default
//! get(), set()             an option's value
//! apply()                  the options a partial set has, set
//! name(), set_name()       each option's value, and setting it
//! OptsGiven                a partial set - those given: the same, get() and
//!                          name() an Option, and name_or_default(), its
//!                          value or its default
//! OptsPeek                 the struct as published, #[derive(Publish)]'s:
//!                          the filesystem's, c->opts, which anyone reads an
//!                          option at a time and its lock's holder writes -
//!                          the readers above, and load(), a bch_opts copy
//! OptsMut                  it, as its writer has it: the writers above
//! ```

use proc_macro2::{Literal, TokenStream};
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{parenthesized, token, Data, DataStruct, DeriveInput, Error, Expr, Fields, Ident, Token, Type};

use crate::cstruct::doc_of;

/// An #[opt(...)]: its type, `kind(args)`, then its `key = value`s.
struct OptAttr {
    kind:    Ident,
    args:    Vec<Expr>,
    flags:   Vec<Ident>,
    sb:      Option<SbField>,
    default: Option<Expr>,
    hint:    Option<Expr>,
}

/// An option's superblock field, on @host: an Le* integer, or what its
/// accessors read and write.
enum SbField {
    /// host.field
    Field { host: Ident, field: Ident },
    /// host::getter
    Accessors { host: Ident, getter: Ident },
}

impl Parse for OptAttr {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let kind: Ident = input.parse()
            .map_err(|e| Error::new(e.span(), "the type first: bool, uint(min, max), str(Enum), ..."))?;
        let args = match input.peek(token::Paren) {
            true => {
                let inner;
                parenthesized!(inner in input);
                Punctuated::<Expr, Token![,]>::parse_terminated(&inner)?.into_iter().collect()
            }
            false => Vec::new(),
        };
        let mut a = OptAttr { kind, args, flags: Vec::new(), sb: None, default: None, hint: None };
        while input.parse::<Option<Token![,]>>()?.is_some() && !input.is_empty() {
            let k: Ident = input.parse()?;
            input.parse::<Token![=]>().map_err(|e| Error::new(e.span(), format!("{k}: expected key = value")))?;
            match k.to_string().as_str() {
                "flags" => a.flags = Punctuated::<Ident, Token![|]>::parse_separated_nonempty(input)?
                    .into_iter().collect(),
                "sb" => {
                    let host = input.parse()?;
                    a.sb = Some(match input.parse::<Option<Token![.]>>()? {
                        Some(_) => SbField::Field { host, field: input.parse()? },
                        None => {
                            input.parse::<Token![::]>()?;
                            SbField::Accessors { host, getter: input.parse()? }
                        }
                    });
                }
                "default" => a.default = Some(input.parse()?),
                "hint" => a.hint = Some(input.parse()?),
                _ => return Err(Error::new_spanned(&k, format!("{k}: not an #[opt] key"))),
            }
        }
        if !input.is_empty() {
            return Err(input.error("expected `, key = value`"));
        }
        Ok(a)
    }
}

/// A field with an #[opt]: an option.
struct Opt<'a> {
    name: &'a Ident,
    ty:   &'a Type,
    attr: OptAttr,
    doc:  Vec<String>,
}

/// An option's type, opt::name, and its impl Opt: the @index'th.
fn option(index: usize, f: &Opt<'_>) -> syn::Result<TokenStream> {
    let index = Literal::usize_unsuffixed(index);
    let name = f.name;
    let a = &f.attr;
    let o = quote!(crate::opts);
    let names = |t: &Expr| quote!(crate::names_by_value!(#t));

    let (ty, min, max) = match (a.kind.to_string().as_str(), a.args.as_slice()) {
        ("bool", []) => (quote!(#o::OptType::Bool), quote!(0), quote!(1)),
        ("uint", [min, max]) => (quote!(#o::OptType::Uint), quote!((#min) as u64), quote!((#max) as u64)),
        ("str", [t]) => {
            let n = names(t);
            (quote!(#o::OptType::Str(#n)), quote!(0), quote!((#n.len() - 1) as u64))
        }
        ("str_nolimit", [t]) => {
            let n = names(t);
            (quote!(#o::OptType::Str(#n)), quote!(0), quote!(u64::MAX))
        }
        ("bitfield", [t]) => {
            let n = names(t);
            (quote!(#o::OptType::Bitfield { choices: #n, allowed: u64::MAX }), quote!(0), quote!(0))
        }
        ("bitfield", [t, allowed]) => {
            let n = names(t);
            (quote!(#o::OptType::Bitfield { choices: #n, allowed: (#allowed) as u64 }), quote!(0), quote!(0))
        }
        ("with", [f]) => (quote!(#o::OptType::Fn(&#f)), quote!(0), quote!(0)),
        ("str_member", [m]) => (quote!(#o::OptType::StrMember {
            get: |m| &m.#m,
            get_mut: |m| &mut m.#m,
        }), quote!(0), quote!(0)),
        (kind, _) => return Err(Error::new_spanned(&a.kind, format!("{name}: #[opt]: {kind}: not an option type"))),
    };

    let flags = &a.flags;
    let flags = quote!(0 #(| #o::OptFlags::#flags.into_bits())*);
    // the head: what either state of a superblock has its fields on
    let head = |host: &Ident| match host == "Sb" {
        true => crate::tokens::derived(host, "head"),
        false => host.clone(),
    };
    let sb = match &a.sb {
        None => quote!(None),
        Some(SbField::Field { host, field }) => {
            let host = head(host);
            quote!({
                static SB: #o::Field<#host> = #o::Field {
                    get: |t| u64::from(t.#field.get()),
                    set: |t, v| Ok(t.#field.set(v.try_into().map_err(|_| ())?)),
                };
                Some(&SB)
            })
        }
        Some(SbField::Accessors { host, getter }) => {
            let host = head(host);
            let setter = format_ident!("set_{getter}_checked");
            // a bool option's field takes a bool if it's one bit, else a u64 -
            // erasure_code's is 16
            let v = match a.kind == "bool" {
                true  => quote!(match v { 0 => false, 1 => true, _ => return Err(()) }.into()),
                false => quote!(crate::types::IntRepr::try_from_bits(v.try_into().map_err(|_| ())?).ok_or(())?),
            };
            quote!({
                static SB: #o::Field<#host> = #o::Field {
                    get: |t| u64::from(crate::types::IntRepr::into_bits(t.#getter())),
                    set: |t, v| t.#setter(#v),
                };
                Some(&SB)
            })
        }
    };
    let hint = match &a.hint {
        Some(h) => quote!(Some(#h)),
        None => quote!(None),
    };
    let help = match f.doc.is_empty() {
        true  => quote!(None),
        false => {
            let lines: Vec<&str> = f.doc.iter().map(|l| l.strip_prefix(' ').unwrap_or(l)).collect();
            let help = lines.join("\n");
            quote!(Some(#help))
        }
    };

    let label = name.to_string();
    Ok(quote! {
        pub struct #name;

        impl #name {
            pub const INDEX: usize = #index;
            /// For const tables: sysfs's files, which can't call flags()
            pub const FLAGS: #o::OptFlags = #o::OptFlags::from_bits(#flags);
        }

        impl #o::Opt for #name {
            fn index(&self) -> usize { Self::INDEX }
            fn name(&self) -> &'static str { #label }
            fn flags(&self) -> #o::OptFlags { Self::FLAGS }
            fn ty(&self) -> #o::OptType { #ty }
            fn min(&self) -> u64 { #min }
            fn max(&self) -> u64 { #max }
            fn sb(&self) -> Option<&'static dyn #o::SbOpt> { #sb }
            fn hint(&self) -> Option<&'static str> { #hint }
            fn help(&self) -> Option<&'static str> { #help }
        }
    })
}

/// Whether field type @ty is an integer, rather than its value's own type.
fn is_int(ty: &Type) -> bool {
    matches!(ty, Type::Path(p) if p.path.get_ident()
        .is_some_and(|i| ["u8", "u16", "u32", "u64"].contains(&i.to_string().as_str())))
}

pub(crate) fn derive(input: DeriveInput) -> syn::Result<TokenStream> {
    let name = &input.ident;
    let Data::Struct(DataStruct { fields: Fields::Named(fields), .. }) = &input.data else {
        return Err(Error::new_spanned(&input, "for a struct with named fields"));
    };
    let mut opts = Vec::new();
    for f in &fields.named {
        let Some(a) = f.attrs.iter().rev().find(|a| a.path().is_ident("opt")) else { continue };
        let ident = f.ident.as_ref().expect("named fields");
        let attr: OptAttr = a.parse_args().map_err(|e| Error::new(e.span(), format!("{ident}: #[opt]: {e}")))?;
        let kind = attr.kind.to_string();
        if matches!(kind.as_str(), "str" | "str_nolimit" | "bitfield") && is_int(&f.ty) {
            return Err(Error::new_spanned(&f.ty, format!("{ident}: a {kind} option's field is its enum or set")));
        }
        opts.push(Opt { name: ident, ty: &f.ty, attr, doc: f.attrs.iter().filter_map(doc_of).collect() });
    }

    let types = opts.iter().enumerate().map(|(i, f)| option(i, f)).collect::<syn::Result<Vec<_>>>()?;
    let c_names = opts.iter().map(|f| {
        let name = std::ffi::CString::new(f.name.to_string()).expect("an identifier has no NUL");
        Literal::c_string(&name)
    });
    // DEFAULTS starts zeroed: an option without a default is 0
    let defaults = opts.iter().filter_map(|f| {
        let (n, ty, d) = (f.name, f.ty, f.attr.default.as_ref()?);
        Some(match is_int(ty) {
            true  => quote!(opts.#n = (#d) as #ty;),
            false => quote!(opts.#n = #d;),
        })
    });
    let (given, peek, mutn) = (format_ident!("{name}Given"), format_ident!("{name}Peek"), format_ident!("{name}Mut"));

    // What reads and writes a value of each option, generic over how a
    // field's loaded and stored: the plain struct's fields, its published
    // mirror's Volatiles, or the partial struct's Options. @load(n) is field
    // n's value, @store(n, v) sets it.
    struct Place<'a> {
        load:  &'a dyn Fn(&Ident) -> TokenStream,
        store: &'a dyn Fn(&Ident, TokenStream) -> TokenStream,
        recv:  TokenStream,
    }

    // a member's name has no u64 form: its accessors have it
    let as_u64 = |f: &Opt<'_>, v: TokenStream| match f.attr.kind == "str_member" {
        true  => quote!({ let _ = #v; 0 }),
        false => quote!(u64::from(crate::types::IntRepr::into_bits(#v))),
    };

    // every option has a value
    let readers = |p: &Place<'_>| -> TokenStream {
        let get = opts.iter().map(|f| {
            let v = as_u64(f, (p.load)(f.name));
            let n = f.name;
            quote!(opt::#n::INDEX => #v,)
        });
        let accessors = opts.iter().map(|f| {
            let (n, ty, value) = (f.name, f.ty, (p.load)(f.name));
            quote!(pub fn #n(&self) -> #ty { #value })
        });
        quote! {
            pub fn get(&self, option: &dyn crate::opts::Opt) -> u64 {
                match option.index() {
                    #(#get)*
                    i => panic!("not an option: {i}"),
                }
            }

            #(#accessors)*
        }
    };

    let writers = |p: &Place<'_>| -> TokenStream {
        let recv = &p.recv;
        let set = opts.iter().map(|f| {
            let (n, ty) = (f.name, f.ty);
            let s = (p.store)(n, quote!(v));
            // core has no TryFrom<u64> for bool; a member's name has no u64
            // form, and is set by its setter
            let v = match f.attr.kind.to_string().as_str() {
                "bool"       => quote!(match v { 0 => Ok(false), 1 => Ok(true), _ => Err(()) }),
                "str_member" => quote!(Err::<#ty, ()>(())),
                _            => quote!(<#ty as crate::types::IntRepr>::Bits::try_from(v).ok().and_then(crate::types::IntRepr::try_from_bits).ok_or(())),
            };
            quote!(opt::#n::INDEX => {
                let v = #v
                    .map_err(|_| crate::errcode::BchError::from(crate::errcode::Errcode::EINVAL_opt_value_invalid))?;
                #s;
            })
        });
        let apply = opts.iter().map(|f| {
            let n = f.name;
            let s = (p.store)(n, quote!(v));
            quote! {
                if let Some(v) = src.#n {
                    #s;
                }
            }
        });
        let setters = opts.iter().map(|f| {
            let (n, ty) = (f.name, f.ty);
            let set_n = format_ident!("set_{n}");
            let s = (p.store)(n, quote!(v));
            quote! {
                pub fn #set_n(#recv, v: #ty) {
                    #s;
                }
            }
        });
        quote! {
            /// Err if @v isn't a value of its field's type.
            pub fn set(#recv, option: &dyn crate::opts::Opt, v: u64) -> Result<(), crate::errcode::BchError> {
                match option.index() {
                    #(#set)*
                    i => panic!("not an option: {i}"),
                }
                Ok(())
            }

            pub fn apply(#recv, src: &#given) {
                #(#apply)*
            }

            #(#setters)*
        }
    };

    let plain = Place {
        load:  &|n| quote!(self.#n),
        store: &|n, v| quote!(self.#n = #v),
        recv:  quote!(&mut self),
    };
    let published = Place {
        load:  &|n| quote!(self.#n.get()),
        store: &|n, v| quote!(self.#n.set(#v)),
        recv:  quote!(&self),
    };
    let partial = Place {
        load:  &|n| quote!(self.#n),
        store: &|n, v| quote!(self.#n = Some(#v)),
        recv:  quote!(&mut self),
    };
    let (plain_readers, plain_writers) = (readers(&plain), writers(&plain));
    let (pub_readers, pub_writers) = (readers(&published), writers(&published));
    let partial_writers = writers(&partial);

    // some options have a value: those given
    let partial_readers = {
        let get = opts.iter().map(|f| {
            let n = f.name;
            let v = as_u64(f, quote!(v));
            quote!(opt::#n::INDEX => self.#n.map(|v| #v),)
        });
        let accessors = opts.iter().map(|f| {
            let (n, ty) = (f.name, f.ty);
            let or_default = format_ident!("{n}_or_default");
            quote! {
                pub fn #n(&self) -> Option<#ty> { self.#n }
                pub fn #or_default(&self) -> #ty { self.#n.unwrap_or(#name::DEFAULTS.#n) }
            }
        });
        quote! {
            pub fn get(&self, option: &dyn crate::opts::Opt) -> Option<u64> {
                match option.index() {
                    #(#get)*
                    i => panic!("not an option: {i}"),
                }
            }

            #(#accessors)*
        }
    };

    let names: Vec<_> = opts.iter().map(|f| f.name).collect();
    let tys: Vec<_> = opts.iter().map(|f| f.ty).collect();
    let nr = Literal::usize_unsuffixed(opts.len());

    Ok(quote! {
        pub const NR: usize = #nr;

        const _: () = assert!(#nr <= OPTS_MAX as usize, "more options than OPTS_MAX");

        #[allow(non_camel_case_types)]
        pub mod opt {
            use super::*;

            #(#types)*
        }

        impl #name {
            pub const TABLE: [&'static dyn crate::opts::Opt; #nr] = [#(&opt::#names),*];

            pub const FLAGS: [crate::opts::OptFlags; #nr] = [#(opt::#names::FLAGS),*];

            /// Each option's name, by index(): its sysfs file's.
            pub const C_NAMES: [&'static ::core::ffi::CStr; #nr] = [#(#c_names),*];

            pub const DEFAULTS: Self = {
                let mut opts: Self = ::pin_init::zeroed();
                #(#defaults)*
                opts
            };

            #plain_readers
            #plain_writers
        }

        #[derive(Clone, Copy, Default)]
        pub struct #given {
            #(pub #names: Option<#tys>,)*
        }

        impl #given {
            #partial_readers
            #partial_writers
        }

        impl #peek {
            /// A copy: each option as it was when it was read, not all as of one
            /// moment.
            pub fn load(&self) -> #name {
                #name {
                    #(#names: self.#names.get(),)*
                }
            }

            #pub_readers
        }

        impl #mutn {
            #pub_writers
        }
    })
}
