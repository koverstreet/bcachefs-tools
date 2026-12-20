// SPDX-License-Identifier: GPL-2.0
//! `#[derive(Options)]`: bch_opts, the options - a field each, described by
//! its `#[opt(...)]` and its doc comment, the option's help:
//!
//! ```text
//! /// Filesystem block size
//! #[opt(min = 512, max = 1 << 15, flags = fs | format | human_readable, sb = Sb.block_size,
//!       default = 4 << 10, hint = "size")]
//! pub block_size: u16,
//! ```
//!
//! The struct holds each value; OptsGiven, which it makes, those given, each
//! an Option; and as published, #[derive(Publish)]'s OptsPeek and OptsMut.
//!
//! An option's type is its kind - its OptValueType (opts.rs) parses and shows
//! it. Each key is optional: `min` and `max`, its bounds - a set's max, the
//! set it may hold; `flags`, its OptFlags; `sb`, its superblock field -
//! `struct.field`, a little-endian integer, or `struct::getter`, by its
//! getter and its setter set_getter_checked; `default`; `hint`.
//!
//! It makes, from the fields in order - each one's index():
//!
//! ```text
//! NR                       how many there are
//! opt::name                each option, a unit type, and its impl Opt: its
//!                          index() - INDEX, to match on - and parse(), to
//!                          its value
//! OptValue                 an option's value: opt(), to_text(), to_sb()
//! bch_opts::TABLE          each option, a &dyn Opt (opts.rs), by index()
//! bch_opts::FLAGS, C_NAMES each one's flags and name, for const tables
//! bch_opts::DEFAULTS       each one's default
//! OptsGiven                the options given, each an Option
//! get(), name()            an option's OptValue, and each option's value -
//!                          of Opts, OptsGiven (an Option) and OptsPeek
//! set_value(), apply(),    setting an option, the options a partial set
//! set_name()               has, and each option - of Opts and OptsGiven,
//!                          through &mut, and OptsMut, through &self
//! name_or_default()        OptsGiven's: those given, or the default
//! load()                   OptsPeek's, the filesystem's c->opts as anyone
//!                          reads it, an option at a time: a copy
//! #[slice(struct NAME      a struct of the options with FLAG - and with or
//!   = FLAG [& [!]FLAG..]   without each other FLAG - each its value's type,
//!   { fields })]           and fields of its own; and NAME_members!, those
//!                          options as a list
//! #[slice(enum NAME        an enum of them, each valued as its
//!   = FLAG)]               #[opt(FLAG = N)] says
//! ```

use proc_macro2::{Literal, TokenStream};
use quote::{format_ident, quote, ToTokens};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{Data, DataStruct, DeriveInput, Error, Expr, Fields, Ident, Token, Type};

use crate::cstruct::doc_of;

/// An #[opt(...)]: its `key = value`s.
#[derive(Default)]
struct OptAttr {
    min:     Option<Expr>,
    max:     Option<Expr>,
    flags:   Vec<Ident>,
    sb:      Option<SbField>,
    default: Option<Expr>,
    hint:    Option<Expr>,
    /// `FLAG = N`: its value in the enum slice of FLAG's options
    slots:   Vec<(Ident, syn::LitInt)>,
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
        let mut a = OptAttr::default();
        while !input.is_empty() {
            let k: Ident = input.parse()?;
            input.parse::<Token![=]>().map_err(|e| Error::new(e.span(), format!("{k}: expected key = value")))?;
            match k.to_string().as_str() {
                "min" => a.min = Some(input.parse()?),
                "max" => a.max = Some(input.parse()?),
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
                _ => a.slots.push((k, input.parse()?)),
            }
            if !input.is_empty() {
                input.parse::<Token![,]>().map_err(|e| Error::new(e.span(), "expected `, key = value`"))?;
            }
        }
        Ok(a)
    }
}

