// SPDX-License-Identifier: GPL-2.0
//! `#[derive(Init)]`: `T::init()`, a pin-init initializer for a struct.
//!
//! Every field is zeroed but a field with `#[init(EXPR)]`, which is
//! initialized from EXPR: a type's real initializer, or a struct's own
//! init().
//!
//! init() fails with the crate's InitError, or the struct's
//! `#[init(error = TYPE)]`: an initializer may fail - a percpu rwsem
//! allocates - with one, or an error that converts to one; the infallible
//! ones convert from Infallible. Then the fields initialized so far are
//! dropped, and init() fails with it.
//!
//! Forgetting one is a compile error, not a zeroed lock: a field without
//! `#[init]` is zeroed - by place.rs's field_init(), unless a placed type
//! lives there - which only a Zeroable type takes: plain data is, a type
//! with invariants, or a struct holding one, isn't. core's atomics are
//! zeroed as values: they're as Zeroable as their integers, but pin_init has
//! no impl for them, and the orphan rule allows none here.
//!
//! The struct is dropped whole, after its teardown: so a field's Drop must
//! do nothing to what the teardown already put away.
//!
//! The struct needs `#[pin_data]` too, ahead of the derives - pin_init!()
//! needs its projections - and `#[pin]` on a field whose initializer is a
//! PinInit, not an Init: a lock, a struct's init().
//!
//! Or, with `#[init(by_value)]`, for a struct nothing needs pinned, every
//! #[init] a value, and no `#[pin_data]`: init() is an Init, by init!(), and
//! `T::new()` makes it by value, a struct literal - made where its caller has
//! it, as any value returned - and its drop is a plain Drop.
//!
//! `#[init_args(PARAMS)]` on the struct: parameters init() takes, for its
//! fields' #[init] initializers to use - what a field can't be zeroed
//! before, as a BackRef to its owner: `#[init_args(fs: &Fs)]`, init(fs). The
//! initializer borrows them, as an edition 2024 impl Trait captures them.
//!
//! `#[init_for(TYPE)]` on a generic struct: init() is TYPE's alone, the one
//! instance it's made as - InodeInfo<New>.
//!
//! `#[borrows(f)]` on a field: it's made right after field f, so its
//! initializer can use f's binding - a &mut f, or Pin<&mut> if f is #[pin].
//! It's declared before f, so dropped before it: declared after, it's an
//! error. What it keeps of f is a BackRef, made unsafely until this is what
//! checks that.
//!
//! And each field is a Field<N>, one without #[init] is zeroed only if no
//! placed type lives there, and a placed struct's init() takes its At: a
//! value's place - place.rs. A placed type with #[init_args] is given them
//! by its field's `#[placed_args(EXPRS)]`. A Placed<C, A> or PlacedSum<P, A>
//! field is made with at(), around its #[init]: the A it names must be its
//! own place, or it won't compile.
//!
//! A field with `#[init_locked(P, "name")]` is a Locked whose data is placed
//! in it, `#[placed(Base.field.*)]`: made here, new_lock!(<- the data's
//! init(), P, "name"), the data given its AtInner. Each struct's Enclosing is
//! here too: itself, or - placed in a Wrapper - its parent, so what's placed
//! in a Locked's data has the struct holding the lock for its parent.
//!
//! A field `w: ReffedWork<f, R>` - a work item, running fn f, holding a ref
//! on R's count - or a CancelledWork<f>, holding none, cancelled as it drops,
//! and so only a struct's first field; or a DelayedWork<f, R>, the same after
//! a delay, its timer with a lockdep class too - is made here too, with all
//! it needs, as the field is the
//! one place it's declared: f as a type, a braced struct beside the fn f in
//! scope here - over a generic parent's parameters, f<T> - and its
//! WorkFunc - the field's At, and run(), the call to f; and the field's
//! initializer, ReffedWork::new() given the At, with a
//! lockdep class of its own - a static in this generated code, one per
//! field, as a static in ReffedWork's generic code wouldn't be. An
//! RcuCallback<f>, an rcu_head running f a grace period on, is made the same
//! way, with no class.
//!
//! A field that's a journal pin, or an array of them, is made here too: each
//! pin at its place, flushed by the struct's PinHolder for that place
//! (journal/pins.rs) - so a struct holding one doesn't build without it.

