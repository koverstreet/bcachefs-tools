// SPDX-License-Identifier: GPL-2.0
//! An enum's declaration, #[stable_enum]'s: each variant
//! with its doc, its columns and its value - and a key type's, its value's
//! type, `deleted(c::Deleted)`:
//!
//!   #[arm_columns(..)]   columns, each a const fn of the enum, a variant's
//!                        written #[COLUMN(..)]:
//!     NAME: FLAGS          a set of #[flags] FLAGS, by its names - a
//!                          btree's flags
//!     NAME: set(ENUM)      a set of ENUM's values, its #[mask]'s - a
//!                          btree's key types
//!     NAME: enum([closed,] K: REPR[, nr][, mask(SET: REPR[, le])])
//!                          an enum K of the same variants, valued by the
//!                          column: its fn is K's variant - a recovery pass's
//!                          stable id - and K's set, as #[mask]
//!     NAME: value(T)       a T, any const expression
//!   #[mask(NAME: REPR[, le])]
//!                        NAME, the enum's set: a bit per value, REPR's bits
//!                        wide - REPR an integer, or [uN; n] - with le, in
//!                        bytes, so it's stored as it is, little-endian
//!   NAME_arms!(cb [pre]) cb! { [pre] (name, value, [Type], [column]..), .. }:
//!                        the variants as a list's rows, for what expands
//!                        them - a table
//!
//! An open enum's enum and value columns are Options, for the values no
//! variant has, and its sets empty. A value is an integer literal or any
//! const expression - BCH_VERSION(1, 40) - and one not written the last's
//! plus one. Where the values are small literals, a column's fn is a table
//! load, not a match: the kernel is built without jump tables, so a match is a
//! compare tree, too big to inline.
//! tagged_union!'s tag enum is one, its arms the union's.

use proc_macro2::{Delimiter, Ident, Literal, TokenStream, TokenTree};
use quote::{format_ident, quote, ToTokens};
use syn::punctuated::Punctuated;

use crate::cstruct::{doc_of, int_bits, int_of, parse_variant, split_commas, EnumDef, EnumKind, EnumVariant};
use crate::tokens::comma_list;

pub(crate) struct Arm {
    pub docs:  Vec<String>,
    pub name:  Ident,
    /// What it prints as, `#[label("..")]`, where that isn't its name
    pub label: Option<String>,
    /// Its value's type, `name(Type)`
    pub ty:    Option<syn::Type>,
    pub value: syn::Expr,
    pub cols:  Vec<Cell>,
}

/// An #[arm_columns] column: a set of a #[stable_enum(flags)]'s flags, or of
/// another enum's values, a bit each; another enum's variant, of the arm's
/// name; or a value of a type.
pub(crate) enum Column {
    Flags(syn::Type),
    Set(syn::Type),
    /// The enum, and its set: `enum(.., mask(SET: REPR))`
    Enum(EnumDef, Option<Mask>),
    Value(syn::Type),
}

pub(crate) type Columns = Vec<(Ident, Column)>;

/// An enum's set, `mask(SET: REPR[, le])`: SET, REPR's bits wide - an
/// integer, or `[uN; n]`, n of them. With le, it's stored little-endian - its
/// words are bytes - so it's its own on-disk form, a superblock field's type.
pub(crate) struct Mask {
    set:  Ident,
    repr: Ident,
    /// how many REPRs: more than one, and the set is no one integer
    n:    u32,
    le:   bool,
}

fn mask_of(args: TokenStream) -> Result<Mask, String> {
    const SYNTAX: &str = "expected mask(SET: REPR[, le]), REPR uN or [uN; n]";
    let (mut set, mut le) = (None, false);
    for part in comma_list(args) {
        match part.as_slice() {
            [TokenTree::Ident(l)] if l == "le" => le = true,
            [TokenTree::Ident(s), c, TokenTree::Ident(r)] if is_punct(Some(c), ':') =>
                set = Some((s.clone(), r.clone(), 1)),
            [TokenTree::Ident(s), c, TokenTree::Group(g)] if is_punct(Some(c), ':') && g.delimiter() == Delimiter::Bracket =>
                match g.stream().into_iter().collect::<Vec<_>>().as_slice() {
                    [TokenTree::Ident(r), semi, TokenTree::Literal(n)] if is_punct(Some(semi), ';') =>
                        set = Some((s.clone(), r.clone(), n.to_string().parse().map_err(|_| SYNTAX)?)),
                    _ => return Err(SYNTAX.into()),
                },
            _ => return Err(SYNTAX.into()),
        }
    }
    let (set, repr, n) = set.ok_or("mask(SET: REPR[, le]): no SET: REPR")?;
    Ok(Mask { set, repr, n, le })
}

/// An arm's #[COLUMN(..)]: a set's names, or an enum or value column's value.
#[derive(Clone)]
pub(crate) enum Cell {
    Names(Vec<Ident>),
    Value(syn::Expr),
}

