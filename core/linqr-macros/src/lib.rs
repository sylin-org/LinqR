//! Procedural macros for `linqr`: the explicit `q!` capture frontend, and the `Queryable` /
//! `QueryableEnum` / `Projection` derives that generate what both frontends need per entity.
//! `linqr` re-exports all of them; depend on `linqr`, not on this crate.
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

/// The one declaration an entity needs.
///
/// On a struct with named fields it generates `<Name>Proxy` (what unadorned closures receive),
/// `<Name>Fields` (typed column accessors `q!` builds from), `F_<FIELD>` ids, and
/// `impl Queryable` (schema, proxy construction, row <-> scalar conversion). On a unit-only enum
/// it makes the enum a column type, stored by variant name and ordered by declaration.
///
/// Field types: `u64`, `i64`, `String`, `bool`, `Option<_>` of those, and any other type that
/// derives `Queryable`: an enum is one column, a struct is a nested `1:1` value whose columns are
/// inlined. No other trait is required of the type.
///
/// Optional overrides: `#[linqr(key)]` (default: the field `id`), and `#[linqr(val)]`, which keeps a `bool` or enum
/// field out of the combinations an unadorned closure is probed over. `#[linqr(note(..))]` is
/// written by adapters' own attributes, not by hand.
#[proc_macro_derive(Queryable, attributes(linqr))]
pub fn derive_queryable(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as syn::DeriveInput);
    derive::queryable(&input).unwrap_or_else(|e| e.to_compile_error()).into()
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