use proc_macro2::{Literal, TokenStream, TokenTree};
use quote::{quote, ToTokens as _};
use syn::punctuated::Punctuated;
use syn::{Attribute, Data, DataStruct, DeriveInput, Error, Expr, ExprLit, Fields, FnArg, GenericArgument, Ident,
          Lit, PathArguments, Token, Type};

use crate::place;

pub(crate) fn derive(input: DeriveInput) -> syn::Result<TokenStream> {
    let args = match input.attrs.iter().find(|a| a.path().is_ident("init_args")) {
        Some(a) => Some(a.parse_args_with(Punctuated::<FnArg, Token![,]>::parse_terminated)?),
        None => None,
    };
    // the name C has it by, as the lockdep classes are named
    let parent = match input.attrs.iter().find(|a| a.path().is_ident("type_name_of")) {
        Some(a) => a.parse_args::<Ident>()?.to_string(),
        None => input.ident.to_string(),
    };
    let Data::Struct(DataStruct { fields, .. }) = &input.data else {
        return Err(Error::new_spanned(&input, format!("{parent}: #[derive(Init)] is for a struct")));
    };
    let (err, by_value) = init_attrs(&input.attrs)?;
    let new = match by_value {
        true  => Some(new(&input, &parent, fields, args.clone())?),
        false => None,
    };
    let inst = &input.ident;
    let (impl_g, ty_g, where_c) = input.generics.split_for_impl();
    let inst_ty = quote!(#inst #ty_g);
    let has_lifetimes = input.generics.lifetimes().next().is_some();

    let mut inits = Vec::new();
    /* each field: what it borrows, and where its initializer starts in inits */
    let mut starts = Vec::new();
    let mut field_impls = vec![place::field_impls(&input)?];
    let mut at: Option<&Type> = None;
    for (i, f) in fields.iter().enumerate() {
        let Some(name) = &f.ident else {
            return Err(Error::new_spanned(f, format!("{parent}: #[derive(Init)] is for named fields")));
        };
        let borrows = f.attrs.iter().find(|a| a.path().is_ident("borrows")).map(|a| a.parse_args::<Ident>()).transpose()?;
        starts.push((name, borrows, inits.len()));
        let (ty, has) = (&f.ty, |n: &str| f.attrs.iter().any(|a| a.path().is_ident(n)));
        let cfg: Vec<_> = f.attrs.iter().filter(|a| a.path().is_ident("cfg")).collect();
        let cfg = quote!(#(#cfg)*);

        let init = match f.attrs.iter().find(|a| a.path().is_ident("init")) {
            Some(a) => Some(initializer(a, name)?),
            None => None,
        };
        inits.push(cfg.clone());
        if has("placed_at") {
            at = Some(ty);
            inits.push(quote!(#name: at,));
            continue;
        }
        if let Some(a) = f.attrs.iter().find(|a| a.path().is_ident("placed_args")) {
            let args = a.parse_args_with(Punctuated::<syn::Expr, Token![,]>::parse_terminated)?;
            let args = args.iter();
            let n = name.to_string();
            inits.push(quote!(#name <- unsafe {
                <Self as crate::util::place::InitAt<{ crate::util::place::name(#n) }, _>>::init((#(#args,)*))
            },));
            continue;
        }
        if let Some(a) = f.attrs.iter().find(|a| a.path().is_ident("init_locked")) {
            let args: TokenStream = a.parse_args()?;
            let n = name.to_string();
            /* a placed lock: its At around it, its data's AtInner in it */
            let field = if is_placed(ty) {
                quote!(crate::util::place::at::<Self, { crate::util::place::name(#n) }, _, #err>(
                    |at| crate::util::place::Placed::new(at, lock(inner))))
            } else {
                quote!(lock(inner))
            };
            inits.push(quote!(#name <- {
                let lock = |inner| crate::new_lock!(
                    <- <<<Self as crate::util::place::Field<{ crate::util::place::name(#n) }>>::Type
                        as crate::util::place::Wrapper>::Inner>::init(inner), #args);
                unsafe {
                    crate::util::place::at_inner::<Self, { crate::util::place::name(#n) }, _, #err>(
                        |inner| #field)
                }
            },));
            continue;
        }
        if let Some(placed) = placed_type(ty) {
            let value = init.unwrap_or_else(|| quote!(::pin_init::zeroed()));
            let n = name.to_string();
            inits.push(quote!(#name <- {
                let value = #value;
                unsafe {
                    crate::util::place::at::<Self, { crate::util::place::name(#n) }, _, #err>(
                        |at| crate::util::place::#placed::new(at, value))
                }
            },));
            continue;
        }
        if let (None, Some((kind, func))) = (&init, reffed_work_fn(&parent, name, ty)?) {
            if has_lifetimes {
                return Err(Error::new_spanned(name, format!("{parent}.{name}: a {kind}'s parent has no lifetimes")));
            }
            if kind == "CancelledWork" && i != 0 {
                return Err(Error::new_spanned(name, format!("{parent}.{name}: a CancelledWork is its parent's \
                                                             first field, dropped before what its run uses")));
            }
            field_impls.push(work_func(&cfg, &input.vis, &input.generics, &inst_ty, name, func));
            let w = work_init(&parent, name, kind, &err)?;
            inits.push(quote!(#name <- #w,));
            continue;
        }
        if let (None, Some(pins)) = (&init, journal_pins(&parent, name, ty)?) {
            inits.push(quote!(#name: unsafe { #pins },));
            continue;
        }
        inits.push(match (init, crate::zeroable::atomics_as_integers(ty)) {
            (Some(init), _) => quote!(#name <- #init,),
            // zeroed as it is with its atomics' integers, which is Zeroable:
            // pin_init has none for an atomic
            (None, Some(int)) => quote!(#name: {
                let _ = <#int as ::pin_init::Zeroable>::zeroed;
                unsafe { ::core::mem::zeroed() }
            },),
            (None, None) => {
                let init = place::field_init(name);
                quote!(#name <- #init,)
            }
        });
    }

    let inits = init_order(&parent, starts, inits)?;

    // What's placed in it has it for its parent - or, it placed in a Wrapper,
    // the struct holding that
    let enclosing = match at {
        Some(ty) if is_at_inner(ty) => quote! {
            #[automatically_derived]
            unsafe impl #impl_g crate::util::place::Enclosing for #inst_ty #where_c {
                type Visible = <Self as crate::util::place::Contained>::Parent;
                const VISIBLE_OFFSET: usize = <#ty>::OFFSET
                    + <<#ty as crate::util::place::Place>::Base as crate::util::place::Enclosing>::VISIBLE_OFFSET;
            }
        },
        _ => quote! {
            #[automatically_derived]
            unsafe impl #impl_g crate::util::place::Enclosing for #inst_ty #where_c {
                type Visible = Self;
                const VISIBLE_OFFSET: usize = 0;
            }
        },
    };

    // An At is crate-private, as place.rs is - so is an init() taking one
    let (vis, at_param) = match at {
        Some(ty) => (quote!(pub(crate)), Some(quote!(at: #ty))),
        None => (quote!(pub), None),
    };
    let args = args.iter().flatten();
    let params = at_param.into_iter().chain(args.map(|a| a.to_token_stream()));
    let init_impl = match input.attrs.iter().find(|a| a.path().is_ident("init_for")) {
        Some(a) => a.parse_args::<Type>().map(|ty| quote!(impl #ty))?,
        None => quote!(impl #impl_g #inst_ty #where_c),
    };

    let (init_ty, init_mac) = match by_value {
        true  => (quote!(Init), quote!(init)),
        false => (quote!(PinInit), quote!(pin_init)),
    };

    Ok(quote! {
        #new
        #[automatically_derived]
        #init_impl {
            /// Zeroed, but for its #[init] fields: see #[derive(Init)].
            #vis fn init(#(#params),*) -> impl ::pin_init::#init_ty<Self, #err> {
                ::pin_init::#init_mac!(Self {
                    #(#inits)*
                }? #err)
            }
        }
        #(#field_impls)*
        #enclosing
    })
}

/// #[init(by_value)]'s new(): a struct literal, each #[init] field its EXPR
/// and the rest zeroed.
fn new(input: &DeriveInput, parent: &str, fields: &Fields, args: Option<Punctuated<FnArg, Token![,]>>)
    -> syn::Result<TokenStream>
{
    let inits = fields.iter().map(|f| {
        let Some(name) = &f.ident else {
            return Err(Error::new_spanned(f, format!("{parent}: #[derive(Init)] is for named fields")));
        };
        let cfg = f.attrs.iter().filter(|a| a.path().is_ident("cfg"));
        let value = match f.attrs.iter().find(|a| a.path().is_ident("init")) {
            Some(a) => a.parse_args::<Expr>()?.into_token_stream(),
            None => quote!(::pin_init::zeroed()),
        };
        Ok(quote!(#(#cfg)* #name: #value,))
    }).collect::<syn::Result<Vec<_>>>()?;
    let args = args.iter().flatten();
    let inst = &input.ident;
    let (impl_g, ty_g, where_c) = input.generics.split_for_impl();

    Ok(quote! {
        #[automatically_derived]
        impl #impl_g #inst #ty_g #where_c {
            /// Zeroed, but for its #[init] fields: see #[derive(Init)].
            pub fn new(#(#args),*) -> Self {
                Self { #(#inits)* }
            }
        }
    })
}

/// A struct's #[init(error = TYPE, by_value)]: what its init() fails with,
/// and whether it's made by value too, by new().
pub(crate) fn init_attrs(attrs: &[Attribute]) -> syn::Result<(Type, bool)> {
    let mut err = syn::parse_quote!(crate::InitError);
    let mut by_value = false;
    if let Some(a) = attrs.iter().find(|a| a.path().is_ident("init")) {
        a.parse_nested_meta(|m| {
            if m.path.is_ident("error") {
                err = m.value()?.parse::<Type>()?;
            } else if m.path.is_ident("by_value") {
                by_value = true;
            } else {
                return Err(m.error("#[init(error = TYPE, by_value)] on a struct: what its init() fails with, \
                                    and whether it's made by value too, by new()"));
            }
            Ok(())
        })?;
    }
    Ok((err, by_value))
}

/// #[ATTR(EXPR)] or #[ATTR(EXPR, ERRCODE)]'s initializer: EXPR, or EXPR
/// failing with Errcode::ERRCODE - by init_or(). #[late]'s too.
pub(crate) fn initializer(a: &Attribute, name: &Ident) -> syn::Result<TokenStream> {
    let toks: Vec<TokenTree> = a.parse_args::<TokenStream>()?.into_iter().collect();
    // ERRCODE is an ident after the last comma outside brackets - a comma in
    // EXPR's turbofish is followed by more than that
    let errcode = match toks.iter().rposition(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ',')) {
        Some(i) if i > 0 && i + 2 == toks.len() => match &toks[i + 1] {
            TokenTree::Ident(err) => Some((i, err.clone())),
            _ => None,
        },
        _ => None,
    };
    match errcode {
        Some((i, err)) => {
            let init: TokenStream = toks[..i].iter().cloned().collect();
            Ok(quote!(crate::errcode::init_or(#init, crate::errcode::Errcode::#err)))
        }
        None if !toks.is_empty() => Ok(toks.into_iter().collect()),
        None => {
            let attr = a.path().to_token_stream();
            Err(Error::new_spanned(a, format!("{name}: #[{attr}(EXPR)] or #[{attr}(EXPR, ERRCODE)]: the field's \
                                               initializer, and the Errcode its failure is")))
        }
    }
}

/// The fields' initializers, @inits from each of @fields' starts, in the order
/// they're made: declared, but a field that borrows another - #[borrows(f)] -
/// made right after it. It's declared before what it borrows, so it's
/// dropped first; declared after, it's an error.
fn init_order(parent: &str, fields: Vec<(&Ident, Option<Ident>, usize)>, inits: Vec<TokenStream>)
    -> syn::Result<Vec<TokenStream>>
{
    let ends = fields.iter().skip(1).map(|f| f.2).chain([inits.len()]);
    let mut order: Vec<_> = fields.iter().zip(ends).map(|((name, _, start), end)| (*name, &inits[*start..end])).collect();

    for (i, (name, borrows, _)) in fields.iter().enumerate() {
        let Some(b) = borrows else { continue };
        match fields.iter().position(|f| f.0 == b) {
            None => return Err(Error::new_spanned(b, format!("{parent}.{name} borrows {b}, which isn't a field"))),
            Some(j) if j < i => return Err(Error::new_spanned(b, format!(
                "{parent}.{name} borrows {b}, declared before it: it'd be dropped after what it borrows"))),
            Some(_) => {}
        }
        let f = order.remove(order.iter().position(|o| o.0 == *name).expect("a field"));
        order.insert(order.iter().position(|o| o.0 == b).expect("a field") + 1, f);
    }
    Ok(order.into_iter().flat_map(|(_, init)| init.iter().cloned()).collect())
}

/// Whether field type @ty is a Placed<C, A>.
pub(crate) fn is_placed(ty: &Type) -> bool {
    matches!(ty, Type::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "Placed"))
}

/// Field type @ty's, if it's a Placed<C, A> or a PlacedSum<P, A>: made
/// with at(), around its #[init].
fn placed_type(ty: &Type) -> Option<&Ident> {
    let Type::Path(p) = ty else { return None };
    p.path.segments.last().map(|s| &s.ident).filter(|i| *i == "Placed" || *i == "PlacedSum")
}

/// Whether At type @ty is an AtInner: its struct placed in a Wrapper.
fn is_at_inner(ty: &Type) -> bool {
    matches!(ty, Type::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "AtInner"))
}

// ── Journal pin fields ──────────────────────────────────────────────────────

/// Field @name's journal pins, if field type @ty is one - a Pin - or an
/// array of them: each made at its place, for its flush to be the parent's
/// PinHolder for that place.
fn journal_pins(parent: &str, name: &Ident, ty: &Type) -> syn::Result<Option<TokenStream>> {
    let new = |at: TokenStream| quote!(crate::journal::pins::Pin::new::<Self, crate::field!(#at)>());
    match ty {
        Type::Array(a) if is_journal_pin(&a.elem) => {
            let Expr::Lit(ExprLit { lit: Lit::Int(len), .. }) = &a.len else {
                return Err(Error::new_spanned(&a.len, format!("{parent}.{name}: an array of journal pins is \
                                                               made pin by pin - its length a literal")));
            };
            let pins = (0..len.base10_parse::<usize>()?).map(|i| {
                let i = Literal::usize_unsuffixed(i);
                new(quote!(#name[#i]))
            });
            Ok(Some(quote!([#(#pins),*])))
        }
        _ if is_journal_pin(ty) => Ok(Some(new(quote!(#name)))),
        _ => Ok(None),
    }
}

/// Whether @ty is a journal pin: core's Pin always has its pointer argument.
fn is_journal_pin(ty: &Type) -> bool {
    matches!(ty, Type::Path(p) if p.path.segments.last().is_some_and(|s|
        (s.ident == "Pin" || s.ident == "JournalEntryPin") && s.arguments.is_empty()))
}

// ── ReffedWork fields ───────────────────────────────────────────────────────

/// The work type and f, if field type @ty is a ReffedWork<f, R>, a
/// CancelledWork<f>, a DelayedWork<f, R> or an RcuCallback<f>: f a bare name - f<T> in a generic
/// parent - the fn in scope here that it runs, its type made here, beside it.
fn reffed_work_fn<'a>(parent: &str, name: &Ident, ty: &'a Type) -> syn::Result<Option<(&'a Ident, &'a Ident)>> {
    let Type::Path(p) = ty else { return Ok(None) };
    let Some(last) = p.path.segments.last()
        .filter(|s| s.ident == "ReffedWork" || s.ident == "CancelledWork" || s.ident == "DelayedWork"
                    || s.ident == "RcuCallback") else {
        return Ok(None)
    };
    let PathArguments::AngleBracketed(args) = &last.arguments else { return Ok(None) };
    match args.args.first() {
        Some(GenericArgument::Type(Type::Path(f)))
            if f.qself.is_none() && f.path.leading_colon.is_none() && f.path.segments.len() == 1 =>
            Ok(Some((&last.ident, &f.path.segments[0].ident))),
        f => Err(Error::new_spanned(f, format!("{parent}.{name}: a {}'s function is named bare, as the fn in \
                                                scope here - its type is made beside it: `use` it", last.ident))),
    }
}

/// Field @name's work function f, as a type: f's struct, as visible as the
/// parent its At names, and its WorkFunc - the field's At, and the call.
fn work_func(cfg: &TokenStream, vis: &syn::Visibility, generics: &syn::Generics, inst_ty: &TokenStream,
             name: &Ident, f: &Ident) -> TokenStream
{
    let n = name.to_string();
    let types: Vec<_> = generics.type_params().map(|p| &p.ident).collect();
    let (impl_g, _, where_c) = generics.split_for_impl();
    quote! {
        #cfg
        #[doc(hidden)]
        #[allow(non_camel_case_types)]
        #vis struct #f<#(#types),*> {
            _p: ::core::marker::PhantomData<fn() -> (#(#types,)*)>,
        }
        #cfg
        #[automatically_derived]
        impl #impl_g crate::os::workqueue::WorkFunc for #f<#(#types),*> #where_c {
            type At = crate::util::place::At<#inst_ty, { crate::util::place::name(#n) }>;
            fn run(p: &#inst_ty) {
                #f(p)
            }
        }
    }
}

/// Field @name's initializer, of @parent: the @kind work, given its At, its
/// lockdep class named for the field - and a DelayedWork's timer's, for the
/// field's timer.
fn work_init(parent: &str, name: &Ident, kind: &Ident, err: &Type) -> syn::Result<TokenStream> {
    let n = name.to_string();
    let c_str = |s: String| s.parse::<Literal>()
        .map_err(|_| Error::new_spanned(name, format!("{parent}.{name}: no C string of the name")));
    let work_class = c_str(format!("c\"{parent}.{name}\""))?;
    let class = if kind == "DelayedWork" {
        let timer_class = c_str(format!("c\"{parent}.{name}.timer\""))?;
        quote!(((#work_class, ::kernel::static_lock_class!()), (#timer_class, ::kernel::static_lock_class!())))
    } else {
        quote!((#work_class, ::kernel::static_lock_class!()))
    };
    let w = match kind == "RcuCallback" {
        true  => quote!(crate::util::rcu::RcuCallback::new),
        false => quote!({
            #[cfg(kernel)]
            let class = #class;
            #[cfg(not(kernel))]
            let class = ();
            move |at| crate::os::workqueue::#kind::new(at, class)
        }),
    };
    Ok(quote! {
        // SAFETY: run into the field, by pin_init!()
        unsafe {
            crate::util::place::at::<Self, { crate::util::place::name(#n) }, _, #err>(#w)
        }
    })
}