/// A #[slice(..)] of the options with FLAG:
/// - `#[attrs] VIS struct NAME = FLAG [& [!]FLAG..] [map(TYPE)] { fields }`, a
///   struct of them - of those with or without each other FLAG too - each its
///   value's type - or TYPE, that type for its T - and fields of its own; and
///   NAME_members!, them as a list;
/// - `#[attrs] VIS enum NAME = FLAG`, an enum of them, each with its value's
///   type, valued as each one's #[opt(FLAG = N)] says: a stable value, which
///   their order in Opts isn't.
struct Slice {
    attrs:  Vec<syn::Attribute>,
    vis:    syn::Visibility,
    name:   Ident,
    flag:   Ident,
    /// a struct's `& FLAG`s and `& !FLAG`s: the other flags its options have,
    /// or don't
    and:    Vec<(bool, Ident)>,
    /// a struct's map(TYPE): its field types, of each option's T
    map:    Option<TokenStream>,
    /// a struct's own fields; None for an enum
    fields: Option<syn::FieldsNamed>,
}

impl Parse for Slice {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let attrs = input.call(syn::Attribute::parse_outer)?;
        let vis = input.parse()?;
        let is_enum = input.parse::<Option<Token![enum]>>()?.is_some();
        if !is_enum {
            input.parse::<Token![struct]>()?;
        }
        let name = input.parse()?;
        input.parse::<Token![=]>()?;
        let flag = input.parse()?;
        let mut and = Vec::new();
        while !is_enum && input.parse::<Option<Token![&]>>()?.is_some() {
            let not = input.parse::<Option<Token![!]>>()?.is_some();
            and.push((!not, input.parse()?));
        }
        let map = match !is_enum && input.peek(Ident) {
            true => {
                let k: Ident = input.parse()?;
                if k != "map" {
                    return Err(Error::new_spanned(k, "expected map(TYPE, of T), or the struct's fields"));
                }
                let m;
                syn::parenthesized!(m in input);
                Some(m.parse()?)
            }
            false => None,
        };
        let fields = if is_enum { None } else { Some(input.parse()?) };
        Ok(Slice { attrs, vis, name, flag, and, map, fields })
    }
}

/// @ts with each T in it @with: a type template's T, a member's type.
fn subst(ts: &TokenStream, with: &TokenStream) -> TokenStream {
    ts.clone().into_iter().map(|tt| match tt {
        proc_macro2::TokenTree::Ident(i) if i == "T" => with.clone(),
        proc_macro2::TokenTree::Group(g) => {
            let mut n = proc_macro2::Group::new(g.delimiter(), subst(&g.stream(), with));
            n.set_span(g.span());
            proc_macro2::TokenTree::Group(n).into()
        }
        tt => tt.into(),
    }).collect()
}

