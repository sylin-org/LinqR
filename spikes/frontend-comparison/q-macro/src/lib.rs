//! Spike: `q!(|p| <predicate>)`, an explicit capture frontend for the LinqR foundation plan.
//!
//! The macro reads the closure's syntax and rewrites it into builder calls. It never runs the
//! predicate and never inspects resolved types; the emitted code is type-checked by rustc.
//!
//! Translation rules (everything else is rejected with an error at the offending token):
//!
//! | Source                                  | Expansion                                         |
//! | --------------------------------------- | ------------------------------------------------- |
//! | a sub-expression not mentioning `p`     | captured value, bound as a parameter              |
//! | `p.field`                               | typed column accessor                             |
//! | `!x`, `x && y`, `x \|\| y`              | boolean nodes                                     |
//! | `==  !=  <  <=  >  >=`                  | comparison nodes (null-safe for `Option` columns) |
//! | `+  -  *  /`                            | arithmetic nodes                                  |
//! | `x.method(args)` where `x` mentions `p` | `Ex<T>::method(arena, args)`                      |
//! | `helper(p, args)`                       | `helper(args)` must return `impl Predicate`       |
//! | `matches!(x, A \| B)`                   | `x == A \|\| x == B`                              |

use proc_macro::TokenStream;
use proc_macro2::{Ident, Span, TokenStream as Ts, TokenTree};
use quote::{quote, quote_spanned, ToTokens};
use syn::spanned::Spanned;
use syn::{parse_macro_input, BinOp, Error, Expr, ExprClosure, Member, Pat, Result, Token, UnOp};

#[proc_macro]
pub fn q(input: TokenStream) -> TokenStream {
    let closure = parse_macro_input!(input as ExprClosure);
    match expand(&closure) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// A translated operand: either an expression that already yields an `Ex<T>` (row-dependent),
/// or a captured Rust value to be wrapped as `Cap(&(..))`.
enum Tr {
    Row(Ts),
    Captured(Ts),
}

struct Cx {
    row: Ident,
}

fn expand(closure: &ExprClosure) -> Result<Ts> {
    let row = match closure.inputs.first() {
        Some(Pat::Ident(pi)) if closure.inputs.len() == 1 => pi.ident.clone(),
        _ => {
            return Err(Error::new(
                closure.inputs.span(),
                "q! expects a closure with exactly one plain parameter, e.g. q!(|p| p.available)",
            ))
        }
    };
    let cx = Cx { row };
    let body = cx.tr(&closure.body)?;
    let root = cx.operand(&body);
    let hoist = cx.hoist(&body, "__root");
    let capture = &closure.capture;
    Ok(quote! {
        ::linqr_foundation::explicit::Pred(
            #capture |__a: &mut ::linqr_foundation::ir::PlanArena| -> ::linqr_foundation::ir::ExprId {
                #[allow(unused_imports)]
                use ::linqr_foundation::explicit::{ops as __ops, Cap as __Cap};
                #[allow(unused_variables)]
                let __p = ::linqr_foundation::explicit::ProductFields;
                #hoist
                ::linqr_foundation::explicit::Operand::<bool>::into_ex(#root, __a).id
            }
        )
    })
}

impl Cx {
    fn mentions_row(&self, ts: Ts) -> bool {
        ts.into_iter().any(|tt| match tt {
            TokenTree::Ident(i) => i == self.row,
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
        let arena_id = Ident::new("__a", Span::call_site());
        let row_id = Ident::new("__p", Span::call_site());
        let ops_id = Ident::new("__ops", Span::call_site());
        let cap_id = Ident::new("__Cap", Span::call_site());
        if !self.mentions_row(e.to_token_stream()) {
            return Ok(Tr::Captured(e.to_token_stream()));
        }
        match e {
            Expr::Paren(p) => self.tr(&p.expr),
            Expr::Group(g) => self.tr(&g.expr),

            Expr::Path(_) => Err(Error::new(
                e.span(),
                "q!: the row itself is not a value; use one of its columns (p.column) or pass it to a predicate helper",
            )),

            Expr::Field(f) => {
                let base_is_row = matches!(&*f.base, Expr::Path(p) if p.path.is_ident(&self.row));
                match (&f.member, base_is_row) {
                    (Member::Named(name), true) => {
                        Ok(Tr::Row(quote_spanned! { name.span()=> #row_id.#name(#arena_id) }))
                    }
                    _ => self.unsupported(e, "nested or tuple field access"),
                }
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
                let func = &c.func;
                Ok(Tr::Row(quote_spanned! { c.func.span()=> {
                    let __h = #func(#(#rest),*);
                    ::linqr_foundation::explicit::Predicate::build(&__h, #arena_id)
                } }))
            }

            Expr::Macro(m) if m.mac.path.is_ident("matches") => {
                let (scrutinee, pat) = m.mac.parse_body_with(|input: syn::parse::ParseStream| {
                    let e: Expr = input.parse()?;
                    input.parse::<Token![,]>()?;
                    let p = Pat::parse_multi_with_leading_vert(input)?;
                    Ok((e, p))
                })?;
                let cases: Vec<Pat> = match pat {
                    Pat::Or(o) => o.cases.into_iter().collect(),
                    other => vec![other],
                };
                for c in &cases {
                    if !matches!(c, Pat::Path(_) | Pat::Lit(_) | Pat::Ident(_)) {
                        return self.unsupported(c, "this pattern form (only paths and literals)");
                    }
                }
                let s = self.tr(&scrutinee)?;
                let (h, o) = (self.hoist(&s, "__s"), self.operand_named(&s, "__s"));
                let mut cases = cases.iter();
                let first = cases.next().unwrap();
                Ok(Tr::Row(quote! { {
                    #h
                    let __acc = #ops_id::eq(#arena_id, #o, #cap_id(&(#first)));
                    #( let __acc = { let __n = #ops_id::eq(#arena_id, #o, #cap_id(&(#cases))); #ops_id::or(#arena_id, __acc, __n) }; )*
                    __acc
                } }))
            }

            other => self.unsupported(other, "this expression form"),
        }
    }
}
