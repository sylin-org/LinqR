//! Spike macros for the LinqR foundation: the explicit `q!` capture frontend, and the
//! `Queryable` / `QueryableEnum` derives that generate everything both frontends need per entity.
//!
//! # `q!(|p| <body>)`
//!
//! Reads the closure's syntax and rewrites it into builder calls. It never runs the body more than
//! once and never inspects resolved types; the emitted code is type-checked by rustc. The
//! expansion is a closure `|p: &Proxy| -> Q<..>`, so it goes wherever an unadorned closure goes:
//! `.query(q!(..))`, `.order_by(q!(..))`, `.select(q!(..))`.
//!
//! Translation rules (everything else is rejected with an error at the offending token):
//!
//! | Source                                  | Expansion                                          |
//! | --------------------------------------- | -------------------------------------------------- |
//! | a sub-expression not mentioning `p`     | captured value, bound as a parameter               |
//! | `p.field`, `p.nested.field`             | typed column accessor                              |
//! | `!x`, `x && y`, `x \|\| y`              | boolean nodes                                      |
//! | `==  !=  <  <=  >  >=`                  | comparison nodes (null-safe for `Option` columns)  |
//! | `+  -  *  /`                            | arithmetic nodes                                   |
//! | `x.method(args)` where `x` mentions `p` | `Ex<T>::method(arena, args)`                       |
//! | `helper(p, args)`                       | `helper(&Proxy, args) -> Pred`, called once        |
//! | `matches!(x, A \| B)`                   | `x == A \|\| x == B`                               |
//! | `(a, b, ..)`, `(a, (b, SortDir::Desc))` | projection tuple (up to 6) / sort keys             |
//! | `NameProj { x: a, y: b }`               | projection into a `#[derive(Projection)]` struct   |
//! | `if c { a } else if d { b } else { e }` | one `CASE WHEN c THEN a WHEN d THEN b ELSE e END`  |
//! | `match x { A \| B => a, C if g => b, _ => c }` | one `CASE`, arms in order; rustc checks exhaustiveness |
//! | `{ let v = ..; .. }`                    | bindings usable in the rest of the block           |

use proc_macro::TokenStream;
use proc_macro2::{Ident, Span, TokenStream as Ts, TokenTree};
use quote::{format_ident, quote, quote_spanned, ToTokens};
use std::cell::RefCell;
use syn::spanned::Spanned;
use syn::{parse_macro_input, BinOp, Block, Error, Expr, ExprClosure, Member, Pat, Result, Stmt, Token, UnOp};

mod derive;

#[proc_macro]
pub fn q(input: TokenStream) -> TokenStream {
    let QInput { entity, closure } = parse_macro_input!(input as QInput);
    match expand(entity.as_ref(), &closure) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// Generates, for a struct with named fields: `<Name>Proxy` (what unadorned closures receive),
/// `<Name>Fields` (typed column accessors `q!` builds from), `F_<FIELD>` ids, and
/// `impl Queryable` (schema, proxy construction, row <-> scalar conversion).
///
/// Field types: `u64`, `i64`, `String`, `bool`, `Option<_>` of those, and any
/// `#[derive(QueryableEnum)]` enum. `bool` and enum fields are native values in the proxy (so
/// `p.available && ..` and `match p.tier` work unadorned) and are enumerated by the tracer;
/// `#[linq(val)]` opts one out. `#[linq(key)]` marks the unique key (default: the field `id`),
/// `#[linq(table = "..")]` names the table (default: lower-cased type name + `s`).
#[proc_macro_derive(Queryable, attributes(linq))]
pub fn derive_queryable(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as syn::DeriveInput);
    derive::queryable(&input).unwrap_or_else(|e| e.to_compile_error()).into()
}

/// For a unit-only enum that is `Copy + Eq`: stored by variant name, comparable inside `q!`.
#[proc_macro_derive(QueryableEnum)]
pub fn derive_queryable_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as syn::DeriveInput);
    derive::queryable_enum(&input).unwrap_or_else(|e| e.to_compile_error()).into()
}