impl Cell {
    fn names(&self) -> &[Ident] {
        match self {
            Cell::Names(n) => n,
            Cell::Value(_) => &[],
        }
    }

    /// An enum or value column's: arms() gives each arm's its value.
    fn value(&self) -> &syn::Expr {
        match self {
            Cell::Value(v) => v,
            Cell::Names(_) => unreachable!("an enum or value column's cell is a value"),
        }
    }
}

fn is_punct(t: Option<&TokenTree>, c: char) -> bool {
    matches!(t, Some(TokenTree::Punct(p)) if p.as_char() == c)
}

/// #[arm_columns(NAME: FLAGS | NAME: set(ENUM) | NAME: enum(..) | NAME: value(T), ..)]
pub(crate) fn columns(args: TokenStream) -> Result<Columns, String> {
    const SYNTAX: &str = "#[arm_columns(NAME: FLAGS | NAME: set(ENUM) | NAME: enum(..) | NAME: value(T), ..)]";
    let ty = |ts: TokenStream| syn::parse2::<syn::Type>(ts).map_err(|e| format!("{SYNTAX}: {e}"));
    comma_list(args).into_iter().map(|c| Ok(match c.as_slice() {
        [TokenTree::Ident(n), colon, TokenTree::Ident(kind), TokenTree::Group(g)]
            if is_punct(Some(colon), ':') && g.delimiter() == Delimiter::Parenthesis && kind == "set" =>
            (n.clone(), Column::Set(ty(g.stream())?)),
        [TokenTree::Ident(n), colon, TokenTree::Ident(kind), TokenTree::Group(g)]
            if is_punct(Some(colon), ':') && g.delimiter() == Delimiter::Parenthesis && kind == "enum" =>
            { let (e, mask) = tag_enum_masked(g.stream())?; (n.clone(), Column::Enum(e, mask)) }
        [TokenTree::Ident(n), colon, TokenTree::Ident(kind), TokenTree::Group(g)]
            if is_punct(Some(colon), ':') && g.delimiter() == Delimiter::Parenthesis && kind == "value" =>
            (n.clone(), Column::Value(ty(g.stream())?)),
        [TokenTree::Ident(n), colon, rest @ ..] if is_punct(Some(colon), ':') && !rest.is_empty() =>
            (n.clone(), Column::Flags(ty(rest.iter().cloned().collect())?)),
        _ => return Err(SYNTAX.to_string()),
    })).collect()
}

