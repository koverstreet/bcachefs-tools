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
//!
//! #[in_place(Fut, Make)], on a fn whose first arg is its task's box's home -
//! `&'h mut H`, or `Pin<&'h mut H>` - is also Make, a struct of its other
//! args, and its util::task::MakeTask<H>: the future, made from the home
//! for every lifetime it's lent for. A second arg `&'h R`, of the home's
//! lifetime, is what the box holds for the task - start_held()'s @held -
//! and the MakeTask's R. Make has the fn's generics its args use.

use proc_macro2::{TokenStream, TokenTree};
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::{parse_quote, Error, FnArg, GenericArgument, GenericParam, Generics, Ident, ItemFn, Lifetime,
          PathArguments, Token, Type, Visibility};

pub(crate) struct Fut {
    vis:  Visibility,
    name: Ident,
    make: Option<Ident>,
}

impl Parse for Fut {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let vis = input.parse()?;
        let name = input.parse()?;
        let make = if input.parse::<Option<Token![,]>>()?.is_some() { Some(input.parse()?) } else { None };
        Ok(Fut { vis, name, make })
    }
}

pub(crate) fn in_place(Fut { vis, name: fut, make }: Fut, mut f: ItemFn) -> syn::Result<TokenStream> {
    let vis = if matches!(vis, Visibility::Inherited) { f.vis.clone() } else { vis };
    let make = make.map(|m| make_task(&vis, &fut, &m, &f)).transpose()?;
    let ret = crate::args_stored_once::store_args_once(&mut f)?;
    let (params, args, where_clause) = f.sig.generics.split_for_impl();
    let alias = quote! {
        #vis type #fut #params = impl ::core::future::Future<Output = #ret> + Send #where_clause;
    };
    f.sig.output = parse_quote!(-> #fut #args);
    // the defining use, named
    f.attrs.push(parse_quote!(#[define_opaque(#fut)]));
    Ok(quote!(#alias #f #make))
}

/// The home @ty is a reference to, its lifetime, and whether it's pinned.
fn home_of(ty: &Type) -> Option<(&Lifetime, &Type, bool)> {
    fn reference(ty: &Type) -> Option<(&Lifetime, &Type)> {
        match ty {
            Type::Reference(r) if r.mutability.is_some() => r.lifetime.as_ref().map(|lt| (lt, &*r.elem)),
            _ => None,
        }
    }
    if let Some((lt, h)) = reference(ty) {
        return Some((lt, h, false));
    }
    let Type::Path(p) = ty else { return None };
    let last = p.path.segments.last()?;
    let PathArguments::AngleBracketed(a) = &last.arguments else { return None };
    match (last.ident == "Pin", a.args.first()) {
        (true, Some(GenericArgument::Type(t))) => reference(t).map(|(lt, h)| (lt, h, true)),
        _ => None,
    }
}

fn mentions(tokens: TokenStream, ident: &Ident) -> bool {
    tokens.into_iter().any(|t| match t {
        TokenTree::Ident(i) => i == *ident,
        TokenTree::Group(g) => mentions(g.stream(), ident),
        _ => false,
    })
}

/// @make, the struct of @f's args after the home, and its MakeTask.
fn make_task(vis: &Visibility, fut: &Ident, make: &Ident, f: &ItemFn) -> syn::Result<TokenStream> {
    let mut inputs = f.sig.inputs.iter().map(|a| match a {
        FnArg::Typed(t) => Ok(&*t.ty),
        FnArg::Receiver(r) => Err(Error::new_spanned(r, "a task's fn takes no self")),
    });
    let home = inputs.next().unwrap_or_else(|| Err(Error::new_spanned(&f.sig, "a task's fn takes its home first")))?;
    let Some((lt, h, pinned)) = home_of(home) else {
        return Err(Error::new_spanned(home, "a task's home: `&'h mut H` or `Pin<&'h mut H>`, its lifetime named"));
    };
    let mut tys = inputs.collect::<syn::Result<Vec<_>>>()?;
    let held = match tys.first() {
        Some(Type::Reference(r)) if r.mutability.is_none() && r.lifetime.as_ref() == Some(lt) => Some(&*r.elem),
        _ => None,
    };
    if held.is_some() {
        tys.remove(0);
    }

    // the impl's generics are the fn's but the home's lifetime, which the
    // future's made for; Make's, those its args use
    let mut impl_generics = f.sig.generics.clone();
    impl_generics.params = impl_generics.params.into_iter()
        .filter(|p| !matches!(p, GenericParam::Lifetime(l) if l.lifetime == *lt))
        .collect();
    let mut struct_generics = Generics { where_clause: None, ..impl_generics.clone() };
    struct_generics.params = struct_generics.params.into_iter()
        .filter(|p| {
            let ident = match p {
                GenericParam::Lifetime(l) => &l.lifetime.ident,
                GenericParam::Type(t)     => &t.ident,
                GenericParam::Const(c)    => &c.ident,
            };
            tys.iter().any(|ty| mentions(quote!(#ty), ident))
        })
        .collect();

    let (impl_params, _, where_clause) = impl_generics.split_for_impl();
    let (struct_params, struct_args, _) = struct_generics.split_for_impl();
    let (_, fut_args, _) = f.sig.generics.split_for_impl();
    let name = &f.sig.ident;
    let fields = (0..tys.len()).map(syn::Index::from);
    let home = if pinned { quote!(home) } else { quote!(::core::pin::Pin::into_inner(home)) };
    let (r, held_pat, held_arg) = match held {
        Some(r) => (quote!(#r), quote!(held), quote!(held,)),
        None    => (quote!(()), quote!(_), quote!()),
    };
    let doc = format!(" {name}()'s args after its home: what makes its task's future, as a MakeTask.");

    Ok(quote! {
        #[doc = #doc]
        #vis struct #make #struct_params (#(#vis #tys),*);

        impl #impl_params crate::util::task::MakeTask<#h, #r> for #make #struct_args #where_clause {
            type Fut<#lt> = #fut #fut_args where Self: #lt;

            fn make<#lt>(self, #held_pat: &#lt #r, home: ::core::pin::Pin<&#lt mut #h>) -> #fut #fut_args where Self: #lt {
                #name(#home, #held_arg #(self.#fields),*)
            }
        }
    })
}
