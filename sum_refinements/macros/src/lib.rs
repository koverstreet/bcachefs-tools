// SPDX-License-Identifier: MIT OR Apache-2.0

//! The proc macros of `sum_refinements`; use them through that crate, which
//! documents them.

use proc_macro::TokenStream;
use proc_macro2::{Group, Span, TokenStream as TokenStream2, TokenTree};
use quote::{format_ident, quote, ToTokens};
use syn::parse::{Parse, ParseStream, Parser};
use syn::punctuated::Punctuated;
use syn::visit::Visit;
use syn::{bracketed, parenthesized, parse_quote, Attribute, Expr, FnArg, GenericParam, Generics, Ident, Item,
          ItemEnum, ItemTrait, Lit, LitInt, Pat, Path, PathArguments, ReturnType, Signature, Token, TraitItem,
          TraitItemFn, Type, TypeParam, TypeParamBound, TypePath, Visibility};

/// Makes an enum a sum type that traits can refine.
#[proc_macro_attribute]
pub fn has_sum_refinements(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(sum(attr.into(), item.into()))
}

/// `shared_header_sum!([in module; attrs vis Name<..>] (variant, tag, Type,
/// ..), ..)`: a sum whose values are held by its owner's types, with the tag
/// in a header the variants share. The rows are an x-macro's; columns after a
/// row's type are ignored. `Name` is the owner's type for a value of the
/// whole sum. `in module;`, where it's declared, gives its view a
/// `Name_match!`, which names the view by it where it's used.
///
/// - `#[hook(MACRO)]`: `MACRO!(vis Refinement: Trait)` declares each
///   refinement's type.
/// - `#[payload(T<S>)]`: each variant's payload type, `T` being its row's.
/// - `#[open(name)]`: the sum's view gets a variant `name(K)` for a tag no
///   row has.
/// - `#[forms(for<..> Form<.., _>, .., for<..> A<.., _> => B<.., _>, ..)]`:
///   the owner's forms, `_` standing for what they hold, and the
///   conversions between them that the owner has `From` impls for; `mut`
///   before one that edits the value. Each form of the sum, of each
///   refinement and of each summand is `From` the same form of anything
///   below it.
/// - `#[order(Trait, mut EditTrait)]`: the sum's instances ordered,
///   `Sum<A>: Trait<Sum<B>, Out = Same | Less>`: a conversion may go up it
///   too - in a form that edits, only where it's EditTrait too, if given.
///   Without it, conversions stay in one instance.
#[proc_macro]
pub fn shared_header_sum(input: TokenStream) -> TokenStream {
    expand(shared_sum(input.into()))
}

/// `#[summand(Trait, ..)]` on a sum's payload type: the refinement traits it
/// implements.
#[proc_macro_attribute]
pub fn summand(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(summand_decl(attr.into(), item.into()))
}

/// `#[sum_refinement(Sum => Name)]` on a trait: makes `Name`, the refinement
/// of the sum's variants whose payload implements the trait, and implements
/// the trait for it.
#[proc_macro_attribute]
pub fn sum_refinement(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(refinement(attr.into(), item.into()))
}

/// One step of a refinement's walk: asks the next summand for its traits,
/// or, with every answer in, makes the refinement.
#[doc(hidden)]
#[proc_macro]
pub fn __collect(input: TokenStream) -> TokenStream {
    expand(syn::parse(input).and_then(|w: Walk| w.next()))
}

fn expand(r: syn::Result<TokenStream2>) -> TokenStream {
    r.unwrap_or_else(|e| e.to_compile_error()).into()
}

fn err<T>(at: impl ToTokens, msg: impl std::fmt::Display) -> syn::Result<T> {
    Err(syn::Error::new_spanned(at, msg))
}

fn last_ident(p: &Path) -> &Ident {
    &p.segments.last().expect("a path has a segment").ident
}

/// @tokens with each identifier that @with has tokens for replaced by them -
/// but not a path's later segment, after `::`.
fn replace(tokens: TokenStream2, with: &mut impl FnMut(&Ident) -> Option<TokenStream2>) -> TokenStream2 {
    let mut colons = 0;
    tokens.into_iter().flat_map(|t| {
        let r = match &t {
            TokenTree::Ident(i) if colons < 2 => with(i),
            TokenTree::Group(g) => {
                let mut r = Group::new(g.delimiter(), replace(g.stream(), with));
                r.set_span(g.span());
                Some(TokenTree::Group(r).into())
            }
            _ => None,
        };
        colons = if matches!(&t, TokenTree::Punct(p) if p.as_char() == ':') { colons + 1 } else { 0 };
        r.unwrap_or_else(|| t.into())
    }).collect()
}

/// @form holding @holds: `_` replaced.
fn holding(form: &Type, holds: &Type) -> TokenStream2 {
    replace(form.to_token_stream(), &mut |i| (i == "_").then(|| holds.to_token_stream()))
}

// ── The sum's parameters ─────────────────────────────────────────────────

/// A sum's type parameters, as what's generated splices them, each item
/// followed by a comma so an impl adds its own around them: `d` to declare
/// a type, with defaults; `p` for an impl, bounded; `a` as arguments; `w`,
/// the where clause.
struct SumGenerics {
    decl: Generics,
    d:    TokenStream2,
    p:    TokenStream2,
    a:    TokenStream2,
    w:    TokenStream2,
}