/// `q!(|p| ..)`, or `q!(Entity => |p| ..)` for a spec that is not passed straight to a query
/// method (bound to a `let`, returned from a helper) and so has nothing to infer `p` from.
struct QInput {
    entity: Option<syn::Type>,
    closure: ExprClosure,
}
impl syn::parse::Parse for QInput {
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        let starts_closure = input.peek(Token![|]) || input.peek(Token![||]) || input.peek(Token![move]);
        let entity = if starts_closure {
            None
        } else {
            let ty: syn::Type = input.parse()?;
            input.parse::<Token![=>]>()?;
            Some(ty)
        };
        Ok(QInput { entity, closure: input.parse()? })
    }
}

/// For a plain struct of column-typed fields: generates `<Name>Proj`, which a `.select(..)`
/// closure (unadorned or `q!`) builds to get `<Name>` rows.
#[proc_macro_derive(Projection)]
pub fn derive_projection(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as syn::DeriveInput);
    derive::projection(&input).unwrap_or_else(|e| e.to_compile_error()).into()
}

/// A translated operand: either an expression that already yields an `Ex<T>` (row-dependent),
/// or a captured Rust value to be wrapped as `Cap(&(..))`.
enum Tr {
    Row(Ts),
    Captured(Ts),
}

struct Cx {
    row: Ident,
    /// `let` bindings inside the body whose value depends on the row (they hold an `Ex<T>`).
    locals: RefCell<Vec<Ident>>,
    /// Every `let` binding made inside the body.
    bound: RefCell<Vec<Ident>>,
    /// `let __hN = helper(__px, args);`, run before the arena is borrowed.
    helpers: RefCell<Vec<Ts>>,
}

fn id(name: &str) -> Ident {
    // Helper names are always resolved at the call site, whatever span the user tokens carry
    // (they differ when `q!` is itself invoked from inside a `macro_rules!` body).
    Ident::new(name, Span::call_site())
}