/// A named output row. Use `Name { .. }` in `q!` or the generated `NameProj { .. }` in an
/// unadorned selector. Later operators can refer to the declared fields.
#[proc_macro_derive(Projection, attributes(linqr))]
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
    if closure.inputs.is_empty() || (closure.inputs.len() > 1 && entity.is_none()) {
        return Err(bad());
    }
    let mut names = Vec::new();
    let mut types = Vec::new();
    for argument in closure.inputs.iter().skip(1) {
        let Pat::Type(ty) = argument else {
            return Err(Error::new(argument.span(), "name and type each argument, e.g. min: i64"));
        };
        let Pat::Ident(name) = &*ty.pat else { return Err(bad()) };
        names.push(name.ident.clone());
        types.push(&ty.ty);
    }
    let px = id("__px");
    let (row, param) = match closure.inputs.first() {
        Some(Pat::Ident(pi)) => match entity {
            // The proxy type is named for the caller, who only ever writes the entity.
            Some(ty) => (
                pi.ident.clone(),
                quote! { #px: &<#ty as ::linqr::entity::Queryable>::Proxy },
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
    cx.locals.borrow_mut().extend(names.iter().cloned());
    cx.bound.borrow_mut().extend(names.iter().cloned());
    if let Some(body) = names.is_empty().then(|| direct_body(&cx.row, &closure.body, &px, None)).flatten() {
        let capture = &closure.capture;
        return Ok(quote! { #capture |#param| { #body } });
    }
    let body = cx.tr(&closure.body)?;
    let root = cx.operand(&body);
    let hoist = cx.hoist(&body, "__root");
    let helpers = cx.helpers.take();
    let capture = &closure.capture;
    let (arena, fields, ops, cap) = (id("__a"), id("__p"), id("__ops"), id("__Cap"));
    let arguments = (!names.is_empty()).then(|| quote! {
        let (#(#names,)*) = ::linqr::explicit::with_arena(#px, |#arena|
            (#(#arena.argument::<#types>(),)*));
    });
    let predicate = quote! {
        #capture |#param| {
            #[allow(unused_imports)]
            use ::linqr::expression::{ops as #ops, Cap as #cap};
            #[allow(unused_variables)]
            let #fields = ::linqr::explicit::fields_of(#px);
            #arguments
            #(#helpers)*
            ::linqr::explicit::with_arena(#px, |#arena| {
                #hoist
                ::linqr::explicit::Q(::linqr::explicit::QRoot::root(#root, #arena))
            })
        }
    };
    if names.is_empty() { return Ok(predicate); }
    let template = Ident::new("__linqr_template", Span::mixed_site());
    Ok(quote! {{
        let #template = <#entity as ::linqr::Queryable>::filter(#predicate);
        move |#(#names: #types),*| ::linqr::expression::bind_arguments(
            &#template, [#(::linqr::ColumnType::to_scalar(&#names)),*])
    }})
}

// One spelling table for direct, compound and attributed expressions.
fn comparison(op: &BinOp, reverse: bool) -> Option<(&'static str, &'static str)> {
    Some(match (op, reverse) {
        (BinOp::Eq(_), _) => ("eq", "Eq"),
        (BinOp::Ne(_), _) => ("ne", "Ne"),
        (BinOp::Lt(_), false) | (BinOp::Gt(_), true) => ("lt", "Lt"),
        (BinOp::Le(_), false) | (BinOp::Ge(_), true) => ("le", "Le"),
        (BinOp::Gt(_), false) | (BinOp::Lt(_), true) => ("gt", "Gt"),
        (BinOp::Ge(_), false) | (BinOp::Le(_), true) => ("ge", "Ge"),
        _ => return None,
    })
}

// A direct root keeps the same Q<Ex<C>> return as the general expansion, including in helpers.
fn direct_body(row: &Ident, body: &Expr, px: &Ident, scoped: Option<(&Ts, &ExprClosure)>) -> Option<Ts> {
    fn ungroup(mut e: &Expr) -> &Expr {
        loop {
            e = match e {
                Expr::Paren(p) => &p.expr,
                Expr::Group(g) => &g.expr,
                _ => return e,
            };
        }
    }
    fn field(row: &Ident, expr: &Expr) -> Option<(Ts, Ts)> {
        let mut members = Vec::new();
        let mut e = ungroup(expr);
        while let Expr::Field(f) = e {
            members.push(&f.member);
            e = ungroup(&f.base);
        }
        if matches!(e, Expr::Unary(u) if matches!(u.op, UnOp::Deref(_)) && matches!(&*u.expr, Expr::Path(p) if p.path.is_ident(row))) && members.is_empty() {
            return Some((quote! { &[] }, quote! { __fields.expr(__arena) }));
        }
        if !matches!(e, Expr::Path(p) if p.path.is_ident(row)) { return None; }
        members.reverse();
        let (last, base) = members.split_last()?;
        let path = quote! { &[#(stringify!(#members)),*] };
        match last {
            Member::Named(name) => {
                let nav: Option<Vec<_>> = base.iter().map(|m| match m {
                    Member::Named(n) => Some(format_ident!("__{}", n, span = n.span())),
                    _ => None,
                }).collect();
                let nav = nav?;
                Some((path, quote! { __fields #(.#nav())* .#name(__arena) }))
            }
            Member::Unnamed(i) if base.iter().all(|m| matches!(m, Member::Unnamed(_))) => {
                Some((path, quote! { __fields #(.#base)* .#i.expr(__arena) }))
            }
            _ => None,
        }
    }
    let body = ungroup(body);
    if let Some((path, access)) = field(row, body) {
        if let Some((mode, f)) = scoped {
            let (input, capture) = (&f.inputs, &f.capture);
            return Some(quote! { #capture |#input| {
                #[allow(unused_imports)] use ::linqr::explicit::scoped::{OtherSource as _, OtherRow as _};
                (#mode).expression_mode().row(&#row).field(#path).value(|| #body)
            } });
        }
        return Some(quote! {
            ::linqr::explicit::direct_field(#px, #path, |__arena| {
                let __fields = ::linqr::explicit::fields_of(#px); #access
            })
        });
    }
    let Expr::Binary(b) = body else { return None };
    let ((path, access), value, reverse) = if let Some(f) = field(row, &b.left) {
        (f, &*b.right, false)
    } else {
        (field(row, &b.right)?, &*b.left, true)
    };
    // Only simple external values. A method, block or another field retains the normal expansion.
    let value = ungroup(value);
    let integer_literal = |e: &Expr| matches!(e, Expr::Lit(l) if matches!(l.lit, syn::Lit::Int(_)));
    let eligible = integer_literal(value)
        || matches!(value, Expr::Path(p) if !p.path.is_ident(row) && !p.path.is_ident("None"))
        || matches!(value, Expr::Unary(u) if matches!(u.op, UnOp::Neg(_)) && integer_literal(&u.expr));
    if !eligible { return None; }
    let (method, op) = comparison(&b.op, reverse)?;
    let method = Ident::new(method, b.op.span());
    let op = Ident::new(op, b.op.span());
    if let Some((mode, f)) = scoped {
        let input = &f.inputs;
        let rhs = Ident::new("__linqr_operand", Span::mixed_site());
        let original_op = &b.op;
        let original_field = if reverse { &b.right } else { &b.left };
        let original = if reverse { quote! { *#rhs #original_op #original_field } } else { quote! { #original_field #original_op *#rhs } };
        let capture = &f.capture;
        return Some(quote! { #capture |#input| {
            #[allow(unused_imports)] use ::linqr::explicit::scoped::{OtherSource as _, OtherRow as _, OtherOperand as _};
            let #rhs = &(#value);
            let __number = ::linqr::explicit::scoped::Operand(#rhs).integer();
            (#mode).expression_mode().row(&#row).comparison(#path, ::linqr::ir::CmpOp::#op, __number).value(|| #original)
        } });
    }
    Some(quote! {
        let __fields = ::linqr::explicit::fields_of(#px);
        ::linqr::explicit::direct_compare(#px, #path, ::linqr::ir::CmpOp::#op,
            ::linqr::expression::Cap(&(#value)), |__arena| #access,
            |__arena, __field, __value| ::linqr::expression::ops::#method(__arena, __field, __value))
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
            Expr::Unary(u) if matches!(u.op, UnOp::Deref(_))
                && matches!(&*u.expr, Expr::Path(p) if p.path.is_ident(&self.row)) => {
                Ok(Tr::Row(quote! { #row_id.expr(#arena_id) }))
            }
            Expr::Field(f) => {
                let mut members: Vec<&Member> = Vec::new();
                let mut cur: &Expr = e;
                let rooted = loop {
                    match cur {
                        Expr::Field(ef) => {
                            members.push(&ef.member);
                            cur = &ef.base;
                        }
                        Expr::Path(p) => break p.path.is_ident(&self.row),
                        _ => break false,
                    }
                };
                if !rooted {
                    return self.unsupported(e, "field access on anything but the row (p.column, p.nested.column)");
                }
                members.reverse();
                if members.iter().all(|m| matches!(m, Member::Unnamed(_))) {
                    return Ok(Tr::Row(quote! { #row_id #(.#members)* .expr(#arena_id) }));
                }
                if !members.iter().all(|m| matches!(m, Member::Named(_))) {
                    return self.unsupported(e, "mixed named and tuple field access");
                }
                let (last_member, base_members) = members.split_last().expect("at least one segment");
                let Member::Named(last) = last_member else { unreachable!() };
                let nav = base_members.iter().map(|m| match m {
                    Member::Named(n) => format_ident!("__{}", n, span = n.span()),
                    Member::Unnamed(_) => unreachable!(),
                });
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
                Ok(Tr::Row(quote! { {
                    #(#lets)*
                    type __LinqrShape = <#path as ::linqr::explicit::ProjectionLiteral>::Shape;
                    __LinqrShape { #(#inits,)* }
                } }))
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
                    BinOp::Add(_) => "add",
                    BinOp::Sub(_) => "sub",
                    BinOp::Mul(_) => "mul",
                    BinOp::Div(_) => "div",
                    _ => match comparison(&b.op, false) {
                        Some((method, _)) => method,
                        None => return self.unsupported(&b.op, "this operator"),
                    },
                };
                let f = Ident::new(f, b.op.span());
                // Let the opposite operand supply the type of a bare None. Text
                // columns accept both borrowed and owned captured strings.
                let operand = |expr: &Expr| match expr {
                    Expr::Path(p) if p.path.is_ident("None") =>
                        Ok(Tr::Row(quote! { #ops_id::none(#arena_id) })),
                    _ => self.tr(expr),
                };
                let (l, r) = (operand(&b.left)?, operand(&b.right)?);
                let (hl, hr) = (self.hoist(&l, "__l"), self.hoist(&r, "__r"));
                let (ol, or) = (self.operand_named(&l, "__l"), self.operand_named(&r, "__r"));
                Ok(Tr::Row(quote_spanned! { b.op.span()=> { #hl #hr #ops_id::#f(#arena_id, #ol, #or) } }))
            }

            Expr::MethodCall(m) => {
                let is_row_recv = {
                    let mut r: &Expr = &m.receiver;
                    loop {
                        match r {
                            Expr::Paren(p) => r = &p.expr,
                            Expr::Group(g) => r = &g.expr,
                            _ => break,
                        }
                    }
                    matches!(r, Expr::Path(p) if p.path.is_ident(&self.row))
                };
                if is_row_recv {
                    if let Some(bad) = m.args.iter().find(|a| self.mentions_row(a.to_token_stream())) {
                        return self.unsupported(bad, "a column inside a rule method argument");
                    }
                    if let Some(bad) = m.args.iter().find(|a| {
                        let bound = self.bound.borrow();
                        Self::mentions_any(a.to_token_stream(), &bound)
                    }) {
                        return self.unsupported(bad, "a binding made inside q! as a rule method argument");
                    }
                    let px = id("__px");
                    let q_method = format_ident!("__linqr_q_{}", m.method, span = m.method.span());
                    let args = m.args.iter();
                    let name = format_ident!("__h{}", self.helpers.borrow().len());
                    self.helpers.borrow_mut().push(quote_spanned! { m.method.span()=>
                        let #name = #px.#q_method(#(#args),*);
                    });
                    return Ok(Tr::Row(quote! { #name.0 }));
                }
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
                // The helper is itself a `q!` closure call. Run it before this closure borrows the
                // arena (it borrows the same one through the proxy), and keep only its `Ex<bool>`.
                let px = id("__px");
                let args = c.args.iter().map(|a| if is_row(a) { px.to_token_stream() } else { a.to_token_stream() });
                let func = &c.func;
                let name = format_ident!("__h{}", self.helpers.borrow().len());
                self.helpers.borrow_mut().push(quote_spanned! { c.func.span()=>
                    let #name: ::linqr::explicit::Pred = #func(#(#args),*);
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
                    let guard = arm.guard.as_ref().map(|_| quote! { if ::linqr::explicit::guard() });
                    quote_spanned! { pat.span()=> #pat #guard => (), }
                });
                let check = quote_spanned! { m.match_token.span()=>
                    ::linqr::explicit::match_check(&#os, |__v| match __v { #(#check_arms)* });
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


/// Enables scoped capture and materialization for query bindings typed as `Result<Vec<T>, E>`.
#[proc_macro_attribute]
pub fn queries(args: TokenStream, item: TokenStream) -> TokenStream {
    use syn::visit_mut::VisitMut;
    if !args.is_empty() {
        return syn::Error::new(Span::call_site(), "queries takes no arguments").into_compile_error().into();
    }
    let mut function = syn::parse_macro_input!(item as syn::ItemFn);
    struct Bindings;
    impl VisitMut for Bindings {
        fn visit_item_mut(&mut self, _: &mut syn::Item) {} // A nested item has its own context.
        fn visit_local_mut(&mut self, local: &mut syn::Local) {
            syn::visit_mut::visit_local_mut(self, local);
            let Some(init) = &mut local.init else { return };
            let Pat::Type(pat) = &local.pat else { return };
            let syn::Type::Path(result) = &*pat.ty else { return };
            let Some(result) = result.path.segments.last() else { return };
            if result.ident != "Result" { return }
            let syn::PathArguments::AngleBracketed(result) = &result.arguments else { return };
            let Some(syn::GenericArgument::Type(syn::Type::Path(vector))) = result.args.first() else { return };
            let Some(vector) = vector.path.segments.last() else { return };
            if vector.ident != "Vec" { return }
            let syn::PathArguments::AngleBracketed(vector) = &vector.arguments else { return };
            let input = &*init.expr;
            if !matches!(input, Expr::MethodCall(call) if matches!(call.method.to_string().as_str(),
                "query" | "order_by" | "select" | "group_by" | "take" | "skip" |
                "when_some" | "when" | "unless" | "and" | "or" | "apply"))
            {
                return;
            }
            let terminal: Ident = if matches!(vector.args.first(), Some(syn::GenericArgument::Type(syn::Type::Infer(_)))) {
                Ident::new("to_vec", input.span())
            } else {
                Ident::new("collect_into", input.span())
            };
            init.expr = syn::parse_quote_spanned!(input.span()=> {
                #[allow(unused_imports)]
                use ::linqr::collections::CollectionResults as _;
                (#input).#terminal()
            });
        }
    }
    let mut scoped = ScopedCalls::default();
    syn::visit::Visit::visit_signature(&mut scoped, &function.sig);
    syn::visit::Visit::visit_block(&mut scoped, &function.block);
    Bindings.visit_block_mut(&mut function.block);
    scoped.visit_block_mut(&mut function.block);
    quote!(#function).into()
}

/// A source witness must be usable inside a captureless closure without capturing the
/// receiver or evaluating it again. Unambiguous type annotations and zero-argument plan
/// constructors provide that witness. Opaque or shadowed bindings keep their original call.
#[derive(Default)]
struct ScopedCalls {
    bindings: std::collections::HashMap<Ident, usize>,
    types: std::collections::HashMap<Ident, syn::Type>,
}
impl<'a> syn::visit::Visit<'a> for ScopedCalls {
    fn visit_item(&mut self, _: &'a syn::Item) {}
    fn visit_pat_ident(&mut self, pat: &'a syn::PatIdent) {
        *self.bindings.entry(pat.ident.clone()).or_default() += 1;
        syn::visit::visit_pat_ident(self, pat);
    }
    fn visit_pat_type(&mut self, p: &'a syn::PatType) {
        if let Pat::Ident(pat) = &*p.pat {
            struct Inferred(bool);
            impl<'a> syn::visit::Visit<'a> for Inferred {
                fn visit_type_infer(&mut self, _: &'a syn::TypeInfer) { self.0 = true; }
                fn visit_type_impl_trait(&mut self, _: &'a syn::TypeImplTrait) { self.0 = true; }
            }
            let mut inferred = Inferred(false);
            syn::visit::Visit::visit_type(&mut inferred, &p.ty);
            if !inferred.0 { self.types.insert(pat.ident.clone(), (*p.ty).clone()); }
        }
        syn::visit::visit_pat_type(self, p);
    }
}
impl ScopedCalls {
    fn source(&self, e: &Expr) -> Option<Ts> {
        match e {
            Expr::Path(p) => {
                let name = p.path.get_ident()?;
                if self.bindings.get(name) != Some(&1) { return None; }
                let ty = self.types.get(name)?;
                Some(quote! { ::linqr::explicit::scoped::witness::<#ty>() })
            }
            Expr::Call(c) if c.args.is_empty() && matches!(&*c.func, Expr::Path(p) if p.path.segments.len() > 1 && p.path.segments.last().is_some_and(|s| s.ident == "plan")) => {
                let make = &c.func;
                Some(quote! { ::linqr::explicit::scoped::returned(#make) })
            }
            Expr::Paren(p) => self.source(&p.expr),
            Expr::MethodCall(c) if matches!(c.method.to_string().as_str(),
                "query" | "and" | "or" | "unless" | "when" | "when_some" | "apply" |
                "skip" | "take" | "skip_opt" | "take_opt" | "order_by") => self.source(&c.receiver),
            _ => None,
        }
    }
}

fn scoped_predicate(row: &Ident, body: &Expr, mode: &Ts, f: &ExprClosure) -> Option<Ts> {
    fn ungroup(mut e: &Expr) -> &Expr {
        loop {
            e = match e {
                Expr::Paren(p) => &p.expr,
                Expr::Group(g) => &g.expr,
                _ => return e,
            };
        }
    }
    fn mentions(row: &Ident, ts: Ts) -> bool {
        ts.into_iter().any(|tt| match tt {
            TokenTree::Ident(i) => i == *row,
            TokenTree::Group(g) => mentions(row, g.stream()),
            _ => false,
        })
    }
    fn extract_path(row: &Ident, expr: &Expr) -> Option<Ts> {
        let mut members = Vec::new();
        let mut e = ungroup(expr);
        while let Expr::Field(f) = e {
            members.push(&f.member);
            e = ungroup(&f.base);
        }
        if matches!(e, Expr::Unary(u) if matches!(u.op, UnOp::Deref(_)) && matches!(&*u.expr, Expr::Path(p) if p.path.is_ident(row))) && members.is_empty() {
            return Some(quote! { &[] });
        }
        if !matches!(e, Expr::Path(p) if p.path.is_ident(row)) || members.is_empty() {
            return None;
        }
        members.reverse();
        Some(quote! { &[#(stringify!(#members)),*] })
    }
    fn build(row: &Ident, expr: &Expr, bindings: &mut Vec<Ts>) -> Option<(Ts, Ts)> {
        let e = ungroup(expr);
        if let Some(path) = extract_path(row, e) {
            return Some((
                quote! { ::linqr::explicit::scoped::ScopedNode::Field(#path) },
                e.to_token_stream(),
            ));
        }
        match e {
            Expr::Lit(syn::ExprLit { lit: syn::Lit::Bool(b), .. }) => {
                let v = b.value;
                Some((
                    quote! { ::linqr::explicit::scoped::ScopedNode::ConstBool(#v) },
                    e.to_token_stream(),
                ))
            }
            Expr::Unary(u) if matches!(u.op, UnOp::Not(_)) => {
                let (inner, orig) = build(row, &u.expr, bindings)?;
                Some((
                    quote! { ::linqr::explicit::scoped::ScopedNode::Not(::std::boxed::Box::new(#inner)) },
                    quote! { !(#orig) },
                ))
            }
            Expr::Binary(b) if matches!(b.op, BinOp::And(_) | BinOp::Or(_)) => {
                let (ln, lo) = build(row, &b.left, bindings)?;
                let (rn, ro) = build(row, &b.right, bindings)?;
                let raw_op = &b.op;
                let variant = if matches!(b.op, BinOp::And(_)) {
                    Ident::new("And", Span::call_site())
                } else {
                    Ident::new("Or", Span::call_site())
                };
                Some((
                    quote! { ::linqr::explicit::scoped::ScopedNode::#variant(::std::boxed::Box::new(#ln), ::std::boxed::Box::new(#rn)) },
                    quote! { (#lo) #raw_op (#ro) },
                ))
            }
            Expr::Binary(b) => {
                let raw_op = &b.op;
                if let (Some(lp), Some(rp)) = (extract_path(row, &b.left), extract_path(row, &b.right)) {
                    let op = Ident::new(comparison(&b.op, false)?.1, b.op.span());
                    let (lt, rt) = (&b.left, &b.right);
                    return Some((
                        quote! { ::linqr::explicit::scoped::ScopedNode::CmpFields(#lp, ::linqr::ir::CmpOp::#op, #rp) },
                        quote! { #lt #raw_op #rt },
                    ));
                }
                let (path, field_ts, rhs, reverse) = if let Some(p) = extract_path(row, &b.left) {
                    (p, &*b.left, ungroup(&b.right), false)
                } else if let Some(p) = extract_path(row, &b.right) {
                    (p, &*b.right, ungroup(&b.left), true)
                } else {
                    return None;
                };
                if mentions(row, rhs.to_token_stream()) {
                    return None;
                }
                let op_str = comparison(&b.op, reverse)?.1;
                if matches!(rhs, Expr::Path(p) if p.path.is_ident("None")) && matches!(op_str, "Eq" | "Ne") {
                    let node = if op_str == "Eq" {
                        quote! { ::linqr::explicit::scoped::ScopedNode::IsNull(#path) }
                    } else {
                        quote! { ::linqr::explicit::scoped::ScopedNode::IsNotNull(#path) }
                    };
                    let orig = if reverse {
                        quote! { #rhs #raw_op #field_ts }
                    } else {
                        quote! { #field_ts #raw_op #rhs }
                    };
                    return Some((node, orig));
                }
                let idx = bindings.len();
                let slot = Ident::new(&format!("__linqr_op_{idx}"), Span::mixed_site());
                bindings.push(quote! { let #slot = &(#rhs); });
                let op = Ident::new(op_str, b.op.span());
                let orig = if reverse {
                    quote! { (*#slot) #raw_op #field_ts }
                } else {
                    quote! { #field_ts #raw_op (*#slot) }
                };
                Some((
                    quote! {
                        ::linqr::explicit::scoped::ScopedNode::CmpScalar {
                            path: #path,
                            op: ::linqr::ir::CmpOp::#op,
                            int_rhs: ::linqr::explicit::scoped::Operand(#slot).integer(),
                            rhs: ::linqr::explicit::scoped::Operand(#slot).scalar(),
                        }
                    },
                    orig,
                ))
            }
            Expr::MethodCall(m) => {
                let path = extract_path(row, &m.receiver)?;
                let recv = &m.receiver;
                match (m.method.to_string().as_str(), m.args.len()) {
                    ("is_none", 0) => Some((
                        quote! { ::linqr::explicit::scoped::ScopedNode::IsNull(#path) },
                        e.to_token_stream(),
                    )),
                    ("is_some", 0) => Some((
                        quote! { ::linqr::explicit::scoped::ScopedNode::IsNotNull(#path) },
                        e.to_token_stream(),
                    )),
                    ("starts_with", 1) => {
                        let arg = m.args.first()?;
                        if mentions(row, arg.to_token_stream()) {
                            return None;
                        }
                        let idx = bindings.len();
                        let slot = Ident::new(&format!("__linqr_op_{idx}"), Span::mixed_site());
                        bindings.push(quote! { let #slot = &(#arg); });
                        Some((
                            quote! { ::linqr::explicit::scoped::ScopedNode::StartsWith(#path, ::linqr::explicit::scoped::Operand(#slot).scalar()) },
                            quote! { #recv.starts_with(*#slot) },
                        ))
                    }
                    ("contains", 1) => {
                        let arg = m.args.first()?;
                        if mentions(row, arg.to_token_stream()) {
                            return None;
                        }
                        let idx = bindings.len();
                        let slot = Ident::new(&format!("__linqr_op_{idx}"), Span::mixed_site());
                        bindings.push(quote! { let #slot = &(#arg); });
                        Some((
                            quote! { ::linqr::explicit::scoped::ScopedNode::Contains(#path, ::linqr::explicit::scoped::Operand(#slot).scalar()) },
                            quote! { #recv.contains(*#slot) },
                        ))
                    }
                    _ => None,
                }
            }
            Expr::Macro(m) if m.mac.path.is_ident("matches") => {
                let (scrutinee, pat) = m.mac.parse_body_with(|input: syn::parse::ParseStream| {
                    let ex: Expr = input.parse()?;
                    input.parse::<Token![,]>()?;
                    let p = Pat::parse_multi_with_leading_vert(input)?;
                    Ok((ex, p))
                }).ok()?;
                let path = extract_path(row, &scrutinee)?;
                let cases: Vec<&Pat> = match &pat {
                    Pat::Or(o) => o.cases.iter().collect(),
                    other => vec![other],
                };
                if cases.is_empty() || cases.iter().any(|c| !matches!(c, Pat::Path(_) | Pat::Lit(_))) {
                    return None;
                }
                let mut acc: Option<Ts> = None;
                for c in cases {
                    if mentions(row, c.to_token_stream()) {
                        return None;
                    }
                    let idx = bindings.len();
                    let slot = Ident::new(&format!("__linqr_op_{idx}"), Span::mixed_site());
                    bindings.push(quote! { let #slot = &(#c); });
                    let eq = quote! {
                        ::linqr::explicit::scoped::ScopedNode::CmpScalar {
                            path: #path,
                            op: ::linqr::ir::CmpOp::Eq,
                            int_rhs: ::linqr::explicit::scoped::Operand(#slot).integer(),
                            rhs: ::linqr::explicit::scoped::Operand(#slot).scalar(),
                        }
                    };
                    acc = Some(match acc {
                        None => eq,
                        Some(prev) => quote! {
                            ::linqr::explicit::scoped::ScopedNode::Or(
                                ::std::boxed::Box::new(#prev),
                                ::std::boxed::Box::new(#eq),
                            )
                        },
                    });
                }
                Some((acc?, e.to_token_stream()))
            }
            _ => None,
        }
    }

    let mut bindings = Vec::new();
    let (node, orig) = build(row, body, &mut bindings)?;
    let (input, capture) = (&f.inputs, &f.capture);
    let fallback = Ident::new("__linqr_fallback", Span::mixed_site());
    let built_node = Ident::new("__linqr_node", Span::mixed_site());
    Some(quote! {
        #capture |#input| {
            #[allow(unused_imports)]
            use ::linqr::explicit::scoped::{OtherSource as _, OtherRow as _, OtherOperand as _};
            #(#bindings)*
            let #fallback = || { #orig };
            let #built_node = #node;
            (#mode).expression_mode().row(&#row).predicate(#built_node).value(#fallback)
        }
    })
}

impl syn::visit_mut::VisitMut for ScopedCalls {
    fn visit_item_mut(&mut self, _: &mut syn::Item) {}
    fn visit_expr_method_call_mut(&mut self, call: &mut syn::ExprMethodCall) {
        let make = || {
            let method = call.method.to_string();
            if !matches!(method.as_str(), "query" | "and" | "or" | "unless" | "sum" | "avg" | "min" | "max") || call.args.len() != 1 { return None; }
            let Expr::Closure(f) = call.args.first()? else { return None };
            let Pat::Ident(p) = f.inputs.first()? else { return None };
            if f.inputs.len() != 1 || f.asyncness.is_some() || !matches!(f.output, syn::ReturnType::Default) { return None; }
            let mode = self.source(&call.receiver)?;
            if let Some(direct) = direct_body(&p.ident, &f.body, &p.ident, Some((&mode, f))) {
                return Some(direct);
            }
            if matches!(method.as_str(), "query" | "and" | "or" | "unless") {
                return scoped_predicate(&p.ident, &f.body, &mode, f);
            }
            None
        };
        let transform = make();
        syn::visit_mut::visit_expr_method_call_mut(self, call);
        if let Some(arg) = transform { call.args[0] = syn::parse_quote!(#arg); }
    }
}