/// `[closed,] K: REPR[, nr][, mask(SET: REPR[, le])]`: an enum, and its set
/// if it has one - an enum column's, or a tagged union's tag enum.
pub(crate) fn tag_enum_masked(args: TokenStream) -> Result<(EnumDef, Option<Mask>), String> {
    let (mut rest, mut mask) = (Vec::new(), None);
    for part in comma_list(args) {
        match part.as_slice() {
            [TokenTree::Ident(m), TokenTree::Group(g)] if m == "mask" && g.delimiter() == Delimiter::Parenthesis =>
                mask = Some(mask_of(g.stream())?),
            _ => rest.push(part.into_iter().collect::<TokenStream>()),
        }
    }
    Ok((tag_enum(quote!(#(#rest),*))?, mask))
}

/// The arms of @body: `[#[COLUMN(..)]..] name[(Type)] [= value]`, a value not
/// written the last's plus one. With @typed, each has its Type.
pub(crate) fn arms(body: TokenStream, columns: &Columns, typed: bool) -> Result<Vec<Arm>, String> {
    let mut arms = Vec::new();
    // the last value written, and how many arms after it this one is
    let mut base: (Option<syn::Expr>, u64) = (None, 0);
    for v in split_commas(body) {
        let (v, attrs, ty) = parse_variant(v).map_err(|e| e.to_string())?;
        let name = v.name;
        if typed && ty.is_none() {
            return Err(format!("{name}: an arm is `name(Type) [= value]`"));
        }
        let mut cols: Vec<Option<Cell>> = vec![None; columns.len()];
        for a in attrs {
            let path = a.path();
            let i = columns.iter().position(|(c, _)| path.is_ident(c))
                .ok_or_else(|| format!("{name}: #[{}]: not one of its #[arm_columns]", quote!(#path)))?;
            let err = |e: syn::Error| format!("{name}: #[{}(..)]: {e}", columns[i].0);
            cols[i] = Some(match columns[i].1 {
                Column::Enum(..) | Column::Value(_) => Cell::Value(a.parse_args().map_err(err)?),
                _ => Cell::Names(a.parse_args_with(Punctuated::<Ident, syn::Token![,]>::parse_terminated)
                    .map_err(err)?.into_iter().collect()),
            });
        }
        let value = match v.value {
            Some(val) => {
                base = (Some(val.clone()), 0);
                val
            }
            None => {
                let k = Literal::u64_unsuffixed(base.1);
                match &base.0 {
                    None => syn::parse_quote!(#k),
                    Some(b) => match int_of(b) {
                        Some(n) => {
                            let n = Literal::u64_unsuffixed(n + base.1);
                            syn::parse_quote!(#n)
                        }
                        None => syn::parse_quote!((#b) + #k),
                    },
                }
            }
        };
        base.1 += 1;
        let cols = columns.iter().zip(cols).map(|((c, col), cell)| match (col, cell) {
            (_, Some(cell)) => Ok(cell),
            (Column::Enum(..) | Column::Value(_), None) => Err(format!("{name}: no #[{c}(..)]")),
            (Column::Flags(_) | Column::Set(_), None) => Ok(Cell::Names(Vec::new())),
        }).collect::<Result<_, _>>()?;
        arms.push(Arm { docs: v.docs, name, label: v.label, ty, value, cols });
    }
    // the entries are one shape: every arm's (name, value, Type, ..), or every one's (name, value, ..)
    if arms.iter().any(|a| a.ty.is_some()) && arms.iter().any(|a| a.ty.is_none()) {
        return Err("an arm with a type and one without: every arm has its type, or none does".into());
    }
    Ok(arms)
}

/// The #[stable_enum(@kind)] @item: `#[repr(uN)] pub enum NAME { arms }`.
pub(crate) fn declaration(kind: EnumKind, item: syn::ItemEnum) -> Result<TokenStream, String> {
    let name = item.ident.clone();
    let err = |m: String| format!("{name}: {m}");
    let (mut repr, mut docs, mut own_to_text, mut nr) = (None, Vec::new(), false, false);
    let (mut columns, mut mask) = (Vec::new(), None);
    for a in &item.attrs {
        let args = || a.parse_args::<TokenStream>().map_err(|e| err(e.to_string()));
        match a.path().get_ident().map(|i| i.to_string()).as_deref() {
            Some("repr")        => repr = Some(a.parse_args::<Ident>().map_err(|e| err(e.to_string()))?),
            Some("own_to_text") => own_to_text = true,
            Some("nr")          => nr = true,
            Some("arm_columns") => columns = self::columns(args()?).map_err(err)?,
            Some("mask")        => mask = Some(mask_of(args()?).map_err(err)?),
            Some("doc")         => docs.extend(doc_of(a)),
            _ => {
                let path = a.path();
                return Err(err(format!("#[{}]: not one of #[stable_enum]'s", quote!(#path))));
            }
        }
    }
    let repr = repr.filter(|r| int_bits(&r.to_string()).is_some())
        .ok_or_else(|| err("#[repr(uN)]: its integer type".into()))?;
    let e = EnumDef { kind, name: name.clone(), docs, repr, variants: Vec::new(), own_to_text, nr };
    let arms = arms(item.variants.to_token_stream(), &columns, false).map_err(err)?;

    let mut out = generate(&e, &arms, &columns);
    out.extend(entries(&name, &arms));
    for (i, (_, col)) in columns.iter().enumerate() {
        if let Column::Enum(k, mask) = col {
            out.extend(enum_of(k, arms.iter().map(|a| (a, a.cols[i].value()))));
            if let Some(mask) = mask {
                out.extend(set_of(k, &arms, mask).map_err(err)?);
            }
        }
    }
    match &mask {
        Some(m) => out.extend(set_of(&e, &arms, m).map_err(err)?),
        None if e.kind == EnumKind::Closed => out.extend(bit_enum(&e, &arms)),
        None => {}
    }
    Ok(out)
}

/// `[closed,] NAME: REPR[, nr]`: a tag enum's, or an enum column's.
pub(crate) fn tag_enum(args: TokenStream) -> Result<EnumDef, String> {
    let (mut kind, mut name, mut nr) = (EnumKind::Open, None, false);
    for part in comma_list(args) {
        match part.as_slice() {
            [TokenTree::Ident(c)] if c == "closed" => kind = EnumKind::Closed,
            [TokenTree::Ident(c)] if c == "open" => {}
            [TokenTree::Ident(c)] if c == "nr" => nr = true,
            [TokenTree::Ident(n), c, TokenTree::Ident(r)] if is_punct(Some(c), ':') =>
                name = Some((n.clone(), r.clone())),
            _ => return Err("expected [closed,] NAME: REPR[, nr]".into()),
        }
    }
    let Some((name, repr)) = name else {
        return Err("an enum needs NAME: REPR".into());
    };
    Ok(EnumDef { kind, name, docs: Vec::new(), repr, variants: Vec::new(),
                  own_to_text: false, nr })
}

/// Enum @e of @arms, each valued by its expression.
fn enum_of<'a>(e: &EnumDef, arms: impl Iterator<Item = (&'a Arm, &'a syn::Expr)>) -> TokenStream {
    let repr = &e.repr;
    let def = EnumDef {
        variants: arms.map(|(a, v)| EnumVariant {
            name:   a.name.clone(),
            // an expression's type may not be the enum's, BCH_VERSION()'s
            // u64: as a list's value is, it's cast
            value:  Some(match int_of(v) {
                Some(_) => v.clone(),
                None => syn::parse_quote!((#v) as #repr),
            }),
            label:  a.label.clone(),
            docs:   a.docs.clone(),
        }).collect(),
        ..e.clone()
    };
    enum_gen(&def)
}

/// A closed enum without a #[mask]: its sets are C's flags words, of usize,
/// a bit past its largest value.
fn bit_enum(e: &EnumDef, arms: &[Arm]) -> TokenStream {
    let name = &e.name;
    // a negative value, unlocked's -1, isn't a bit
    let nr = past_largest(arms.iter().map(|a| { let n = &a.name; quote!(#name::#n as i64) }), quote!(i64));
    bit_enum_impl(e, quote!(usize), quote!(crate::types::bits_to_longs(#nr as usize)))
}

/// Enum @e's BitEnum: its sets in @word words, @words of them.
fn bit_enum_impl(e: &EnumDef, word: TokenStream, words: TokenStream) -> TokenStream {
    let (name, repr) = (&e.name, &e.repr);
    let (bit, from_bit) = match e.kind {
        EnumKind::Closed => (quote!(self as usize), quote!(#repr::try_from(bit).ok().and_then(Self::try_from_bits))),
        _                => (quote!(self.0 as usize), quote!(#repr::try_from(bit).ok().map(Self))),
    };
    quote! {
        impl crate::data_structures::enum_set::BitEnum for #name {
            type Word = #word;
            type Bits<S: ::bitvec::store::BitStore<Mem = #word>> = ::bitvec::array::BitArray<[S; #words]>;
            fn bit(self) -> usize { #bit }
            fn from_bit(bit: usize) -> Option<Self> { #from_bit }
        }
    }
}

/// #[mask(SET: REPR[, le])] on enum @e: SET, EnumSet<@e> - its flags,
/// `SET::arm`, and its const fns. Its words are REPR's, up to u32, or with
/// le, bytes. A set of one REPR is that integer, into_bits() and from_bits().
pub(crate) fn set_of(e: &EnumDef, arms: &[Arm], mask: &Mask) -> Result<TokenStream, String> {
    let name = &e.name;
    let Mask { set, repr: set_repr, n, le } = mask;
    let repr_bits = match set_repr.to_string().as_str() {
        "u128" if *le => 128,
        r => int_bits(r).ok_or("#[mask(SET: REPR)]: REPR is u8 to u64, or with le, u128")?,
    };
    let bits = repr_bits * n;
    let word_bits = if *le { 8 } else { repr_bits.min(32) };
    let (word, words) = (format_ident!("u{word_bits}"), (bits / word_bits) as usize);
    let bit_enum = bit_enum_impl(e, quote!(#word), quote!(#words));
    let (bit, int) = match e.kind {
        EnumKind::Closed => (quote!(v as usize), quote!(as i64)),
        _                => (quote!(v.0 as usize), quote!(.0 as i64)),
    };
    // every named value fits: of() takes any of them
    let past = past_largest(arms.iter().map(|a| { let n = &a.name; quote!(#name::#n #int) }), quote!(i64));
    let too_many = format!("{name}: more values than #[mask({set}: {set_repr})] has bits");
    let names: Vec<&Ident> = arms.iter().map(|a| &a.name).collect();
    // a variant's flag, unless a method of the set has its name - BkeyType's
    // set: that one's a set by From, as any value is
    const METHODS: &[&str] = &["FULL", "empty", "all", "of", "try_of", "has", "into_bits", "from_bits",
        "known", "contains", "intersects", "union", "is_empty", "len", "set"];
    let flags: Vec<&Arm> = arms.iter().filter(|a| !METHODS.contains(&a.name.to_string().as_str())).collect();
    let flag_names: Vec<_> = flags.iter().map(|a| &a.name).collect();
    let docs = flags.iter().map(|a| { let d = &a.docs; quote!(#(#[doc = #d])*) });
    let shifts: Vec<Literal> = (0..words).map(|i| Literal::u32_unsuffixed(i as u32 * word_bits)).collect();
    let idx: Vec<Literal> = (0..words).map(Literal::usize_unsuffixed).collect();
    let doc = format!("A set of {name}s: its flags, a bit each - {bits} of them.");
    let full = (e.kind != EnumKind::Closed).then(|| quote! {
        /// Every value its bits hold, named or not.
        pub const FULL: Self = Self(::bitvec::array::BitArray::new([#word::MAX; #words]), ::core::marker::PhantomData);
    });
    // REPR as its words are stored: an le set's, little-endian
    let repr_stored = match repr_bits {
        16.. if *le => { let u = format_ident!("U{repr_bits}"); quote!(::zerocopy::byteorder::little_endian::#u) }
        _ => quote!(#set_repr),
    };
    // A set of one REPR is that integer
    let int = (*n == 1).then(|| quote! {
        impl crate::data_structures::enum_set::EnumSet<#name> {
            pub const fn into_bits(self) -> #set_repr {
                let d = &self.0.data;
                0 #(| (d[#idx] as #set_repr) << #shifts)*
            }

            pub const fn from_bits(b: #set_repr) -> Self {
                Self(::bitvec::array::BitArray::new([#((b >> #shifts) as #word),*]), ::core::marker::PhantomData)
            }
        }

        // its bits, any of them
        impl crate::types::IntRepr for #set {
            type Bits = #set_repr;
            fn into_bits(self) -> #set_repr { self.into_bits() }
            fn try_from_bits(v: #set_repr) -> Option<Self> { Some(Self::from_bits(v)) }
        }
        impl crate::types::Total for #set {}
    });
    // as a field, its members by name: kvdb's - bits of its word, its integer
    // in its byte order. An le set is a little-endian word, a native set of
    // one word a native-endian one; two words aren't one. A set of n REPRs
    // is them, an array.
    let type_info = if *n > 1 {
        Some(quote! {
            impl crate::typeinfo::TypeInfo for #set {
                const INFO: &'static crate::typeinfo::StructInfo = &crate::typeinfo::StructInfo {
                    name:   stringify!(#set),
                    size:   ::core::mem::size_of::<#set>(),
                    shape:  crate::typeinfo::Shape::Struct,
                    fields: &[crate::typeinfo::FieldInfo {
                        name:   "words",
                        offset: 0,
                        kind:   crate::typeinfo::FieldKind::Array {
                            elem:   &{ use crate::typeinfo::OpaqueKind as _; crate::typeinfo::KindOf::<#repr_stored>::KIND },
                            n:      #n as usize,
                            stride: ::core::mem::size_of::<#repr_stored>(),
                        },
                    }],
                };
            }
        })
    } else { (*le || words == 1).then(|| {
        let word = quote!(<#repr_stored as crate::typeinfo::TypeInfo>::INFO);
        let members = arms.iter().map(|a| {
            let (n, label) = (&a.name, a.name.to_string());
            quote! {
                crate::typeinfo::FieldInfo {
                    name:   #label,
                    offset: 0,
                    kind:   crate::typeinfo::FieldKind::Bits {
                        word: #word,
                        lo:   { let v = #name::#n; #bit } as u8,
                        hi:   { let v = #name::#n; #bit } as u8 + 1,
                    },
                }
            }
        });
        quote! {
            impl crate::typeinfo::TypeInfo for #set {
                const INFO: &'static crate::typeinfo::StructInfo = &crate::typeinfo::StructInfo {
                    name:   stringify!(#set),
                    size:   ::core::mem::size_of::<#set>(),
                    shape:  #word.shape,
                    fields: &[#(#members),*],
                };
            }
        }
    }) };

    Ok(quote! {
        const _: () = assert!(#past <= #bits as i64, #too_many);

        #bit_enum

        #[doc = #doc]
        pub type #set = crate::data_structures::enum_set::EnumSet<#name>;

        #[allow(non_upper_case_globals)]
        impl crate::data_structures::enum_set::EnumSet<#name> {
            #(#docs pub const #flag_names: Self = Self::of(#name::#flag_names);)*

            #full

            pub const fn empty() -> Self {
                Self(::bitvec::array::BitArray::ZERO, ::core::marker::PhantomData)
            }

            pub const fn all() -> Self {
                Self::empty() #(.union(Self::of(#name::#names)))*
            }

            /// Panics on a value past its bits.
            pub const fn of(v: #name) -> Self {
                Self(Self::empty().0.with(#bit), ::core::marker::PhantomData)
            }

            pub const fn try_of(v: #name) -> Option<Self> {
                if (#bit) < #bits as usize { Some(Self::of(v)) } else { None }
            }

            /// False for a value past its bits.
            pub const fn has(&self, v: #name) -> bool {
                self.0.test(#bit)
            }

            /// None if it has a bit no variant's: a set from outside.
            pub const fn known(self) -> Option<Self> {
                if Self::all().contains(self) { Some(self) } else { None }
            }

            pub const fn contains(&self, o: Self) -> bool {
                o.0.difference(self.0).count_ones() == 0
            }

            pub const fn intersects(&self, o: Self) -> bool {
                self.0.intersection(o.0).count_ones() != 0
            }

            pub const fn union(self, o: Self) -> Self {
                Self(self.0.union(o.0), ::core::marker::PhantomData)
            }

            pub const fn is_empty(&self) -> bool {
                self.len() == 0
            }

            pub const fn len(&self) -> usize {
                self.0.count_ones()
            }

            pub fn set(&mut self, v: impl Into<Self>, on: bool) {
                if on { *self |= v.into() } else { *self -= v.into() }
            }
        }

        impl<R: Into<#set>> ::core::ops::BitOr<R> for #name {
            type Output = #set;
            fn bitor(self, r: R) -> #set { #set::of(self) | r }
        }

        #int

        #type_info
    })
}

/// Enum @e of @arms, and a const fn of it per column.
pub(crate) fn generate(e: &EnumDef, arms: &[Arm], columns: &Columns) -> TokenStream {
    let mut out = enum_of(e, arms.iter().map(|a| (a, &a.value)));

    let name = &e.name;
    // a tag no arm has: none of a set; no value, so a value's is an Option
    let other = e.kind != EnumKind::Closed;
    let slots = slots(arms);
    let fns: Vec<TokenStream> = columns.iter().enumerate()
        .map(|(i, (col_name, col))| {
            let ty = col.ty(other);
            if let Some(slots) = &slots {
                let n = slots.len();
                let filler = if other { col.none() } else { col.value(&arms[0].name, &arms[0].cols[i], other) };
                let cells = slots.iter().map(|s| match *s {
                    Some(a) => col.value(&arms[a].name, &arms[a].cols[i], other),
                    None    => filler.clone(),
                });
                let lookup = if other {
                    let none = col.none();
                    quote!(let i = self.0 as usize; if i < #n { T[i] } else { #none })
                } else {
                    quote!(T[self as usize])
                };
                return quote! {
                    #[inline]
                    pub const fn #col_name(self) -> #ty {
                        const T: [#ty; #n] = [#(#cells),*];
                        #lookup
                    }
                };
            }
            let arm_names = arms.iter().map(|a| &a.name);
            let values = arms.iter().map(|a| col.value(&a.name, &a.cols[i], other));
            let none = other.then(|| col.none()).map(|n| quote!(_ => #n,));
            quote! {
                pub const fn #col_name(self) -> #ty {
                    match self {
                        #(Self::#arm_names => #values,)*
                        #none
                    }
                }
            }
        })
        .collect();
    if !fns.is_empty() {
        out.extend(quote!(impl #name { #(#fns)* }));
    }
    out
}

/// Each tag's arm, by tag - None for a tag no arm has - if every arm's tag is
/// a small non-negative literal: a column's table.
fn slots(arms: &[Arm]) -> Option<Vec<Option<usize>>> {
    let tags = arms.iter().map(|a| int_of(&a.value)).collect::<Option<Vec<u64>>>()?;
    let n = tags.iter().max()? + 1;
    if n > 256 {
        return None;
    }
    let mut slots = vec![None; n as usize];
    for (a, &t) in tags.iter().enumerate() {
        slots[t as usize].get_or_insert(a);
    }
    Some(slots)
}

/// NAME_arms!(cb [pre]): cb! { [pre] (name, value, [Type], [column]..), .. },
/// an entry per arm - a list's form.
pub(crate) fn entries(name: &Ident, arms: &[Arm]) -> TokenStream {
    let macro_name = format_ident!("{name}_arms");
    let rows = arms.iter().map(|a| {
        let (name, value) = (&a.name, &a.value);
        let ty = a.ty.as_ref().map(arm_path).map(|t| quote!(, #t));
        let cols = a.cols.iter().map(|c| match c {
            Cell::Names(n) => quote!([#(#n),*]),
            Cell::Value(v) => quote!([#v]),
        });
        quote!((#name, #value #ty #(, #cols)*),)
    });
    crate::tokens::list_macro(&macro_name, quote!(#(#rows)*))
}

impl Column {
    /// The const fn's type: an enum or value column's an Option, if @other -
    /// a tag no arm has.
    fn ty(&self, other: bool) -> TokenStream {
        let ty = match self {
            Column::Flags(ty) | Column::Value(ty) => quote!(#ty),
            Column::Set(ty)   => quote!(crate::data_structures::enum_set::EnumSet<#ty>),
            Column::Enum(e, _) => { let n = &e.name; quote!(#n) }
        };
        match self {
            Column::Enum(..) | Column::Value(_) if other => quote!(Option<#ty>),
            _ => ty,
        }
    }

    /// Arm @arm's: its set of @cell's names, its variant of the column's
    /// enum, or its value - Some, if @other makes it an Option.
    fn value(&self, arm: &Ident, cell: &Cell, other: bool) -> TokenStream {
        let v = match self {
            Column::Flags(ty) => cell.names().iter().fold(self.none(), |v, f| quote!(#v.union(#ty::#f))),
            Column::Set(ty)   => cell.names().iter().fold(self.none(), |v, f| quote!(#v.union(crate::data_structures::enum_set::EnumSet::<#ty>::of(#ty::#f)))),
            Column::Enum(e, _) => { let n = &e.name; quote!(#n::#arm) }
            Column::Value(ty) => { let x = cell.value(); quote!(((#x) as #ty)) }
        };
        match self {
            Column::Enum(..) | Column::Value(_) if other => quote!(Some(#v)),
            _ => v,
        }
    }

    /// A tag no arm has: an empty set, no variant or value.
    fn none(&self) -> TokenStream {
        match self {
            Column::Flags(ty) => quote!(#ty::empty()),
            Column::Set(ty)   => quote!(crate::data_structures::enum_set::EnumSet::<#ty>::empty()),
            Column::Enum(..) | Column::Value(_) => quote!(None),
        }
    }
}

/// An arm's type as a path from anywhere in the crate, for macros that expand
/// at their callers.
pub(crate) fn arm_path(ty: &syn::Type) -> TokenStream {
    match ty {
        syn::Type::Path(p) if p.qself.is_none() && p.path.leading_colon.is_none() &&
                              p.path.segments.first().is_some_and(|s| s.ident == "c") => quote!(crate::#ty),
        _ => quote!(#ty),
    }
}

/// Enum @e: the type, its values, and their names.
fn enum_gen(e: &EnumDef) -> TokenStream {
    let repr = &e.repr;
    let names: Vec<&Ident> = e.variants.iter().map(|v| &v.name).collect();

    // A variant with no value counts from the last that has one - not from
    // the one before it, which would make a const chain as long as the enum:
    // too deep for rustc, at PersistentCounter's hundreds. A closed
    // enum's is Rust's own, the one before it plus one.
    let mut out = TokenStream::new();
    let mut values = Vec::new();
    let mut base = None;
    let mut n = 0;
    for (v, EnumVariant { value, .. }) in names.iter().zip(&e.variants) {
        let k = Literal::usize_unsuffixed(n);
        values.push(match (value, base, e.kind) {
            (Some(x), ..) => Some(quote!(#x)),
            (None, _, EnumKind::Closed) => None,
            (None, Some(b), EnumKind::Open) => Some(quote!(Self::#b.0 + #k)),
            (None, None, EnumKind::Open) => Some(quote!(#k)),
        });
        if value.is_some() {
            base = Some(v);
            n = 0;
        }
        n += 1;
    }
    let nr = e.nr.then(|| past_largest(names.iter().map(|v| variant_int(e, v)), quote!(#repr)));

    let name = &e.name;
    let attrs = e.docs.iter().map(|d| quote!(#[doc = #d]));
    let attrs = quote!(#(#attrs)*);
    let docs: Vec<_> = e.variants.iter().map(|v| { let d = &v.docs; quote!(#(#[doc = #d])*) }).collect();
    let discs = values.iter().map(|v| v.as_ref().map(|x| quote!(= #x)));
    let values = values.iter().map(|v| v.as_ref().expect("an open enum's values are all made"));
    let int_impls = (e.kind != EnumKind::Closed).then(|| quote! {
        impl #name {
            pub const fn into_bits(self) -> #repr { self.0 }
        }
        impl crate::types::IntRepr for #name {
            type Bits = #repr;
            fn into_bits(self) -> #repr { self.0 }
            fn try_from_bits(v: #repr) -> Option<Self> { Some(Self(v)) }
        }
        // every integer is one: an LeN field holds it, its or narrower
        impl crate::types::Total for #name {}
        // SAFETY: its integer, every value of which is one
        unsafe impl crate::util::vstructs::Plain for #name {}
    });
    let known_arm = (!names.is_empty()).then(|| quote!(#(Self::#names)|* => Some(self),));
    out.extend(match e.kind {
        EnumKind::Closed => {
            // what it prints as: its label
            let labels = e.variants.iter().map(|v| { let l = e.label(v); quote!(#[label(#l)]) });
            let msg = format!("{name}::from_bits(): not a {name}");
            quote! {
                #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, crate::util::ToText)]
                #[repr(#repr)]
                #[allow(non_camel_case_types)]
                #attrs
                pub enum #name { #(#docs #labels #names #discs,)* }
                impl #name {
                    /// The variant @v is, if it's one.
                    pub const fn try_from_bits(v: #repr) -> Option<Self> {
                        match v {
                            #(x if x == Self::#names as #repr => Some(Self::#names),)*
                            _ => None,
                        }
                    }
                    pub const fn from_bits(v: #repr) -> Self {
                        match Self::try_from_bits(v) { Some(x) => x, None => panic!(#msg) }
                    }
                    pub const fn into_bits(self) -> #repr { self as #repr }
                }
                impl crate::types::IntRepr for #name {
                    type Bits = #repr;
                    fn into_bits(self) -> #repr { self as #repr }
                    fn try_from_bits(v: #repr) -> Option<Self> { Self::try_from_bits(v) }
                }
            }
        }
        EnumKind::Open => quote! {
            #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
            #[repr(transparent)]
            #attrs
            pub struct #name(pub #repr);
            #[allow(non_upper_case_globals)]
            impl #name {
                #(#docs pub const #names: Self = Self(#values);)*
                pub const fn from_bits(v: #repr) -> Self { Self(v) }

                /// It, if it's a variant: a value read from outside may not be.
                #[allow(unreachable_patterns)]
                pub const fn known(self) -> Option<Self> {
                    match self {
                        #known_arm
                        _ => None,
                    }
                }
            }
            const _: () = {
                #[deny(unreachable_patterns)]
                const fn values_distinct(v: #name) {
                    match v {
                        #(#name::#names => (),)*
                        _ => (),
                    }
                }
            };
            #int_impls
        },
    });
    if let Some(nr) = &nr {
        out.extend(quote!(impl #name { pub const NR: #repr = #nr; }));
    }

    let texts = e.variants.iter().map(|v| {
        v.docs.iter().map(|l| l.strip_prefix(' ').unwrap_or(l)).collect::<Vec<_>>().join("\n")
    });
    let unknown = (e.kind == EnumKind::Open).then(|| quote!(_ => "",));
    out.extend(quote! {
        impl #name {
            #[allow(unreachable_patterns)]
            pub const fn doc(self) -> &'static str {
                match self {
                    #(Self::#names => #texts,)*
                    #unknown
                }
            }
        }
    });
    // An array of a value per variant is indexed by it
    let idx = match e.kind {
        EnumKind::Open   => Some(quote!(i.0 as usize)),
        EnumKind::Closed => Some(quote!(i as usize)),
    };
    if let (Some(idx), Some(_)) = (idx, &nr) {
        out.extend(quote! {
            impl<T> core::ops::Index<#name> for [T; #name::NR as usize] {
                type Output = T;
                fn index(&self, i: #name) -> &T { &self[#idx] }
            }
            impl<T> core::ops::IndexMut<#name> for [T; #name::NR as usize] {
                fn index_mut(&mut self, i: #name) -> &mut T { &mut self[#idx] }
            }
        });
        if crate::array_enum::first_not_its_slot(e.variants.iter().map(|v| v.value.as_ref())).is_none() {
            out.extend(crate::array_enum::impl_for(name, &names, e.kind == EnumKind::Open));
        }
    }

    out.extend(names_gen(e, name));
    out.extend(quote! {
        impl crate::typeinfo::TypeInfo for #name {
            const INFO: &'static crate::typeinfo::StructInfo =
                &crate::typeinfo::int_info::<Self>(stringify!(#name), crate::typeinfo::Endian::Native);
        }
    });

    // Zeroed is a value of it - so a struct holding one can be Zeroable:
    // any integer is an open enum's or flags', a closed enum's only if a
    // variant is 0 - as written, or the first, counting from 0
    let has_zero = e.kind != EnumKind::Closed || e.variants.iter().enumerate()
        .any(|(i, v)| match &v.value {
            None    => i == 0,
            Some(x) => int_of(x) == Some(0),
        });
    if has_zero {
        out.extend(quote! {
            // SAFETY: zero is a value of it
            unsafe impl ::pin_init::Zeroable for #name {}
        });
    }

    // any kind is its integer, all of it
    out.extend(quote! {
        unsafe impl crate::util::vstructs::NoUninit for #name {}
        crate::volatile_word!(#name);
    });

    out
}

/// Variant @v of enum @e's integer, as its repr - by the enum's name, so a
/// type-level constant can say it.
fn variant_int(e: &EnumDef, v: &Ident) -> TokenStream {
    let (name, repr) = (&e.name, &e.repr);
    match e.kind {
        EnumKind::Closed => quote!((#name::#v as #repr)),
        EnumKind::Open   => quote!(#name::#v.0),
    }
}

/// One past the largest of @ints, computed in @ty - not the last's: the
/// values needn't be in order, the counters' stable ids aren't. 0 if none
/// is 0 or more.
fn past_largest(ints: impl Iterator<Item = TokenStream>, ty: TokenStream) -> TokenStream {
    let ints: Vec<_> = ints.collect();
    quote!({ let mut n: #ty = 0; #(if (#ints) >= n { n = (#ints) + 1; })* n })
}

/// An enum from an x-macro list - with labelled variants - is named by the
/// list: util/names.rs's Names, its labelled variants' names and values, a
/// flags type's bits. An open or flags one prints through it - ToText, and
/// Display through that - unless it's #[own_to_text]; a closed one derives
/// ToText.
fn names_gen(e: &EnumDef, name: &Ident) -> TokenStream {
    let labelled: Vec<(String, &Ident)> = e.variants.iter()
        .map(|v| (e.label(v), &v.name))
        .collect();
    if labelled.is_empty() {
        return TokenStream::new();
    }

    let n = quote!(crate::util::names);
    let (labels, variants): (Vec<_>, Vec<_>) = labelled.into_iter().unzip();
    let mut out = quote! {
        impl #n::Names for #name {
            const VALUES: &'static [Self] = &[#(Self::#variants),*];
            const NAMES: &'static [&'static str] = &[#(#labels),*];
        }
    };

    let to_text = match e.kind {
        _ if e.own_to_text => None,
        EnumKind::Closed  => None,
        EnumKind::Open    => Some(quote!(#n::prt_name(out, *self, self.0))),
    };
    // A closed enum's derive gives it name(); an open one's is here
    if e.kind == EnumKind::Open && !e.own_to_text {
        out.extend(quote! {
            impl #name {
                /// Its name: None for a value this version has none for.
                #[inline]
                pub fn name(self) -> Option<&'static str> { #n::name_of(self) }
            }
        });
    }
    if let Some(body) = to_text {
        out.extend(quote! {
            impl crate::util::ToText for #name {
                #[inline]
                fn to_text(&self, out: &mut crate::util::Printbuf) { #body }
            }
            crate::display_via_to_text!(#name);
        });
    }
    out
}