fn expand(entity: Option<&syn::Type>, closure: &ExprClosure) -> Result<Ts> {
    let bad = || {
        Error::new(
            closure.inputs.span(),
            "q! expects a closure with exactly one parameter, e.g. q!(|p| p.available) or q!(|p: &ProductProxy| ..)",
        )
    };
    if closure.inputs.len() != 1 {
        return Err(bad());
    }
    let px = id("__px");
    let (row, param) = match closure.inputs.first() {
        Some(Pat::Ident(pi)) => match entity {
            // The proxy type is named for the caller, who only ever writes the entity.
            Some(ty) => (
                pi.ident.clone(),
                quote! { #px: &<#ty as ::linqr_foundation::entity::Queryable>::Proxy },
            ),
            None => (pi.ident.clone(), quote! { #px }),
        },
        Some(Pat::Type(pt)) => match &*pt.pat {
            Pat::Ident(pi) => {
                let ty = &pt.ty;
                (pi.ident.clone(), quote! { #px: #ty })
            }
            _ => return Err(bad()),
        },
        _ => return Err(bad()),
    };
    let cx = Cx { row, locals: RefCell::default(), bound: RefCell::default(), helpers: RefCell::default() };
    let body = cx.tr(&closure.body)?;
    let root = cx.operand(&body);
    let hoist = cx.hoist(&body, "__root");
    let helpers = cx.helpers.take();
    let capture = &closure.capture;
    let (arena, fields, ops, cap) = (id("__a"), id("__p"), id("__ops"), id("__Cap"));
    Ok(quote! {
        #capture |#param| {
            #[allow(unused_imports)]
            use ::linqr_foundation::explicit::{ops as #ops, Cap as #cap};
            #[allow(unused_variables)]
            let #fields = ::linqr_foundation::explicit::fields_of(#px);
            #(#helpers)*
            let mut __guard = ::linqr_foundation::explicit::arena_of(#px);
            #[allow(unused_variables)]
            let #arena: &mut ::linqr_foundation::ir::PlanArena = &mut *__guard;
            #hoist
            ::linqr_foundation::explicit::Q(::linqr_foundation::explicit::QRoot::root(#root, #arena))
        }
    })
}

impl Cx {
    fn mentions_row(&self, ts: Ts) -> bool {
        ts.into_iter().any(|tt| match tt {
            TokenTree::Ident(i) => i == self.row || self.locals.borrow().contains(&i),
            TokenTree::Group(g) => self.mentions_row(g.stream()),
            _ => false,
        })
    }

    /// `let <name> = <row expr>;` for row-dependent operands; nothing for captured ones.
    /// Row operands are hoisted so only one `&mut` borrow of the arena is live at a time.
    fn hoist(&self, t: &Tr, name: &str) -> Ts {
        match t {
            Tr::Row(ts) => {
                let id = Ident::new(name, Span::call_site());
                quote! { let #id = #ts; }
            }
            Tr::Captured(_) => Ts::new(),
        }
    }

    /// The tokens to pass as an `impl Operand<T>` argument (after `hoist` with the same name).
    fn operand_named(&self, t: &Tr, name: &str) -> Ts {
        let cap_id = Ident::new("__Cap", Span::call_site());
        match t {
            Tr::Row(_) => Ident::new(name, Span::call_site()).to_token_stream(),
            Tr::Captured(ts) => quote_spanned! { ts.span()=> #cap_id(&(#ts)) },
        }
    }
    fn operand(&self, t: &Tr) -> Ts {
        self.operand_named(t, "__root")
    }

    fn unsupported<T>(&self, at: &impl Spanned, what: &str) -> Result<T> {
        Err(Error::new(
            at.span(),
            format!("q!: {what} is not supported in a query predicate"),
        ))
    }

    fn tr(&self, e: &Expr) -> Result<Tr> {
        // Helper names are always resolved at the call site, whatever span the user tokens carry
        // (they differ when `q!` is itself invoked from inside a `macro_rules!` body).
        let (arena_id, row_id, ops_id) = (id("__a"), id("__p"), id("__ops"));
        if !self.mentions_row(e.to_token_stream()) {
            return Ok(Tr::Captured(e.to_token_stream()));
        }
        match e {
            Expr::Paren(p) => self.tr(&p.expr),
            Expr::Group(g) => self.tr(&g.expr),

            Expr::Block(b) => self.tr_block(&b.block),

            // A `let` binding made earlier in the body that holds a row-dependent value.
            Expr::Path(p) if p.path.get_ident().is_some_and(|i| self.locals.borrow().contains(i)) => {
                Ok(Tr::Row(p.to_token_stream()))
            }

            Expr::Path(_) => Err(Error::new(
                e.span(),
                "q!: the row itself is not a value; use one of its columns (p.column) or pass it to a predicate helper",
            )),

            // `p.column`, or `p.nested.column` through a nested `1:1` value struct: every segment
            // but the last navigates the typed accessors, the last one builds the column node.
            Expr::Field(f) => {
                let mut segs: Vec<&Ident> = Vec::new();
                let mut cur: &Expr = e;
                let rooted = loop {
                    match cur {
                        Expr::Field(ef) => match &ef.member {
                            Member::Named(n) => {
                                segs.push(n);
                                cur = &ef.base;
                            }
                            Member::Unnamed(_) => break false,
                        },
                        Expr::Path(p) => break p.path.is_ident(&self.row),
                        _ => break false,
                    }
                };
                if !rooted {
                    return self.unsupported(e, "field access on anything but the row (p.column, p.nested.column)");
                }
                let last = segs.remove(0);
                let nav = segs.iter().rev();
                let _ = f;
                Ok(Tr::Row(quote_spanned! { last.span()=> #row_id #(.#nav())* .#last(#arena_id) }))
            }

            // `NameProj { a: p.x, b: p.y - 1 }`: a `#[derive(Projection)]` struct of expressions.
            Expr::Struct(st) => {
                if st.rest.is_some() || st.dot2_token.is_some() {
                    return self.unsupported(st, "struct update syntax (`..`)");
                }
                let mut lets = Vec::new();
                let mut inits = Vec::new();
                for (i, fv) in st.fields.iter().enumerate() {
                    let x = self.tr(&fv.expr)?;
                    let name = format!("__s{i}");
                    lets.push(self.hoist(&x, &name));
                    let o = self.operand_named(&x, &name);
                    let member = &fv.member;
                    inits.push(quote! { #member: #ops_id::value(#arena_id, #o) });
                }
                let path = &st.path;
                Ok(Tr::Row(quote! { { #(#lets)* #path { #(#inits,)* } } }))
            }

            Expr::Unary(u) => match u.op {
                UnOp::Not(_) => {
                    let x = self.tr(&u.expr)?;
                    let (h, o) = (self.hoist(&x, "__x"), self.operand_named(&x, "__x"));
                    Ok(Tr::Row(quote! { { #h #ops_id::not(#arena_id, #o) } }))
                }
                _ => self.unsupported(&u.op, "this unary operator"),
            },

            Expr::Binary(b) => {
                let f = match b.op {
                    BinOp::And(_) => "and",
                    BinOp::Or(_) => "or",
                    BinOp::Eq(_) => "eq",
                    BinOp::Ne(_) => "ne",
                    BinOp::Lt(_) => "lt",
                    BinOp::Le(_) => "le",
                    BinOp::Gt(_) => "gt",
                    BinOp::Ge(_) => "ge",
                    BinOp::Add(_) => "add",
                    BinOp::Sub(_) => "sub",
                    BinOp::Mul(_) => "mul",
                    BinOp::Div(_) => "div",
                    _ => return self.unsupported(&b.op, "this operator"),
                };
                let f = Ident::new(f, b.op.span());
                let (l, r) = (self.tr(&b.left)?, self.tr(&b.right)?);
                let (hl, hr) = (self.hoist(&l, "__l"), self.hoist(&r, "__r"));
                let (ol, or) = (self.operand_named(&l, "__l"), self.operand_named(&r, "__r"));
                Ok(Tr::Row(quote_spanned! { b.op.span()=> { #hl #hr #ops_id::#f(#arena_id, #ol, #or) } }))
            }

            Expr::MethodCall(m) => {
                if !self.mentions_row(m.receiver.to_token_stream()) {
                    return self.unsupported(
                        &m.method,
                        "calling a method on a captured value with a column as argument",
                    );
                }
                if let Some(bad) = m.args.iter().find(|a| self.mentions_row(a.to_token_stream())) {
                    return self.unsupported(bad, "a column inside a method argument");
                }
                let recv = self.tr(&m.receiver)?;
                let (h, o) = (self.hoist(&recv, "__recv"), self.operand_named(&recv, "__recv"));
                let (method, args) = (&m.method, m.args.iter());
                Ok(Tr::Row(quote_spanned! { m.method.span()=> { #h #o.#method(#arena_id #(, #args)*) } }))
            }

            // `helper(p, extra..)`: composition with another predicate.
            Expr::Call(c) => {
                let is_row = |a: &Expr| matches!(a, Expr::Path(p) if p.path.is_ident(&self.row));
                if !c.args.iter().any(is_row) {
                    return self.unsupported(
                        e,
                        "a function call on column values (pass the row itself to a predicate helper instead)",
                    );
                }
                let rest: Vec<&Expr> = c.args.iter().filter(|a| !is_row(a)).collect();
                if let Some(bad) = rest.iter().find(|a| self.mentions_row(a.to_token_stream())) {
                    return self.unsupported(*bad, "a column inside a helper argument");
                }
                if let Some(bad) = rest.iter().find(|a| {
                    let bound = self.bound.borrow();
                    Self::mentions_any(a.to_token_stream(), &bound)
                }) {
                    return self.unsupported(*bad, "a binding made inside q! as a helper argument");
                }
                // The helper is itself a `q!` closure call. Run it BEFORE this closure borrows the
                // arena (it borrows the same one through the proxy), and keep only its `Ex<bool>`.
                let px = id("__px");
                let args = c.args.iter().map(|a| if is_row(a) { px.to_token_stream() } else { a.to_token_stream() });
                let func = &c.func;
                let name = format_ident!("__h{}", self.helpers.borrow().len());
                self.helpers.borrow_mut().push(quote_spanned! { c.func.span()=>
                    let #name: ::linqr_foundation::explicit::Pred = #func(#(#args),*);
                });
                Ok(Tr::Row(quote! { #name.0 }))
            }

            Expr::Macro(m) if m.mac.path.is_ident("matches") => {
                let (scrutinee, pat) = m.mac.parse_body_with(|input: syn::parse::ParseStream| {
                    let e: Expr = input.parse()?;
                    input.parse::<Token![,]>()?;
                    let p = Pat::parse_multi_with_leading_vert(input)?;
                    Ok((e, p))
                })?;
                let s = self.tr(&scrutinee)?;
                let (h, o) = (self.hoist(&s, "__s"), self.operand_named(&s, "__s"));
                match self.pat_cond(&o, &pat)? {
                    Some(cond) => Ok(Tr::Row(quote! { { #h #cond } })),
                    None => self.unsupported(&pat, "a wildcard pattern in matches!"),
                }
            }

            Expr::Tuple(t) => {
                let mut lets = Vec::new();
                let mut elems = Vec::new();
                for (i, e) in t.elems.iter().enumerate() {
                    let x = self.tr(e)?;
                    let name = format!("__t{i}");
                    lets.push(self.hoist(&x, &name));
                    elems.push(self.operand_named(&x, &name));
                }
                Ok(Tr::Row(quote! { { #(#lets)* (#(#elems,)*) } }))
            }

            // `if c { a } else { b }` -> CASE WHEN c THEN a ELSE b END (an `else if` chain flattens).
            Expr::If(i) => {
                let Some((_, else_branch)) = &i.else_branch else {
                    return self.unsupported(&i.if_token, "an `if` without `else`");
                };
                let (c, t, e) = (self.tr(&i.cond)?, self.tr_block(&i.then_branch)?, self.tr(else_branch)?);
                let (hc, ht, he) = (self.hoist(&c, "__c"), self.hoist(&t, "__t"), self.hoist(&e, "__e"));
                let (oc, ot, oe) =
                    (self.operand_named(&c, "__c"), self.operand_named(&t, "__t"), self.operand_named(&e, "__e"));
                Ok(Tr::Row(quote_spanned! { i.if_token.span()=> { #hc #ht #he #ops_id::case(#arena_id, #oc, #ot, #oe) } }))
            }

            // `match x { A | B => a, C if g => b, _ => c }` -> one CASE, arms tested top to bottom.
            Expr::Match(m) => {
                if !self.mentions_row(m.expr.to_token_stream()) {
                    return self.unsupported(
                        &m.expr,
                        "matching on a captured value with columns in the arms (decide outside q!, or match on a column)",
                    );
                }
                let Some((last, rest)) = m.arms.split_last() else {
                    return self.unsupported(&m.match_token, "an empty match");
                };
                if last.guard.is_some() {
                    return self.unsupported(&last.pat, "a guard on the last arm (the last arm becomes ELSE)");
                }
                let s = self.tr(&m.expr)?;
                let (hs, os) = (self.hoist(&s, "__s"), self.operand_named(&s, "__s"));

                // A never-called real `match` over the scrutinee's Rust type: rustc reports unknown
                // variants and missing arms exactly as it would for ordinary code.
                let check_arms = m.arms.iter().map(|arm| {
                    let pat = &arm.pat;
                    let guard = arm.guard.as_ref().map(|_| quote! { if #ops_id::guard() });
                    quote_spanned! { pat.span()=> #pat #guard => (), }
                });
                let check = quote_spanned! { m.match_token.span()=>
                    #ops_id::match_check(&#os, |__v| match __v { #(#check_arms)* });
                };

                let lv = self.tr(&last.body)?;
                let (hl, ol) = (self.hoist(&lv, "__e"), self.operand_named(&lv, "__e"));
                let mut acc = quote! { { #hl #ops_id::value(#arena_id, #ol) } };
                for arm in rest.iter().rev() {
                    let pat_cond = self.pat_cond(&os, &arm.pat)?;
                    let guard = match &arm.guard {
                        Some((_, g)) => Some(self.tr(g)?),
                        None => None,
                    };
                    let cond = match (pat_cond, guard) {
                        (Some(pc), Some(g)) => {
                            let (hg, og) = (self.hoist(&g, "__gd"), self.operand_named(&g, "__gd"));
                            quote! { { let __pc = #pc; #hg #ops_id::and(#arena_id, __pc, #og) } }
                        }
                        (Some(pc), None) => pc,
                        (None, Some(g)) => {
                            let (hg, og) = (self.hoist(&g, "__gd"), self.operand_named(&g, "__gd"));
                            quote! { { #hg #ops_id::value::<bool>(#arena_id, #og) } }
                        }
                        (None, None) => {
                            return self.unsupported(&arm.pat, "a catch-all arm that is not the last arm");
                        }
                    };
                    let body = self.tr(&arm.body)?;
                    let (hb, ob) = (self.hoist(&body, "__t"), self.operand_named(&body, "__t"));
                    acc = quote_spanned! { arm.fat_arrow_token.span()=> {
                        let __else = #acc;
                        let __c = #cond;
                        #hb
                        #ops_id::case(#arena_id, __c, #ob, __else)
                    } };
                }
                Ok(Tr::Row(quote! { { #hs #check #acc } }))
            }

            other => self.unsupported(other, "this expression form"),
        }
    }

    fn mentions_any(ts: Ts, names: &[Ident]) -> bool {
        ts.into_iter().any(|tt| match tt {
            TokenTree::Ident(i) => names.contains(&i),
            TokenTree::Group(g) => Self::mentions_any(g.stream(), names),
            _ => false,
        })
    }

    /// `{ let a = ..; let b = ..; tail }`. A binding whose value depends on the row holds an
    /// `Ex<T>` and can be used in the rest of the block; any other binding is plain Rust.
    fn tr_block(&self, block: &Block) -> Result<Tr> {
        let Some((Stmt::Expr(tail, None), stmts)) = block.stmts.split_last() else {
            return self.unsupported(block, "a block without a final value expression");
        };
        if stmts.is_empty() {
            return self.tr(tail);
        }
        let mut lets = Vec::new();
        for st in stmts {
            let Stmt::Local(local) = st else {
                return self.unsupported(st, "a statement other than `let`");
            };
            let (Pat::Ident(pi), Some(init)) = (&local.pat, &local.init) else {
                return self.unsupported(local, "this `let` form (only `let name = value;`)");
            };
            if init.diverge.is_some() || pi.by_ref.is_some() || pi.subpat.is_some() {
                return self.unsupported(local, "this `let` form (only `let name = value;`)");
            }
            let name = &pi.ident;
            match self.tr(&init.expr)? {
                Tr::Row(ts) => {
                    lets.push(quote! { let #name = #ts; });
                    self.locals.borrow_mut().push(name.clone());
                }
                Tr::Captured(ts) => lets.push(quote! { let #name = #ts; }),
            }
            self.bound.borrow_mut().push(name.clone());
        }
        Ok(match self.tr(tail)? {
            Tr::Row(ts) => Tr::Row(quote! { { #(#lets)* #ts } }),
            Tr::Captured(ts) => Tr::Captured(quote! { { #(#lets)* #ts } }),
        })
    }

    /// The condition "`scrutinee` matches `pat`" for unit-variant / literal patterns joined by `|`.
    /// `None` for a wildcard.
    fn pat_cond(&self, scrutinee: &Ts, pat: &Pat) -> Result<Option<Ts>> {
        let (arena_id, ops_id, cap_id) = (id("__a"), id("__ops"), id("__Cap"));
        let cases: Vec<&Pat> = match pat {
            Pat::Or(o) => o.cases.iter().collect(),
            other => vec![other],
        };
        if cases.iter().any(|c| matches!(c, Pat::Wild(_))) {
            return Ok(None);
        }
        for c in &cases {
            if !matches!(c, Pat::Path(_) | Pat::Lit(_) | Pat::Ident(_)) {
                return self.unsupported(*c, "this pattern form (only unit variants, literals and `_`)");
            }
        }
        let mut cases = cases.into_iter();
        let first = cases.next().unwrap();
        Ok(Some(quote! { {
            let __acc = #ops_id::eq(#arena_id, #scrutinee, #cap_id(&(#first)));
            #( let __acc = { let __n = #ops_id::eq(#arena_id, #scrutinee, #cap_id(&(#cases))); #ops_id::or(#arena_id, __acc, __n) }; )*
            __acc
        } }))
    }
}