impl Slice {
    fn expand(&self, opts: &[Opt<'_>]) -> syn::Result<TokenStream> {
        let Slice { attrs, vis, name, flag, and, map, fields } = self;
        let opts: Vec<_> = opts.iter().filter(|f| f.attr.flags.contains(flag) &&
                                                  and.iter().all(|(has, g)| f.attr.flags.contains(g) == *has))
            .collect();
        let Some(fields) = fields else {
            let value = |f: &Opt<'_>| f.attr.slots.iter().find(|(k, _)| k == flag).map(|(_, v)| v.clone())
                .ok_or_else(|| Error::new_spanned(f.name, format!("{}: in {name}, it's #[opt({flag} = N)]", f.name)));
            let mut values = opts.iter().map(|f| Ok((value(f)?.base10_parse::<u64>()?, *f))).collect::<syn::Result<Vec<_>>>()?;
            // in value order: an array of one per value, ArrayEnum's, is in declaration order
            values.sort_by_key(|(v, _)| *v);
            let variants = values.iter().map(|(v, f)| {
                let (n, ty, v) = (f.name, f.ty, Literal::u64_unsuffixed(*v));
                quote!(#n(#ty) = #v)
            });
            return Ok(quote! {
                #(#attrs)*
                #vis enum #name { #(#variants,)* }
            });
        };
        let (names, tys): (Vec<_>, Vec<_>) = opts.iter().map(|f| {
            let ty = f.ty.to_token_stream();
            (f.name, map.as_ref().map_or_else(|| ty.clone(), |m| subst(m, &ty)))
        }).unzip();
        let own = fields.named.iter();
        let members = crate::tokens::list_macro(&format_ident!("{name}_members"), quote!(#((#names, #tys),)*));
        Ok(quote! {
            #(#attrs)*
            #vis struct #name {
                #(pub #names: #tys,)*
                #(#own,)*
            }
            #members
        })
    }
}

/// A field with an #[opt]: an option.
struct Opt<'a> {
    name: &'a Ident,
    ty:   &'a Type,
    attr: OptAttr,
    doc:  Vec<String>,
}

/// An option's superblock field: what it's on - its OptHost - and how it's
/// read on one, `t`, and written there, to `new`.
fn sb_field(a: &OptAttr) -> Option<(Ident, TokenStream, TokenStream)> {
    // the head: what either state of a superblock has its fields on
    let head = |host: &Ident| match host == "Sb" {
        true => crate::tokens::derived(host, "head"),
        false => host.clone(),
    };
    Some(match a.sb.as_ref()? {
        SbField::Field { host, field } =>
            (head(host), quote!(t.#field.get()), quote!({ t.#field.set(new); Ok::<(), ()>(()) })),
        SbField::Accessors { host, getter } => {
            let setter = format_ident!("set_{getter}_checked");
            (head(host), quote!(t.#getter()), quote!(t.#setter(new)))
        }
    })
}

/// An option's type, opt::name, and its impl Opt: the @index'th.
fn option(index: usize, f: &Opt<'_>) -> syn::Result<TokenStream> {
    let index = Literal::usize_unsuffixed(index);
    let (name, ty) = (f.name, f.ty);
    let a = &f.attr;
    let o = quote!(crate::opts);
    let bound = |b: &Option<Expr>| match b {
        Some(b) => quote!(Some(#b)),
        None    => quote!(None),
    };
    let (min, max) = (bound(&a.min), bound(&a.max));

    let flags = &a.flags;
    let flags = quote!(0 #(| #o::OptFlags::#flags.into_bits())*);
    // its value, of its field's, `stored`
    let from_stored = match is_int(ty) {
        true  => quote!(#o::int_from_sb(self, u64::from(stored), Self::BOUNDS, err)),
        false => quote!(#o::value_from_sb(self, #o::SbValue::from_stored(stored), err)),
    };
    let (in_sb, from_sb) = match sb_field(a) {
        Some((host, read, _)) => (quote!(true), quote! {
            if <#host as #o::OptHost>::MEMBER != dev.is_some() {
                return None;
            }
            let stored = <#host as #o::OptHost>::with(superblock, dev.unwrap_or(0), |t| #read)?;
            Some(#from_stored.map(#o::OptValue::#name))
        }),
        None => (quote!(false), quote!(None)),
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
            pub const BOUNDS: #o::Bounds<#ty> = #o::Bounds { min: #min, max: #max };
        }

        impl #o::Opt for #name {
            fn index(&self) -> usize { Self::INDEX }
            fn name(&self) -> &'static str { #label }
            fn flags(&self) -> #o::OptFlags { Self::FLAGS }
            fn ty(&self) -> #o::OptType { <#ty as #o::OptValueType>::TYPE }
            fn in_sb(&self) -> bool { #in_sb }

            // superblock, not sb: an option's named that, and in here it's its type
            fn from_sb(&self, superblock: &crate::format::Sb<crate::util::vstructs::Unvalidated>,
                       dev: Option<u32>, err: Option<&mut crate::util::Printbuf>)
                -> Option<Result<#o::OptValue, crate::errcode::BchError>>
            {
                #from_sb
            }

            fn hint(&self) -> Option<&'static str> { #hint }
            fn help(&self) -> Option<&'static str> { #help }

            fn parse(&self, fs: Option<&crate::fs::Fs>, val: Option<&[u8]>,
                     mut err: Option<&mut crate::util::Printbuf>)
                -> Result<#o::OptValue, crate::errcode::BchError>
            {
                if let Some(err) = err.as_deref_mut() {
                    err.indent_add_nextline(2);
                }
                #o::parse_value::<#ty>(self, fs, val, Self::BOUNDS, err).map(#o::OptValue::#name)
            }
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
        let attr = match &a.meta {
            syn::Meta::Path(_) => OptAttr::default(),
            _ => a.parse_args().map_err(|e| Error::new(e.span(), format!("{ident}: #[opt]: {e}")))?,
        };
        opts.push(Opt { name: ident, ty: &f.ty, attr, doc: f.attrs.iter().filter_map(doc_of).collect() });
    }

    let types = opts.iter().enumerate().map(|(i, f)| option(i, f)).collect::<syn::Result<Vec<_>>>()?;
    let c_names = opts.iter().map(|f| {
        let name = std::ffi::CString::new(f.name.to_string()).expect("an identifier has no NUL");
        Literal::c_string(&name)
    });
    // DEFAULTS starts zeroed: an option without a default is 0
    let defaults = opts.iter().filter_map(|f| {
        let (n, d) = (f.name, f.attr.default.as_ref()?);
        Some(quote!(opts.#n = #d;))
    });

    let names: Vec<_> = opts.iter().map(|f| f.name).collect();
    let tys: Vec<_> = opts.iter().map(|f| f.ty).collect();
    let set_names: Vec<_> = names.iter().map(|n| format_ident!("set_{n}")).collect();

    let (given, peek, mutn) = (format_ident!("{name}Given"), format_ident!("{name}Peek"), format_ident!("{name}Mut"));

    // What reads each option of a form: a getter each, @out(T) of @read(n),
    // field n's value - an Option, of those given - and get(), by option, a
    // @get of @value(n).
    let readers = |out: &dyn Fn(&Type) -> TokenStream, read: &dyn Fn(&Ident) -> TokenStream,
                   get: TokenStream, value: &dyn Fn(&Ident) -> TokenStream| -> TokenStream {
        let outs = opts.iter().map(|f| out(f.ty));
        let reads = opts.iter().map(|f| read(f.name));
        let values = opts.iter().map(|f| value(f.name));
        quote! {
            pub fn get(&self, option: &dyn crate::opts::Opt) -> #get {
                match option.index() {
                    #(opt::#names::INDEX => #values,)*
                    i => panic!("not an option: {i}"),
                }
            }

            #(pub fn #names(&self) -> #outs { #reads })*
        }
    };

    // What writes each option's field: @recv, and @store(n), which stores v
    // in field n - through &mut, or as published, its writer's.
    let writers = |recv: TokenStream, store: &dyn Fn(&Ident) -> TokenStream| -> TokenStream {
        let stores: Vec<_> = names.iter().map(|n| store(n)).collect();
        quote! {
            pub fn apply(#recv, src: &#given) {
                #(if let Some(v) = src.#names { #stores; })*
            }

            pub fn set_value(#recv, v: crate::opts::OptValue) {
                match v {
                    #(crate::opts::OptValue::#names(v) => #stores,)*
                }
            }

            #(pub fn #set_names(#recv, v: #tys) { #stores; })*
        }
    };
    let o = quote!(crate::opts);
    let readers_opts = readers(&|t| quote!(#t), &|n| quote!(self.#n),
                               quote!(#o::OptValue), &|n| quote!(#o::OptValue::#n(self.#n)));
    let readers_given = readers(&|t| quote!(Option<#t>), &|n| quote!(self.#n),
                                quote!(Option<#o::OptValue>), &|n| quote!(self.#n.map(#o::OptValue::#n)));
    let readers_peek = readers(&|t| quote!(#t), &|n| quote!(self.#n.get()),
                               quote!(#o::OptValue), &|n| quote!(#o::OptValue::#n(self.#n.get())));
    let writers_opts = writers(quote!(&mut self), &|n| quote!(self.#n = v));
    let writers_given = writers(quote!(&mut self), &|n| quote!(self.#n = Some(v)));
    let writers_published = writers(quote!(&self), &|n| quote!(self.#n.set(v)));

    let as_bool = opts.iter().map(|f| {
        let n = f.name;
        match matches!(f.ty, Type::Path(p) if p.path.is_ident("bool")) {
            true  => quote!(Self::#n(v) => Some(v),),
            false => quote!(Self::#n(_) => None,),
        }
    });

    let to_sb = opts.iter().map(|f| {
        let n = f.name;
        let o = quote!(crate::opts);
        // its field's value of it, `new`
        let to_stored = match is_int(f.ty) {
            true  => quote!(#o::int_to_sb(&opt::#n, u64::from(v)).try_into().map_err(|_| ())?),
            false => quote!(#o::SbValue::to_stored(v)),
        };
        match sb_field(&f.attr) {
            Some((host, read, write)) => quote! {
                Self::#n(v) => #o::field_to_sb::<#host>(sb, dev, &opt::#n, |t| {
                    let new = #to_stored;
                    let changed = #read != new;
                    (#write).map(|()| changed)
                }),
            },
            None => quote!(Self::#n(_) => Ok(false),),
        }
    });

    let or_defaults = names.iter().map(|n| format_ident!("{n}_or_default"));
    let nr = Literal::usize_unsuffixed(opts.len());
    let slices = input.attrs.iter().filter(|a| a.path().is_ident("slice"))
        .map(|a| a.parse_args::<Slice>())
        .collect::<syn::Result<Vec<_>>>()?;
    // an #[opt] key not its own is its value in an enum slice it's in
    for f in &opts {
        if let Some((k, _)) = f.attr.slots.iter().find(|(k, _)| !f.attr.flags.contains(k) ||
                !slices.iter().any(|s| s.fields.is_none() && s.flag == *k)) {
            return Err(Error::new_spanned(k, format!("{}: {k}: not an #[opt] key, nor an enum slice of \
                                                      options with the {k} flag it has", f.name)));
        }
    }
    let slices = slices.iter().map(|s| s.expand(&opts)).collect::<syn::Result<Vec<_>>>()?;

    Ok(quote! {
        #(#slices)*

        pub const NR: usize = #nr;

        /// An option and its value: a variant each, its field's name and type.
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, PartialEq)]
        pub enum OptValue {
            #(#names(#tys),)*
        }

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
        }

        impl #name {
            #readers_opts
            #writers_opts
        }

        /// The options given - mount options, as parsed: each an Option.
        #[derive(Clone, Copy, Default)]
        pub struct #given {
            #(pub #names: Option<#tys>,)*
        }

        impl #given {
            /// None given: what a preset of some is made from, `..NONE`.
            pub const NONE: Self = Self { #(#names: None,)* };

            #readers_given
            #writers_given
            #(pub fn #or_defaults(&self) -> #tys { self.#names.unwrap_or(#name::DEFAULTS.#names) })*
        }

        impl #peek {
            #readers_peek

            /// A copy: each option as it was when it was read, not all as of
            /// one moment.
            pub fn load(&self) -> #name {
                #name {
                    #(#names: self.#names.get(),)*
                }
            }
        }

        impl #mutn {
            #writers_published
        }

        impl crate::opts::OptValue {
            pub fn opt(&self) -> &'static dyn crate::opts::Opt {
                match self {
                    #(Self::#names(_) => &opt::#names,)*
                }
            }

            /// Shown as @flags say. Against @fs, or without one @sb: a
            /// target's, a label's names are theirs.
            pub fn to_text(&self, out: &mut crate::util::Printbuf, fs: Option<&crate::fs::Fs>,
                           sb: Option<&crate::format::Sb<crate::util::vstructs::Unvalidated>>,
                           flags: crate::opts::OptShowFlags) {
                match *self {
                    #(Self::#names(v) => crate::opts::value_to_text(v, out, &opt::#names, fs, sb, flags),)*
                }
            }

            /// A bool option's value, as a bool: None for another option's.
            pub fn as_bool(self) -> Option<bool> {
                match self {
                    #(#as_bool)*
                }
            }

            /// Set in @sb - for a device option, in member @dev's: whether
            /// that changed it.
            pub fn to_sb(self, sb: &mut crate::init::dev::DiskSb, dev: Option<u32>)
                -> Result<bool, crate::errcode::BchError>
            {
                match self {
                    #(#to_sb)*
                }
            }
        }
    })
}