impl SumGenerics {
    fn new(decl: Generics) -> syn::Result<Self> {
        for p in &decl.params {
            match p {
                GenericParam::Type(t) if t.default.is_some() => {}
                GenericParam::Type(t) => return err(t, "a sum's type parameter without a default: a refinement \
                    named without parameters is at the sum's defaults, and its summands' impls are checked there"),
                p => return err(p, "a sum generic over a lifetime or a constant"),
            }
        }
        let d = decl.type_params();
        let p = decl.type_params().map(|t| TypeParam { eq_token: None, default: None, ..t.clone() });
        let a = decl.type_params().map(|t| &t.ident);
        let w = decl.where_clause.iter().flat_map(|w| &w.predicates);
        let (d, p, a, w) = (quote!(#(#d,)*), quote!(#(#p,)*), quote!(#(#a,)*), quote!(#(#w,)*));
        Ok(SumGenerics { decl, d, p, a, w })
    }

    /// @tokens with the sum's parameters in them replaced by @to's.
    fn subst(&self, tokens: impl ToTokens, mut to: impl FnMut(&TypeParam) -> TokenStream2) -> TokenStream2 {
        replace(tokens.to_token_stream(), &mut |i| self.decl.type_params().find(|t| t.ident == *i).map(&mut to))
    }

    fn at_defaults(&self, tokens: impl ToTokens) -> TokenStream2 {
        self.subst(tokens, |t| t.default.to_token_stream())
    }
}

// ── The sum ──────────────────────────────────────────────────────────────

/// A variant, as the sum's macro lists it: `(Name, tag, Type),`, or `(Name,
/// tag),` without a payload.
struct Variant {
    ident: Ident,
    tag:   LitInt,
    ty:    Option<Type>,
}

impl ToTokens for Variant {
    fn to_tokens(&self, out: &mut TokenStream2) {
        let (i, t, ty) = (&self.ident, &self.tag, self.ty.iter());
        out.extend(quote!((#i, #t #(, #ty)*),));
    }
}

impl Variant {
    fn new(ident: Ident, tag: u32, ty: Option<Type>) -> syn::Result<Self> {
        if tag >= 64 {
            return err(ident, "a tag past 63: a refinement's TAGS is a u64");
        }
        Ok(Variant { ident, tag: LitInt::new(&tag.to_string(), Span::call_site()), ty })
    }
}

impl Parse for Variant {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let a;
        parenthesized!(a in input);
        let ident = a.parse()?;
        a.parse::<Token![,]>()?;
        let tag = a.parse::<LitInt>()?.base10_parse()?;
        let ty = a.parse::<Option<Token![,]>>()?.map(|_| a.parse()).transpose()?;
        // an x-macro row's other columns
        a.parse::<TokenStream2>()?;
        input.parse::<Token![,]>()?;
        Variant::new(ident, tag, ty)
    }
}

fn payloads(variants: &[Variant]) -> impl Iterator<Item = (&Variant, &Type)> {
    variants.iter().filter_map(|v| Some((v, v.ty.as_ref()?)))
}

/// A sum, as shared_header_sum! takes it and its macro gives it to a
/// refinement's walk: `[in module; attrs vis Name<..> where ..] (variant,
/// tag, Type), ..`. An enum's attrs are its repr.
struct SumDecl {
    module:   Option<Path>,
    attrs:    Vec<Attribute>,
    vis:      Visibility,
    name:     Ident,
    generics: SumGenerics,
    variants: Vec<Variant>,
}

impl Parse for SumDecl {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let h;
        bracketed!(h in input);
        let module = h.parse::<Option<Token![in]>>()?.map(|_| -> syn::Result<Path> {
            let m = h.parse()?;
            h.parse::<Token![;]>()?;
            Ok(m)
        }).transpose()?;
        let (attrs, vis, name) = (h.call(Attribute::parse_outer)?, h.parse()?, h.parse()?);
        let mut generics: Generics = h.parse()?;
        generics.where_clause = h.parse()?;
        let mut variants = Vec::new();
        while !input.is_empty() {
            variants.push(input.parse()?);
        }
        Ok(SumDecl { module, attrs, vis, name, generics: SumGenerics::new(generics)?, variants })
    }
}

impl ToTokens for SumDecl {
    fn to_tokens(&self, out: &mut TokenStream2) {
        let SumDecl { module, attrs, vis, name, generics, variants } = self;
        let (decl, decl_where, module) = (&generics.decl, &generics.decl.where_clause, module.iter());
        out.extend(quote!([#(in #module;)* #(#attrs)* #vis #name #decl #decl_where] #(#variants)*));
    }
}

impl SumDecl {
    fn attr(&self, name: &str) -> Option<&Attribute> {
        self.attrs.iter().find(|a| a.path().is_ident(name))
    }

    /// The sum as code at @path names it.
    fn at(&self, path: impl ToTokens) -> SumAt<'_> {
        let a = &self.generics.a;
        SumAt { sum: self, this: parse_quote!(#path<#a>) }
    }

    /// What a sum of either kind gets: Sum; itself and each summand as
    /// refinements; and a macro named after it that gives a refinement the
    /// sum.
    fn items(&self) -> syn::Result<(SumAt<'_>, TokenStream2)> {
        let SumDecl { name, generics: SumGenerics { p, w, .. }, variants, .. } = self;
        if variants.iter().all(|v| v.ty.is_none()) {
            return err(name, "a sum with no payloads: no refinements of it would have any");
        }
        let at = self.at(name);
        let this = &at.this;
        // the sum is the refinement of all its variants, and each summand of
        // its one
        let memberships = core::iter::once(at.membership(this, &variants.iter().collect::<Vec<_>>(), true))
            .chain(payloads(variants).map(|(v, ty)| at.membership(ty, &[v], false)))
            .collect::<syn::Result<Vec<_>>>()?;
        let sum_macro = format_ident!("__sum_{name}");
        let items = quote! {
            impl<#p> sum_refinements::Sum for #this where #w {}

            #(#memberships)*

            // Named after the sum, so it's in scope wherever the sum is. Its
            // output is the walk's state: the refinement, then the sum.
            #[doc(hidden)]
            #[allow(unused_macros, non_snake_case)]
            macro_rules! #sum_macro {
                ($($cb:ident)::+ [$($refinement:tt)*]) => {
                    $($cb)::+ ! { [[$($refinement)*] #self] }
                };
            }
            #[doc(hidden)]
            #[allow(unused_imports)]
            pub(crate) use #sum_macro as #name;
        };
        Ok((at, items))
    }
}

/// A sum as code generated for it, or for a refinement, names it: `this`.
struct SumAt<'a> {
    sum:  &'a SumDecl,
    this: Type,
}

impl SumAt<'_> {
    /// @of as the refinement of the variants @own, in any instance of the
    /// sum: the sum's parameters in it replaced by fresh ones, bounded as they
    /// are. `Of` is @of, in the sum's instance; `Kind`, whether it's a
    /// @refinement or a summand.
    fn membership(&self, of: &Type, own: &[&Variant], refinement: bool) -> syn::Result<TokenStream2> {
        let (g, this) = (&self.sum.generics, &self.this);
        if let Type::Path(p) = of && g.decl.type_params().any(|t| p.path.is_ident(&t.ident)) {
            return err(of, "a payload that is the sum's type parameter: a variant is named by its payload's type");
        }
        let fresh = |i: &Ident| format_ident!("__Any{i}").into_token_stream();
        let mut used = Vec::new();
        let ty = g.subst(of, |t| {
            used.push(t.ident.clone());
            fresh(&t.ident)
        });
        let mut fresh_of = |i: &Ident| used.contains(i).then(|| fresh(i));
        let fresh_p = g.decl.type_params().filter(|t| used.contains(&t.ident))
            .map(|t| TypeParam { eq_token: None, default: None, ..t.clone() });
        let fresh_p = replace(quote!(#(#fresh_p,)*), &mut fresh_of);
        let fresh_w = replace(g.w.clone(), &mut fresh_of);
        let has = |v: &Variant| own.iter().any(|o| o.ident == v.ident);
        let tags = own.iter().map(|v| &v.tag);
        // TAGS as a type, a Bit per variant of the sum, in a balanced tree:
        // compared bit by bit, a list is as deep as the sum has variants, which
        // can pass the compiler's recursion limit; a tree, its log
        fn tree(bits: &[bool]) -> TokenStream2 {
            match bits {
                []  => quote!(()),
                [b] => quote!(sum_refinements::__private::Bit<#b>),
                _   => {
                    let (l, r) = bits.split_at(bits.len() / 2);
                    let (l, r) = (tree(l), tree(r));
                    quote!((#l, #r))
                }
            }
        }
        let bits = tree(&self.sum.variants.iter().map(has).collect::<Vec<_>>());
        let SumGenerics { p, w, .. } = g;
        Ok(quote! {
            impl<#p #fresh_p> sum_refinements::SumRefinement<#this> for #ty where #w #fresh_w {
                const TAGS: u64 = 0u64 #(| 1u64 << #tags)*;
                type Tags = #bits;
                type Kind = sum_refinements::__private::Bit<#refinement>;
                type Of = #of;
            }
        })
    }

    /// A Rust enum's impls as a form: the sum's or a refinement's, @own its
    /// variants. `As<W>` is `W`. Retype and Payload are implemented for every
    /// summand, unreachable for those it hasn't, so a trait's impl bounded by
    /// a wider refinement's summands still applies.
    fn enum_form(&self, e: &Ident, own: &[&Variant]) -> TokenStream2 {
        let (SumGenerics { p, a, w, .. }, sum) = (&self.sum.generics, &self.this);
        let this = quote!(#e<#a>);
        let tag = if own.is_empty() {
            // matching on a reference to an empty enum isn't exhaustive
            quote!(match *self {})
        } else {
            let arms = own.iter().map(|v| {
                let (i, t) = (&v.ident, &v.tag);
                let fields = v.ty.as_ref().map(|_| quote!((..)));
                quote!(#e::#i #fields => #t,)
            });
            quote!(match self { #(#arms)* })
        };
        let payloads: Vec<(&Type, TokenStream2)> = payloads(&self.sum.variants).map(|(v, ty)| {
            let i = &v.ident;
            (ty, match own.iter().any(|o| o.ident == *i) {
                true => quote! {
                    #[allow(unreachable_patterns)]
                    match self { #e::#i(x) => x, _ => ::core::unreachable!("a payload of another variant's tag") }
                },
                false => quote!(::core::unreachable!("a refinement's value of a summand it hasn't")),
            })
        }).collect();

        // the enum by value, and by reference, retyped in place
        let forms = [(quote!(), quote!(), quote!(recast)), (quote!('__a,), quote!(&'__a), quote!(recast_ref)),
                     (quote!('__a,), quote!(&'__a mut), quote!(recast_mut))];
        let impls = forms.iter().map(|(lt, r, recast)| {
            let payloads = payloads.iter().map(|(ty, get)| {
                let payload = (!lt.is_empty()).then(|| quote! {
                    impl<#lt #p> sum_refinements::Payload<'__a, #ty> for #r #this where #w {
                        type Ref = #r #ty;

                        #[inline(always)]
                        unsafe fn into_payload(self) -> #r #ty {
                            #get
                        }
                    }
                });
                quote! {
                    impl<#lt #p> sum_refinements::Retype<#ty> for #r #this where #w {
                        #[inline(always)]
                        unsafe fn retype(self) -> #r #ty {
                            #get
                        }
                    }

                    #payload
                }
            });
            quote! {
                impl<#lt #p __W: sum_refinements::SubsetEnum<Sum = #sum> + 'static> sum_refinements::Retype<__W>
                    for #r #this where #w
                {
                    #[inline(always)]
                    unsafe fn retype(self) -> #r __W {
                        unsafe { sum_refinements::__private::#recast(self) }
                    }
                }

                #(#payloads)*
            }
        });

        quote! {
            impl<#p> sum_refinements::Form for #this where #w {
                type Sum = #sum;
                type Holds = Self;
                type As<__W: ?Sized + 'static> = __W;

                #[inline]
                fn tag(&self) -> u32 {
                    #tag
                }
            }

            unsafe impl<#p> sum_refinements::SubsetEnum for #this where #w {}

            #(#impls)*
        }
    }

    /// A view over a form, `@nameTyped<K>`: an enum of @own's variants, each
    /// the form holding its payload, and the Typed impl that makes it - of
    /// refinement @r, or without one, of the sum: its view checks the owner's
    /// Retype::holds() too, and has a variant for other tags if it's #[open].
    /// The sum's, with `in module;`, has `@name_match!(view, T(k) => body)`,
    /// which matches every variant at once, `T` the payload's type at its
    /// defaults.
    fn view(&self, vis: &Visibility, name: &Ident, r: Option<&Type>, own: &[&Variant]) -> syn::Result<TokenStream2> {
        let (SumGenerics { d, p, a, w, .. }, sum) = (&self.sum.generics, &self.this);
        let ident = format_ident!("{name}Typed");
        let holds = r.unwrap_or(sum);
        let (idents, tags): (Vec<_>, Vec<_>) = own.iter().map(|v| (&v.ident, &v.tag)).unzip();
        let types: Vec<&Type> = own.iter().filter_map(|v| v.ty.as_ref()).collect();
        let this = quote!(#ident<__K, #a>);
        // the variants' forms are sized, but Form::As can't say so: an enum's,
        // and a value form's, may not be
        let sized = quote!(#(<__K as sum_refinements::Form>::As<#types>: ::core::marker::Sized,)*);
        let copy = quote!(#(<__K as sum_refinements::Form>::As<#types>: ::core::marker::Copy,)*);

        let open = self.sum.attr("open").map(Attribute::parse_args::<Ident>).transpose()?;
        let (unknown, other) = match (r, &open) {
            (Some(_), _) => (None, quote!(_ => ::core::unreachable!("a refinement's value of a summand it hasn't"))),
            (None, None) => (None, quote!(t => ::core::panic!("a closed sum's value of tag {t}: no row's, or not its payload"))),
            (None, Some(u)) if own.iter().any(|v| v.ident == *u) => {
                return err(u, "a row named as #[open(..)]'s variant, its view's for a value of no row's");
            }
            (None, Some(u)) => (Some(u), quote!(_ => #ident::#u(k))),
        };
        let match_mac = self.sum.module.as_ref().filter(|_| r.is_none()).map(|m| {
            let mac = format_ident!("{name}_match");
            let arms = idents.iter().zip(&types).map(|(i, ty)| {
                let ty = summand_macro(ty).map_or_else(|_| ty.to_token_stream(), |p| p.to_token_stream());
                quote!(#m::#ident::#i($k) => { type $T = #ty; $body })
            });
            let other = unknown.map(|u| quote!(, #u($uk:pat) => $other:expr));
            let unknown = unknown.map(|u| quote!(#m::#ident::#u($uk) => $other,));
            quote! {
                #[allow(unused_macros)]
                macro_rules! #mac {
                    ($v:expr, $T:ident($k:pat) => $body:expr #other $(,)?) => {{
                        #[allow(unused_imports)]
                        use sum_refinements::Form as _;
                        match $v {
                            #(#arms)*
                            #unknown
                        }
                    }};
                }
                #[allow(unused_imports)]
                pub(crate) use #mac;
            }
        });
        let (unknown, k_copy) = (unknown.map(|u| quote!(#u(__K),)), unknown.map(|_| quote!(__K: ::core::marker::Copy,)));
        let guards = own.iter().filter_map(|v| Some((v.ty.as_ref()?, &v.tag))).map(|(ty, tag)| {
            r.is_none().then(|| quote!(if sum_refinements::Retype::<#ty>::holds(&k, 1u64 << #tag)))
        });

        Ok(quote! {
            #[allow(non_camel_case_types)]
            #vis enum #ident<__K: sum_refinements::Form, #d> where #w #sized {
                #(#idents(<__K as sum_refinements::Form>::As<#types>),)*
                #unknown
            }

            // Copy when the forms are: a derive would bound __K instead
            impl<__K: sum_refinements::Form, #p> ::core::clone::Clone for #this where #w #sized #copy #k_copy {
                fn clone(&self) -> Self {
                    *self
                }
            }

            impl<__K: sum_refinements::Form, #p> ::core::marker::Copy for #this where #w #sized #copy #k_copy {}

            impl<#p __K> sum_refinements::Typed<__K> for #holds
                where #w #sized
                      __K: sum_refinements::Form<Sum = #sum, Holds = #holds> #(+ sum_refinements::Retype<#types>)*
            {
                type View = #this;

                #[inline(always)]
                fn view(k: __K) -> Self::View {
                    match sum_refinements::Form::tag(&k) {
                        #(#tags #guards => #ident::#idents(unsafe { sum_refinements::Retype::<#types>::retype(k) }),)*
                        #other
                    }
                }
            }

            #match_mac
        })
    }

    /// `From` impls to each of the owner's forms holding @to - the sum, a
    /// refinement or a summand - from the same form, or for a conversion the
    /// other form, holding anything `Below` it: in @to's instance, or with
    /// `#[order(Trait, mut EditTrait)]`, in one below it by Trait -
    /// EditTrait, for a form that edits. Never from @to itself, so none
    /// overlaps core's `From<T> for T` or the owner's own conversions.
    /// @summand: to a summand only from the same form, as nothing is below
    /// one by variants.
    fn conversions(&self, to: &Type, summand: bool) -> syn::Result<TokenStream2> {
        let (g @ SumGenerics { p, w, .. }, this) = (&self.sum.generics, &self.this);
        // which refinement is below which is the same in every instance:
        // compared at the defaults, so it's decided even where the instance
        // isn't yet - the instances, by the owner's order
        let (this_d, to_d) = (g.at_defaults(this), g.at_defaults(to));
        let order_spec = self.sum.attr("order").map(Attribute::parse_args::<OrderSpec>).transpose()?;
        let forms = match self.sum.attr("forms") {
            Some(a) => a.parse_args_with(Punctuated::<FormSpec, Token![,]>::parse_terminated)?,
            None => Punctuated::new(),
        };
        let v: Type = parse_quote!(__V);
        // between forms, only up the refinements: down the instances is within
        // one, so the owner's From between forms of one type is the only one
        // there is, and inference picks it - an impl that could never apply
        // is still one it weighs
        let impls = forms.into_iter().filter(|f| !(summand && f.dst.is_some())).map(|f| {
            let src = holding(&f.src, &v);
            let (order, out) = match &order_spec {
                Some(OrderSpec { shared, edits }) => {
                    // the sum in the instance it's from, against @to's
                    let from = quote!(<#src as sum_refinements::Form>::Sum);
                    let edits = edits.as_ref().filter(|_| f.edits).map(|e| quote!(#from: #e<#this>,));
                    let out = if f.dst.is_none() {
                        quote!(<#from as #shared<#this>>::Out)
                    } else {
                        quote!(sum_refinements::Same)
                    };
                    (quote!(#src: sum_refinements::Form, #from: #shared<#this>, #edits), out)
                }
                None => (quote!(__V: sum_refinements::SumRefinement<#this, Of = __V>,), quote!(sum_refinements::Same)),
            };
            let (fp, fw) = (f.generics.params.iter(), f.generics.where_clause.iter().flat_map(|w| &w.predicates));
            let (dst, d_v, k) = match &f.dst {
                None => (holding(&f.src, to), src.clone(), quote!(k)),
                Some(d) => {
                    let d_v = holding(d, &v);
                    (holding(d, to), d_v.clone(), quote!(<#d_v as ::core::convert::From<#src>>::from(k)))
                }
            };
            quote! {
                impl<#(#fp,)* #p __V: ?Sized> ::core::convert::From<#src> for #dst
                    where #w #(#fw,)*
                          __V: sum_refinements::Below<#this_d, #to_d, #out>, #order
                          #d_v: ::core::convert::From<#src> + sum_refinements::Retype<#to>
                              + sum_refinements::Form<As<#to> = #dst>,
                {
                    #[inline(always)]
                    fn from(k: #src) -> Self {
                        unsafe { sum_refinements::Retype::<#to>::retype(#k) }
                    }
                }
            }
        });
        Ok(quote!(#(#impls)*))
    }
}

/// The enum's `#[repr]`, which must be an integer and nothing else. With an
/// integer repr each variant is laid out on its own, so a refinement with
/// the same repr lays out each variant as the sum does - SubsetEnum's
/// promise. `repr(C)` lays out every variant by the alignment of all of
/// them, and anything else in a repr isn't copied to the refinements.
fn repr_of(e: &ItemEnum) -> syn::Result<&Attribute> {
    const INTS: [&str; 10] = ["u8", "u16", "u32", "u64", "usize", "i8", "i16", "i32", "i64", "isize"];
    let msg = "a sum with refinements has a primitive representation and nothing else, #[repr(u8)] or another \
               integer: its refinements are laid out as it is";
    let mut reprs = e.attrs.iter().filter(|a| a.path().is_ident("repr"));
    match (reprs.next(), reprs.next()) {
        (Some(a), None) if a.parse_args::<Ident>().is_ok_and(|r| INTS.iter().any(|i| r == i)) => Ok(a),
        (None, _) => err(&e.ident, msg),
        (Some(a), None) | (_, Some(a)) => err(a, msg),
    }
}

fn sum(attr: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    if !attr.is_empty() {
        return err(attr, "#[has_sum_refinements] takes no arguments");
    }
    let e: ItemEnum = syn::parse2(item)?;
    let mut variants = Vec::new();
    let mut next = 0u32;
    for v in &e.variants {
        let tag = match &v.discriminant {
            None => next,
            Some((_, Expr::Lit(syn::ExprLit { lit: Lit::Int(i), .. }))) => i.base10_parse::<u32>()?,
            Some((_, d)) => return err(d, "a discriminant that isn't an integer literal"),
        };
        next = tag + 1;
        let ty = match &v.fields {
            syn::Fields::Unit => None,
            syn::Fields::Unnamed(f) if f.unnamed.len() == 1 => Some(f.unnamed[0].ty.clone()),
            f => return err(f, "a variant with more than one field, or named fields"),
        };
        variants.push(Variant::new(v.ident.clone(), tag, ty)?);
    }

    let s = SumDecl { module: None, attrs: vec![repr_of(&e)?.clone()], vis: e.vis.clone(), name: e.ident.clone(),
                      generics: SumGenerics::new(e.generics.clone())?, variants };
    let (at, items) = s.items()?;
    // the sum is a subset enum of itself
    let form = at.enum_form(&s.name, &s.variants.iter().collect::<Vec<_>>());
    Ok(quote!(#e #items #form))
}

fn shared_sum(input: TokenStream2) -> syn::Result<TokenStream2> {
    let mut s: SumDecl = syn::parse2(input)?;
    if let Some(a) = s.attrs.iter().find(|a| !["hook", "payload", "open", "forms", "order"].iter()
                                                 .any(|n| a.path().is_ident(n))) {
        return err(a, "shared_header_sum! takes #[hook(..)], #[payload(..)], #[open(..)], #[forms(..)] and \
                       #[order(..)]");
    }
    if s.attr("hook").is_none() {
        return err(&s.name, "a shared-header sum without #[hook(MACRO)], which declares a refinement's type");
    }
    // each variant's payload type: #[payload]'s, its `T` the row's type
    let payload = s.attr("payload").map(Attribute::parse_args::<TokenStream2>).transpose()?;
    for v in &mut s.variants {
        let Some(row) = &v.ty else { return err(&v.ident, "a shared-header sum's row without a type") };
        if let Some(template) = &payload {
            let ty = replace(template.clone(), &mut |i| (i == "T").then(|| row.to_token_stream()));
            v.ty = Some(syn::parse2(ty)?);
        }
    }
    let (at, items) = s.items()?;
    let view = at.view(&s.vis, &s.name, None, &s.variants.iter().collect::<Vec<_>>())?;
    let conversions = core::iter::once((&at.this, false)).chain(payloads(&s.variants).map(|(_, ty)| (ty, true)))
        .map(|(to, summand)| at.conversions(to, summand)).collect::<syn::Result<Vec<_>>>()?;
    Ok(quote!(#items #view #(#conversions)*))
}

/// An entry of `#[forms(..)]`: a form, `for<'a> BkeySC<'a, _>` with `_` for
/// what it holds, or a conversion the owner has `From` impls for,
/// `for<'a> &'a BkeyI<_> => BkeySC<'a, _>`.
struct FormSpec {
    edits:    bool,
    generics: Generics,
    src:      Type,
    dst:      Option<Type>,
}

impl Parse for FormSpec {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let edits = input.parse::<Option<Token![mut]>>()?.is_some();
        let generics = if input.parse::<Option<Token![for]>>()?.is_some() { input.parse()? } else { Generics::default() };
        let src = input.parse()?;
        let dst = input.parse::<Option<Token![=>]>>()?.map(|_| input.parse()).transpose()?;
        Ok(FormSpec { edits, generics, src, dst })
    }
}

/// `#[order(Trait)]`, or `#[order(Trait, mut EditTrait)]`: how a value's
/// instance may change in a conversion, and in one by a form that edits.
struct OrderSpec {
    shared: Path,
    edits:  Option<Path>,
}

impl Parse for OrderSpec {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let shared = input.parse()?;
        let edits = input.parse::<Option<Token![,]>>()?
            .map(|_| -> syn::Result<Path> { input.parse::<Token![mut]>()?; input.parse() })
            .transpose()?;
        Ok(OrderSpec { shared, edits })
    }
}

// ── A summand ────────────────────────────────────────────────────────────

/// The type, and a macro of the same name giving its traits to a
/// refinement's walk: in the macro namespace, it's imported with the type.
fn summand_decl(attr: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    let traits = Punctuated::<Path, Token![,]>::parse_terminated.parse2(attr)?;
    let it: Item = syn::parse2(item)?;
    let ident = match &it {
        Item::Struct(s) => &s.ident,
        Item::Enum(e) => &e.ident,
        Item::Union(u) => &u.ident,
        Item::Type(t) => &t.ident,
        it => return err(it, "#[summand] on a struct, enum, union or type alias"),
    };
    let traits = traits.iter();
    let mac = format_ident!("__summand_{ident}");
    Ok(quote! {
        #it

        #[doc(hidden)]
        #[allow(unused_macros, non_snake_case)]
        macro_rules! #mac {
            ($cb:path, [$($state:tt)*] $($answers:tt)*) => {
                $cb! { [$($state)*] $($answers)* (#(#traits,)*) }
            };
        }
        #[doc(hidden)]
        #[allow(unused_imports)]
        pub(crate) use #mac as #ident;
    })
}

/// A payload type's macro: its path, without generic arguments.
fn summand_macro(ty: &Type) -> syn::Result<Path> {
    let Type::Path(TypePath { qself: None, path }) = ty else {
        return err(ty, "a summand named by a path: its #[summand] is a macro of its name");
    };
    let mut path = path.clone();
    for s in &mut path.segments {
        s.arguments = PathArguments::None;
    }
    Ok(path)
}

// ── A refinement ─────────────────────────────────────────────────────────

/// Whether a type names Self, which a refinement's method can't: the
/// refinement isn't its summands' type.
fn names_self(ty: &Type) -> bool {
    struct FindSelf(bool);

    impl Visit<'_> for FindSelf {
        fn visit_type_path(&mut self, p: &TypePath) {
            self.0 |= p.path.segments.first().is_some_and(|s| s.ident == "Self");
            syn::visit::visit_type_path(self, p);
        }
    }

    let mut s = FindSelf(false);
    s.visit_type(ty);
    s.0
}

/// A trait's method, for the blanket impl to dispatch.
struct Method {
    name:     Ident,
    /// the receiver's `self` token, for the body: by hygiene, a `self` the
    /// macro writes wouldn't be the receiver
    self_tok: Token![self],
    args:     Vec<Ident>,
    /// the signature, its arguments renamed __a0..
    sig:      Signature,
}

impl Method {
    fn mutable(&self) -> bool {
        matches!(self.sig.inputs.first(), Some(FnArg::Receiver(r)) if r.mutability.is_some())
    }

    fn parse(f: &TraitItemFn, by_value: bool) -> syn::Result<Self> {
        let sig = &f.sig;
        if sig.constness.is_some() || sig.asyncness.is_some() || sig.unsafety.is_some() || sig.abi.is_some() ||
            sig.variadic.is_some() {
            return err(sig, "a refinement's method that isn't a plain fn");
        }
        if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
            return err(&sig.generics, "a refinement's method with generics");
        }
        let self_tok = match sig.inputs.first() {
            Some(FnArg::Receiver(r)) if r.reference.is_some() != by_value && r.colon_token.is_none() => r.self_token,
            _ if by_value => return err(sig, "a method of a refinement's trait with a lifetime, a reference \
                                              trait, that doesn't take self: it's implemented on references"),
            _ => return err(sig, "a refinement's method that doesn't take &self or &mut self"),
        };
        if let ReturnType::Type(_, t) = &sig.output && names_self(t) {
            return err(t, "a refinement's method returning Self: the refinement's enum isn't its summands' type");
        }

        let mut renamed = sig.clone();
        let mut args = Vec::new();
        for (i, a) in renamed.inputs.iter_mut().skip(1).enumerate() {
            let FnArg::Typed(t) = a else { unreachable!("only the first argument is a receiver") };
            if names_self(&t.ty) {
                return err(&t.ty, "a refinement's method's argument naming Self");
            }
            let ident = format_ident!("__a{i}");
            *t.pat = Pat::Verbatim(ident.to_token_stream());
            args.push(ident);
        }
        Ok(Method { name: sig.ident.clone(), self_tok, args, sig: renamed })
    }

    /// The method in the blanket impl: a match on the tag, @tags, calling
    /// the method of the payload, @types. The impl's bounds admit no other
    /// tag.
    fn dispatch(&self, tr: &TokenStream2, lt: Option<&syn::Lifetime>, tags: &[&LitInt], types: &[&Type])
        -> TokenStream2
    {
        let Method { sig, self_tok, name, args } = self;
        let args = quote!(#(, #args)*);
        // a reference trait's form is consumed for its Payload; the others
        // are borrowed for theirs
        let (tag, lt, callee) = match lt {
            Some(lt) => (quote!(&#self_tok), quote!(#lt),
                         types.iter().map(|ty| quote!(<<Self as sum_refinements::Payload<#lt, #ty>>::Ref as #tr>))
                             .collect::<Vec<_>>()),
            None => (quote!(#self_tok), quote!('_), types.iter().map(|ty| quote!(<#ty as #tr>)).collect()),
        };
        quote! {
            #[inline(always)]
            #sig {
                match sum_refinements::Form::tag(#tag) {
                    #(#tags => #callee::#name(
                        unsafe { sum_refinements::Payload::<#lt, #types>::into_payload(#self_tok) } #args),)*
                    _ => ::core::unreachable!("a refinement's value of a summand it hasn't"),
                }
            }
        }
    }
}

/// A refinement, as `#[sum_refinement]` passes it along the walk:
/// `[Sum => Name] trait ..`.
struct Info {
    sum:      Path,
    /// the refinement's type; none for an edit trait beside a read trait
    r:        Option<Ident>,
    tr:       ItemTrait,
    /// a reference trait's lifetime
    lt:       Option<syn::Lifetime>,
    methods:  Vec<Method>,
    /// whether it gets a blanket impl: not with associated types or consts,
    /// which a refinement couldn't choose
    dispatch: bool,
}

impl Parse for Info {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let a;
        bracketed!(a in input);
        let sum = a.parse()?;
        let r = a.parse::<Option<Token![=>]>>()?.map(|_| a.parse()).transpose()?;
        let tr: ItemTrait = input.parse()?;
        let mut lt = None;
        for p in &tr.generics.params {
            match p {
                GenericParam::Type(_) => {}
                GenericParam::Lifetime(l) if lt.is_none() => lt = Some(l.lifetime.clone()),
                p => return err(p, "a refinement's trait with a const parameter, or a second lifetime"),
            }
        }
        let mut methods = Vec::new();
        let mut dispatch = true;
        for i in &tr.items {
            match i {
                TraitItem::Fn(f) => methods.push(Method::parse(f, lt.is_some())?),
                _ => dispatch = false,
            }
        }
        Ok(Info { sum, r, tr, lt, methods, dispatch })
    }
}

fn refinement(attr: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    let info = quote!([#attr] #item);
    let sum = syn::parse2::<Info>(info.clone())?.sum;
    Ok(quote! {
        #item

        // the sum's macro starts the walk
        #sum!(sum_refinements::__collect [#info]);
    })
}

// ── The walk: each summand asked for its traits ──────────────────────────

/// __collect's input, `[[refinement] sum] answers..`: the walk's state, and
/// each summand's answer so far, the refinement traits it implements,
/// `(Trait, ..,)`.
struct Walk {
    state:   TokenStream2,
    info:    Info,
    sum:     SumDecl,
    answers: Vec<Vec<Path>>,
}

impl Parse for Walk {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let (s, i);
        bracketed!(s in input);
        let state: TokenStream2 = s.fork().parse()?;
        bracketed!(i in s);
        let (info, sum) = (i.parse()?, s.parse()?);
        let mut answers = Vec::new();
        while !input.is_empty() {
            let a;
            parenthesized!(a in input);
            answers.push(Punctuated::<Path, Token![,]>::parse_terminated(&a)?.into_iter().collect());
        }
        Ok(Walk { state, info, sum, answers })
    }
}

impl Walk {
    /// Asks the next summand, or with every answer in, makes the refinement.
    fn next(self) -> syn::Result<TokenStream2> {
        let Some((_, ty)) = payloads(&self.sum.variants).nth(self.answers.len()) else {
            return self.finish();
        };
        let (mac, state) = (summand_macro(ty)?, &self.state);
        let answers = self.answers.iter().map(|a| quote!((#(#a,)*)));
        Ok(quote!(#mac!(sum_refinements::__collect, [#state] #(#answers)*);))
    }

    fn finish(&self) -> syn::Result<TokenStream2> {
        let Info { sum, r, tr, lt, methods, dispatch } = &self.info;
        let (vis, tr_generics, supers, tr) = (&tr.vis, &tr.generics, &tr.supertraits, &tr.ident);
        let supers: Vec<&Path> = supers.iter().filter_map(|b| match b {
            TypeParamBound::Trait(t) if matches!(t.modifier, syn::TraitBoundModifier::None) => Some(&t.path),
            _ => None,
        }).collect();
        let at = self.sum.at(sum);
        let (g, this) = (&self.sum.generics, &at.this);
        let SumGenerics { decl, d, p, a, w } = g;
        // a trait without a type of its own gets a hidden one, for its
        // membership
        let named = r.is_some();
        let r = &r.clone().unwrap_or_else(|| format_ident!("__{tr}"));
        let r_ty: Type = parse_quote!(#r<#a>);

        // the trait's type parameters must be the sum's, and its bounds on
        // them its impls' too
        if let Some(tp) = tr_generics.type_params().find(|tp| !decl.type_params().any(|t| t.ident == tp.ident)) {
            return err(tp, format!("{tr}'s parameter {}, not one of its sum's: a refinement's trait is generic \
                                    over its sum's parameters", tp.ident));
        }
        let tr_args = tr_generics.split_for_impl().1;
        let tr_path = quote!(#tr #tr_args);
        let tr_bounds = tr_generics.type_params().filter(|tp| !tp.bounds.is_empty()).map(|tp| {
            let (t, b) = (&tp.ident, &tp.bounds);
            quote!(#t: #b,)
        });
        let tr_where = tr_generics.where_clause.iter().flat_map(|w| &w.predicates);
        let tr_bounds = quote!(#(#tr_bounds)* #(#tr_where,)*);
        let lt_p = lt.as_ref().map(|lt| quote!(#lt,));

        // a summand's traits are matched by name
        let (own, others): (Vec<_>, Vec<_>) = payloads(&self.sum.variants).zip(&self.answers)
            .partition(|(_, traits)| traits.iter().any(|t| last_ident(t) == tr));
        let (own, types): (Vec<&Variant>, Vec<&Type>) = own.into_iter().map(|(vt, _)| vt).unzip();
        let others: Vec<&Type> = others.into_iter().map(|((_, ty), _)| ty).collect();
        let (idents, tags): (Vec<_>, Vec<_>) = own.iter().map(|v| (&v.ident, &v.tag)).unzip();
        let membership = at.membership(&r_ty, &own, true)?;

        // The trait, for every form holding a refinement within this one -
        // generated here, so the trait's signatures resolve where they were
        // written. The forms must give each summand's Payload - by
        // reference, for a trait without a lifetime: a &self method's from
        // &K, a &mut self method's from &mut K. A subtrait's bound lists its
        // supertraits: the solver can't chain them through Tags.
        let blanket = dispatch.then(|| {
            let (k, payloads) = match lt {
                Some(lt) => (quote!(__K), quote! {
                    #(__K: sum_refinements::Payload<#lt, #types>,
                      <__K as sum_refinements::Payload<#lt, #types>>::Ref: #tr_path,)*
                }),
                None => (quote!(__K: ?Sized), [false, true].iter()
                    .filter(|&&mutable| methods.iter().any(|m| m.mutable() == mutable))
                    .map(|&mutable| {
                        let m = mutable.then(|| quote!(mut));
                        quote! {
                            #(for<'__r> &'__r #m __K: sum_refinements::Payload<'__r, #types, Ref = &'__r #m #types>,)*
                        }
                    }).collect()),
            };
            let methods = methods.iter().map(|m| m.dispatch(&tr_path, lt.as_ref(), &tags, &types));
            quote! {
                impl<#lt_p #p #k> #tr_path for __K
                    where #w #tr_bounds
                          __K: sum_refinements::Form<Sum = #this>,
                          #payloads
                          <__K as sum_refinements::Form>::Holds: sum_refinements::Refines<#this, #r_ty>,
                          #(__K: #supers,)*
                {
                    #(#methods)*
                }
            }
        });

        // An empty trait only marks its summands, so their #[summand] list
        // is its impls (on &'a T, for a reference trait)
        let markers = (methods.is_empty() && *dispatch).then(|| {
            let r = lt.as_ref().map(|lt| quote!(&#lt));
            quote!(#(impl<#lt_p #p> #tr_path for #r #types where #w #tr_bounds {})*)
        });

        // Check the #[summand] lists against the impls, at the sum's
        // defaults, by autoref specialization: __Probe's inherent IS exists
        // only where the impl does, and is found before NotImpl's. Summands
        // that don't list the trait mustn't implement it, and those that do
        // must - checked only where nothing else does: a blanket impl calls
        // each summand's, and an empty trait's impls are generated
        let check = |ty: &Type, listed: bool| {
            let name = last_ident(&summand_macro(ty).expect("checked by the walk")).to_string();
            let t = g.at_defaults(ty);
            let is = match lt {
                Some(_) => quote!((__Probe::<&'static #t>::IS || __Probe::<&'static mut #t>::IS)),
                None    => quote!(__Probe::<#t>::IS),
            };
            let msg = match (listed, lt) {
                (false, _)      => format!("{name} implements {tr}, but its #[summand] doesn't list it"),
                (true, Some(_)) => format!("{name} lists {tr} in its #[summand], but implements it on neither \
                                            &{name} nor &mut {name}"),
                (true, None)    => format!("{name} lists {tr} in its #[summand], but doesn't implement it"),
            };
            quote!(::core::assert!(#is == #listed, #msg);)
        };
        let asserts = others.iter().map(|ty| check(ty, false))
            .chain(types.iter().filter(|_| lt.is_some() || !dispatch).map(|ty| check(ty, true)));
        let tr_at_defaults = g.at_defaults(&tr_path);
        let checks = quote! {
            const _: () = {
                struct __Probe<__T: ?Sized>(::core::marker::PhantomData<*const __T>);

                #[allow(dead_code)]
                impl<#lt_p __T: ?Sized> __Probe<__T> where __T: #tr_at_defaults {
                    const IS: bool = true;
                }

                impl<__T: ?Sized> sum_refinements::__private::NotImpl for __Probe<__T> {}

                #[allow(unused_imports)]
                use sum_refinements::__private::NotImpl as _;
                #(#asserts)*
            };
        };

        let item = if !named {
            quote! {
                #[doc(hidden)]
                #[allow(non_camel_case_types)]
                #vis struct #r<#a>(::core::marker::PhantomData<(#a)>);
            }
        } else if let Some(hook) = self.sum.attr("hook").map(Attribute::parse_args::<Path>).transpose()? {
            // A shared-header sum's refinement: its type, declared by the
            // owner's hook, and its view; From everything below it
            let view = (!own.is_empty()).then(|| at.view(vis, r, Some(&r_ty), &own))
                .transpose()?;
            let into_r = at.conversions(&r_ty, false)?;
            quote! {
                #hook!(#vis #r: #tr_path);

                #view
                #into_r
            }
        } else {
            // An enum's refinement: an enum of some of the sum's variants,
            // laid out like the sum's; without variants, it can't have a repr
            let repr = (!own.is_empty()).then(|| self.sum.attr("repr"));
            let form = at.enum_form(r, &own);
            quote! {
                #repr
                #vis enum #r<#d> where #w {
                    #(#idents(#types) = #tags,)*
                }

                #form

                impl<#p> ::core::convert::From<#r_ty> for #this where #w {
                    fn from(r: #r_ty) -> #this {
                        sum_refinements::Form::widen(r)
                    }
                }

                #(impl<#p> ::core::convert::From<#types> for #r_ty where #w {
                    fn from(x: #types) -> #r_ty {
                        #r::#idents(x)
                    }
                })*
            }
        };

        Ok(quote!(#item #membership #markers #blanket #checks))
    }
}
