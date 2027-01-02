//! Build typed LinqR queries and domain rules from Rust structs, enums, and expressions.
//!
//! Import the derives, `q!`, `#[rules]`, and `#[guard]` through `linqr`.

use proc_macro::TokenStream;
use proc_macro2::{Ident, Span, TokenStream as Ts, TokenTree};
use quote::{ToTokens, format_ident, quote, quote_spanned};
use std::cell::RefCell;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Arm, BinOp, Block, Error, Expr, ExprClosure, ExprMacro, ExprPath, Item, ItemStruct, Member,
    Pat, Result, Stmt, Token, UnOp, parse_macro_input,
};

mod derive;
mod guard;
mod paths;
mod rules;

/// Capture an expression, optionally through a re-export with `q!(crate = facade::api; |t| t.id)`.
#[proc_macro]
pub fn q(input: TokenStream) -> TokenStream {
    let QInput {
        krate,
        entity,
        closure,
    } = parse_macro_input!(input as QInput);
    match expand(entity.as_ref(), &closure, &krate) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// The one declaration an entity needs. Set `#[linqr(crate = facade::api)]`
/// to use a renamed library or a re-export.
#[proc_macro_derive(Queryable, attributes(linqr))]
pub fn derive_queryable(input: TokenStream) -> TokenStream {
    let mut input = parse_macro_input!(input as syn::DeriveInput);
    paths::derive_root(&mut input)
        .and_then(|root| derive::queryable(&input, &root))
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

/// Supports the same `#[linqr(crate = path)]` option as `Queryable`.
/// A named output row usable in `.select(..)`, `.group_by(..).select(..)`, and `.aggregate(..)`.
#[proc_macro_derive(Projection, attributes(linqr))]
pub fn derive_projection(input: TokenStream) -> TokenStream {
    let mut input = parse_macro_input!(input as syn::DeriveInput);
    paths::derive_root(&mut input)
        .and_then(|root| derive::projection(&input, &root))
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

/// Defines domain methods usable on `&Entity`, in unadorned query closures, and in `q!`,
/// and optionally harvests `#[must]` / `#[should]` methods into `DeclaredPolicy::declared_policy()`.
/// Bare attributes use the method name as the code. Supply a fixed code and optional
/// description with e.g. `#[must("CAPACITY", "Capacity exceeded")]`.
/// Use `#[rules(crate = facade::api)]` to route generated code and nested `q!` through a re-export.
#[proc_macro_attribute]
pub fn rules(args: TokenStream, input: TokenStream) -> TokenStream {
    let item = parse_macro_input!(input as Item);
    rules::expand_rules(args.into(), item)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

/// Attaches column access classifications and veiling modes (`#[guard("pii.email")]` or
/// `#[guard(class = "pii.ssn", veil = "last4")]`) as schema notes read by `linqr::guard`.
#[proc_macro_attribute]
pub fn guard(args: TokenStream, item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as ItemStruct);
    guard::expand_guard(args.into(), item)
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

struct QInput {
    krate: syn::Path,
    entity: Option<syn::Type>,
    closure: ExprClosure,
}

impl syn::parse::Parse for QInput {
    fn parse(input: syn::parse::ParseStream) -> Result<Self> {
        let krate = if input.peek(Token![crate]) && input.peek2(Token![=]) {
            let path = paths::setting(input)?;
            input.parse::<Token![;]>()?;
            path
        } else {
            paths::default_root()
        };
        let starts_closure =
            input.peek(Token![|]) || input.peek(Token![||]) || input.peek(Token![move]);
        let entity = if starts_closure {
            None
        } else {
            let ty: syn::Type = input.parse()?;
            input.parse::<Token![=>]>()?;
            Some(ty)
        };
        Ok(QInput {
            krate,
            entity,
            closure: input.parse()?,
        })
    }
}

enum Tr {
    Row(Ts),
    Captured(Ts),
}

struct RowBinding {
    row: Ident,
    px: Ident,
    fields: Ident,
}

struct Cx<'a> {
    krate: &'a syn::Path,
    rows: Vec<RowBinding>,
    locals: RefCell<Vec<Ident>>,
    bound: RefCell<Vec<Ident>>,
    helpers: RefCell<Vec<Ts>>,
}

fn id(name: &str) -> Ident {
    Ident::new(name, Span::call_site())
}

fn expand(entity: Option<&syn::Type>, closure: &ExprClosure, krate: &syn::Path) -> Result<Ts> {
    let bad = || {
        Error::new(
            closure.inputs.span(),
            "q! expects row parameter(s) like `q!(|p| p.available)`, `q!(|a, b| a.id == b.a_id)`, or `q!(Entity => |p, min: i64| ..)`",
        )
    };
    if closure.inputs.is_empty() {
        return Err(bad());
    }

    // Multi-row binding mode: `q!(|a, b| ...)` when `entity` is `None` and every parameter is an untyped ident.
    if entity.is_none() && closure.inputs.len() > 1 {
        let mut rows = Vec::with_capacity(closure.inputs.len());
        let mut params = Vec::with_capacity(closure.inputs.len());
        let mut field_inits = Vec::with_capacity(closure.inputs.len());
        for (idx, input) in closure.inputs.iter().enumerate() {
            let px = format_ident!("__px{idx}", span = Span::call_site());
            let fields = format_ident!("__p{idx}", span = Span::call_site());
            let row = match input {
                Pat::Ident(pi) => {
                    params.push(quote! { #px });
                    pi.ident.clone()
                }
                Pat::Type(pt) => match &*pt.pat {
                    Pat::Ident(pi) => {
                        let ty = &pt.ty;
                        params.push(quote! { #px: #ty });
                        pi.ident.clone()
                    }
                    _ => return Err(bad()),
                },
                Pat::Wild(_) => {
                    params.push(quote! { #px });
                    format_ident!("__unused_row_{idx}")
                }
                _ => return Err(bad()),
            };
            field_inits.push(quote! {
                #[allow(unused_variables)]
                let #fields = #krate::explicit::fields_of(#px);
            });
            rows.push(RowBinding { row, px, fields });
        }
        let primary_px = rows[0].px.clone();
        let cx = Cx {
            krate,
            rows,
            locals: RefCell::default(),
            bound: RefCell::default(),
            helpers: RefCell::default(),
        };
        let body = cx.tr(&closure.body)?;
        let root = cx.operand(&body);
        let hoist = cx.hoist(&body, "__root");
        let helpers = cx.helpers.take();
        let capture = &closure.capture;
        let (arena, ops, cap) = (id("__a"), id("__ops"), id("__Cap"));
        return Ok(quote! {
            #capture |#(#params),*| {
                #[allow(unused_imports)]
                use #krate::expression::{ops as #ops, Cap as #cap};
                #(#field_inits)*
                #(#helpers)*
                #krate::explicit::with_arena(#primary_px, |#arena| {
                    #hoist
                    #krate::explicit::Q(#krate::explicit::QRoot::root(#root, #arena))
                })
            }
        });
    }

    let mut names = Vec::new();
    let mut types = Vec::new();
    for argument in closure.inputs.iter().skip(1) {
        let Pat::Type(ty) = argument else {
            return Err(Error::new(
                argument.span(),
                "name and type each argument, e.g. min: i64",
            ));
        };
        let Pat::Ident(name) = &*ty.pat else {
            return Err(bad());
        };
        names.push(name.ident.clone());
        types.push(&ty.ty);
    }
    let px = id("__px");
    let fields = id("__p");
    let (row, param) = match closure.inputs.first() {
        Some(Pat::Ident(pi)) => match entity {
            Some(ty) => (
                pi.ident.clone(),
                quote! { #px: &<#ty as #krate::entity::Queryable>::Proxy },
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
        Some(Pat::Wild(_)) => match entity {
            Some(ty) => (
                format_ident!("__unused_row"),
                quote! { #px: &<#ty as #krate::entity::Queryable>::Proxy },
            ),
            None => (format_ident!("__unused_row"), quote! { #px }),
        },
        _ => return Err(bad()),
    };
    let cx = Cx {
        krate,
        rows: vec![RowBinding {
            row: row.clone(),
            px: px.clone(),
            fields: fields.clone(),
        }],
        locals: RefCell::default(),
        bound: RefCell::default(),
        helpers: RefCell::default(),
    };
    cx.locals.borrow_mut().extend(names.iter().cloned());
    cx.bound.borrow_mut().extend(names.iter().cloned());
    if let Some(body) = names
        .is_empty()
        .then(|| direct_body(&row, &closure.body, &px, krate))
        .flatten()
    {
        let capture = &closure.capture;
        return Ok(quote! { #capture |#param| { #body } });
    }
    let body = cx.tr(&closure.body)?;
    let root = cx.operand(&body);
    let hoist = cx.hoist(&body, "__root");
    let helpers = cx.helpers.take();
    let capture = &closure.capture;
    let (arena, ops, cap) = (id("__a"), id("__ops"), id("__Cap"));
    let arguments = (!names.is_empty()).then(|| {
        quote! {
            let (#(#names,)*) = #krate::explicit::with_arena(#px, |#arena|
                (#(#arena.argument::<#types>(),)*));
        }
    });
    let predicate = quote! {
        #capture |#param| {
            #[allow(unused_imports)]
            use #krate::expression::{ops as #ops, Cap as #cap};
            #[allow(unused_variables)]
            let #fields = #krate::explicit::fields_of(#px);
            #arguments
            #(#helpers)*
            #krate::explicit::with_arena(#px, |#arena| {
                #hoist
                #krate::explicit::Q(#krate::explicit::QRoot::root(#root, #arena))
            })
        }
    };
    if names.is_empty() {
        return Ok(predicate);
    }
    let template = Ident::new("__linqr_template", Span::mixed_site());
    Ok(quote! {{
        let #template = <#entity as #krate::Queryable>::rule(#predicate);
        move |#(#names: #types),*| #krate::expression::bind_arguments(
            &#template, [#(#krate::ColumnType::to_scalar(&#names)),*])
    }})
}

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

fn direct_body(row: &Ident, body: &Expr, px: &Ident, krate: &syn::Path) -> Option<Ts> {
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
        if matches!(e, Expr::Unary(u) if matches!(u.op, UnOp::Deref(_)) && matches!(&*u.expr, Expr::Path(p) if p.path.is_ident(row)))
            && members.is_empty()
        {
            return Some((quote! { &[] }, quote! { __fields.expr(__arena) }));
        }
        if !matches!(e, Expr::Path(p) if p.path.is_ident(row)) {
            return None;
        }
        members.reverse();
        let (last, base) = members.split_last()?;
        let path = quote! { &[#(stringify!(#members)),*] };
        match last {
            Member::Named(name) => {
                let nav: Option<Vec<_>> = base
                    .iter()
                    .map(|m| match m {
                        Member::Named(n) => Some(format_ident!("__{}", n, span = n.span())),
                        _ => None,
                    })
                    .collect();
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
        return Some(quote! {
            #krate::explicit::direct_field(#px, #path, |__arena| {
                let __fields = #krate::explicit::fields_of(#px); #access
            })
        });
    }
    let Expr::Binary(b) = body else { return None };
    let ((path, access), value, reverse) = if let Some(f) = field(row, &b.left) {
        (f, &*b.right, false)
    } else {
        (field(row, &b.right)?, &*b.left, true)
    };
    let value = ungroup(value);
    let integer_literal = |e: &Expr| matches!(e, Expr::Lit(l) if matches!(l.lit, syn::Lit::Int(_)));
    let eligible = integer_literal(value)
        || matches!(value, Expr::Path(p) if !p.path.is_ident(row) && !p.path.is_ident("None"))
        || matches!(value, Expr::Unary(u) if matches!(u.op, UnOp::Neg(_)) && integer_literal(&u.expr));
    if !eligible {
        return None;
    }
    let (method, op) = comparison(&b.op, reverse)?;
    let method = Ident::new(method, b.op.span());
    let op = Ident::new(op, b.op.span());
    Some(quote! {
        let __fields = #krate::explicit::fields_of(#px);
        #krate::explicit::direct_compare(#px, #path, #krate::ir::CmpOp::#op,
            #krate::expression::Cap(&(#value)), |__arena| #access,
            |__arena, __field, __value| #krate::expression::ops::#method(__arena, __field, __value))
    })
}

/// Splits a match arm into its pattern and its guard. syn holds a guard inside the pattern.
fn arm_parts(arm: &syn::Arm) -> (&Pat, Option<&Expr>) {
    match &arm.pat {
        Pat::Guard(guarded) => (&guarded.pat, Some(&guarded.guard)),
        pat => (pat, None),
    }
}

fn match_operands(m: &syn::ExprMacro) -> Result<(Expr, Pat)> {
    m.mac.parse_body_with(|input: syn::parse::ParseStream| {
        let value = input.parse()?;
        input.parse::<Token![,]>()?;
        Ok((value, Pat::parse_multi_with_leading_vert(input)?))
    })
}

fn collect_pat_idents(pat: &Pat, out: &mut Vec<Ident>) {
    match pat {
        Pat::Ident(pi) => {
            out.push(pi.ident.clone());
            if let Some((_, sub)) = &pi.subpat {
                collect_pat_idents(sub, out);
            }
        }
        Pat::Tuple(t) => t.elems.iter().for_each(|p| collect_pat_idents(p, out)),
        Pat::TupleStruct(ts) => ts.elems.iter().for_each(|p| collect_pat_idents(p, out)),
        Pat::Struct(s) => s
            .fields
            .iter()
            .for_each(|f| collect_pat_idents(&f.pat, out)),
        Pat::Slice(s) => s.elems.iter().for_each(|p| collect_pat_idents(p, out)),
        Pat::Reference(r) => collect_pat_idents(&r.pat, out),
        Pat::Type(t) => collect_pat_idents(&t.pat, out),
        Pat::Paren(p) => collect_pat_idents(&p.pat, out),
        Pat::Or(o) => {
            if let Some(first) = o.cases.first() {
                collect_pat_idents(first, out);
            }
        }
        _ => {}
    }
}

struct MentionFinder<F> {
    matches: F,
    shadowed: Vec<Ident>,
    found: bool,
}

impl<F: Fn(&Ident) -> bool> MentionFinder<F> {
    fn tokens_mention(&self, ts: Ts) -> bool {
        ts.into_iter().any(|tt| match tt {
            TokenTree::Ident(i) => !self.shadowed.contains(&i) && (self.matches)(&i),
            TokenTree::Group(g) => self.tokens_mention(g.stream()),
            _ => false,
        })
    }
}

impl<'ast, F: Fn(&Ident) -> bool> Visit<'ast> for MentionFinder<F> {
    fn visit_expr_path(&mut self, node: &'ast ExprPath) {
        if self.found {
            return;
        }
        if node.qself.is_none()
            && let Some(ident) = node.path.get_ident()
            && !self.shadowed.contains(ident)
            && (self.matches)(ident)
        {
            self.found = true;
            return;
        }
        visit::visit_expr_path(self, node);
    }

    fn visit_expr_macro(&mut self, node: &'ast ExprMacro) {
        if self.found {
            return;
        }
        if node.mac.path.is_ident("matches")
            && let Ok((value, _)) = match_operands(node)
        {
            self.visit_expr(&value);
            return;
        }
        if self.tokens_mention(node.mac.tokens.clone()) {
            self.found = true;
        }
    }

    fn visit_expr_closure(&mut self, node: &'ast ExprClosure) {
        if self.found {
            return;
        }
        let mark = self.shadowed.len();
        for pat in &node.inputs {
            collect_pat_idents(pat, &mut self.shadowed);
        }
        self.visit_expr(&node.body);
        self.shadowed.truncate(mark);
    }

    fn visit_arm(&mut self, node: &'ast Arm) {
        if self.found {
            return;
        }
        let mark = self.shadowed.len();
        let (pat, guard) = arm_parts(node);
        collect_pat_idents(pat, &mut self.shadowed);
        if let Some(guard) = guard {
            self.visit_expr(guard);
        }
        self.visit_expr(&node.body);
        self.shadowed.truncate(mark);
    }

    fn visit_block(&mut self, node: &'ast Block) {
        if self.found {
            return;
        }
        let mark = self.shadowed.len();
        for stmt in &node.stmts {
            if self.found {
                break;
            }
            if let Stmt::Local(local) = stmt {
                if let Some(init) = &local.init {
                    self.visit_expr(&init.expr);
                    if let Some((_, diverge)) = &init.diverge {
                        self.visit_expr(diverge);
                    }
                }
                collect_pat_idents(&local.pat, &mut self.shadowed);
            } else {
                self.visit_stmt(stmt);
            }
        }
        self.shadowed.truncate(mark);
    }
}

impl Cx<'_> {
    fn find_row(&self, ident: &Ident) -> Option<&RowBinding> {
        self.rows.iter().find(|r| r.row == *ident)
    }

    fn mentions_row(&self, expr: &Expr) -> bool {
        let locals = self.locals.borrow();
        let mut finder = MentionFinder {
            matches: |i: &Ident| self.find_row(i).is_some() || locals.contains(i),
            shadowed: Vec::new(),
            found: false,
        };
        finder.visit_expr(expr);
        finder.found
    }

    fn hoist(&self, t: &Tr, name: &str) -> Ts {
        match t {
            Tr::Row(ts) => {
                let id = Ident::new(name, Span::call_site());
                quote! { let #id = #ts; }
            }
            Tr::Captured(_) => Ts::new(),
        }
    }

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
        let krate = self.krate;
        let (arena_id, ops_id) = (id("__a"), id("__ops"));
        if !self.mentions_row(e) {
            return Ok(Tr::Captured(e.to_token_stream()));
        }
        match e {
            Expr::Paren(p) => self.tr(&p.expr),
            Expr::Group(g) => self.tr(&g.expr),
            Expr::Block(b) => self.tr_block(&b.block),

            Expr::Path(p)
                if p.path
                    .get_ident()
                    .is_some_and(|i| self.locals.borrow().contains(i)) =>
            {
                Ok(Tr::Row(p.to_token_stream()))
            }

            Expr::Path(_) => Err(Error::new(
                e.span(),
                "q!: the row itself is not a value; use one of its columns (p.column) or pass it to a predicate helper",
            )),

            Expr::Unary(u)
                if matches!(u.op, UnOp::Deref(_))
                    && matches!(&*u.expr, Expr::Path(p) if p.path.get_ident().is_some_and(|i| self.find_row(i).is_some())) =>
            {
                let Expr::Path(p) = &*u.expr else {
                    unreachable!()
                };
                let row_id = &self.find_row(p.path.get_ident().unwrap()).unwrap().fields;
                Ok(Tr::Row(quote! { #row_id.expr(#arena_id) }))
            }

            Expr::Field(f) => {
                let mut members: Vec<&Member> = Vec::new();
                let mut cur: &Expr = e;
                let root_id: Option<Ident> = loop {
                    match cur {
                        Expr::Field(ef) => {
                            members.push(&ef.member);
                            cur = &ef.base;
                        }
                        Expr::Path(p) => {
                            break p.path.get_ident().and_then(|i| {
                                if let Some(binding) = self.find_row(i) {
                                    Some(binding.fields.clone())
                                } else if self.locals.borrow().contains(i) {
                                    Some(i.clone())
                                } else {
                                    None
                                }
                            });
                        }
                        _ => break None,
                    }
                };
                let Some(row_id) = root_id else {
                    return self.unsupported(
                        e,
                        "field access on anything but the row (p.column, p.nested.column)",
                    );
                };
                members.reverse();
                if matches!(members.last(), Some(Member::Unnamed(_))) {
                    let nav = members.iter().map(|m| match m {
                        Member::Named(n) => {
                            let name = format_ident!("__{}", n, span = n.span());
                            quote! { .#name() }
                        }
                        Member::Unnamed(i) => quote! { .#i },
                    });
                    return Ok(Tr::Row(quote! { #row_id #(#nav)* .expr(#arena_id) }));
                }
                if !members.iter().all(|m| matches!(m, Member::Named(_))) {
                    return self.unsupported(e, "mixed named and tuple field access");
                }
                let (last_member, base_members) =
                    members.split_last().expect("at least one segment");
                let Member::Named(last) = last_member else {
                    unreachable!()
                };
                let nav = base_members.iter().map(|m| match m {
                    Member::Named(n) => format_ident!("__{}", n, span = n.span()),
                    Member::Unnamed(_) => unreachable!(),
                });
                let _ = f;
                Ok(Tr::Row(
                    quote_spanned! { last.span()=> #row_id #(.#nav())* .#last(#arena_id) },
                ))
            }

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
                    type __LinqrShape = <#path as #krate::explicit::ProjectionLiteral>::Shape;
                    __LinqrShape { #(#inits,)* }
                } }))
            }

            Expr::Unary(u) => match u.op {
                UnOp::Not(_) => {
                    let x = self.tr(&u.expr)?;
                    let (h, o) = (self.hoist(&x, "__x"), self.operand_named(&x, "__x"));
                    Ok(Tr::Row(quote! { { #h #ops_id::not(#arena_id, #o) } }))
                }
                UnOp::Neg(_) => {
                    let x = self.tr(&u.expr)?;
                    let (h, o) = (self.hoist(&x, "__x"), self.operand_named(&x, "__x"));
                    Ok(Tr::Row(quote! { { #h #ops_id::neg(#arena_id, #o) } }))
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
                let operand = |expr: &Expr| match expr {
                    Expr::Path(p) if p.path.is_ident("None") => {
                        Ok(Tr::Row(quote! { #ops_id::none(#arena_id) }))
                    }
                    _ => self.tr(expr),
                };
                let (l, r) = (operand(&b.left)?, operand(&b.right)?);
                let (hl, hr) = (self.hoist(&l, "__l"), self.hoist(&r, "__r"));
                let (ol, or) = (self.operand_named(&l, "__l"), self.operand_named(&r, "__r"));
                Ok(Tr::Row(
                    quote_spanned! { b.op.span()=> { #hl #hr #ops_id::#f(#arena_id, #ol, #or) } },
                ))
            }

            Expr::MethodCall(m) => {
                let row_recv = {
                    let mut r: &Expr = &m.receiver;
                    loop {
                        match r {
                            Expr::Paren(p) => r = &p.expr,
                            Expr::Group(g) => r = &g.expr,
                            _ => break,
                        }
                    }
                    match r {
                        Expr::Path(p) => p.path.get_ident().and_then(|i| self.find_row(i)),
                        _ => None,
                    }
                };
                if let Some(binding) = row_recv {
                    if let Some(bad) = m.args.iter().find(|a| self.mentions_row(a)) {
                        return self.unsupported(bad, "a column inside a rule method argument");
                    }
                    if let Some(bad) = m.args.iter().find(|a| {
                        let bound = self.bound.borrow();
                        Self::mentions_any(a, &bound)
                    }) {
                        return self.unsupported(
                            bad,
                            "a binding made inside q! as a rule method argument",
                        );
                    }
                    let px = &binding.px;
                    let q_method = format_ident!("__linqr_q_{}", m.method, span = m.method.span());
                    let args = m.args.iter();
                    let name = format_ident!("__h{}", self.helpers.borrow().len());
                    self.helpers
                        .borrow_mut()
                        .push(quote_spanned! { m.method.span()=>
                            let #name = #px.#q_method(#(#args),*);
                        });
                    return Ok(Tr::Row(quote! { #name.0 }));
                }
                if !self.mentions_row(&m.receiver) {
                    return self.unsupported(
                        &m.method,
                        "calling a method on a captured value with a column as argument",
                    );
                }
                let method_name = m.method.to_string();
                if matches!(
                    method_name.as_str(),
                    "is_some_and" | "is_none_or" | "map" | "and_then" | "any" | "all"
                ) && m.args.len() == 1
                    && let Expr::Closure(cl) = &m.args[0]
                {
                    if cl.inputs.len() != 1 {
                        return self.unsupported(
                            cl,
                            &format!("{method_name} requires a single-argument closure"),
                        );
                    }
                    let pat = &cl.inputs[0];
                    let var = match pat {
                        Pat::Ident(pi) if pi.by_ref.is_none() && pi.subpat.is_none() => {
                            Some(pi.ident.clone())
                        }
                        Pat::Wild(_) => None,
                        _ => {
                            return self.unsupported(
                                    pat,
                                    &format!("{method_name} closure parameter must be a simple identifier or `_`"),
                                );
                        }
                    };
                    let recv = self.tr(&m.receiver)?;
                    let (h, o) = (
                        self.hoist(&recv, "__recv"),
                        self.operand_named(&recv, "__recv"),
                    );
                    let param_ident = var.clone().unwrap_or_else(|| id("__some"));
                    if let Some(ref v) = var {
                        self.locals.borrow_mut().push(v.clone());
                        self.bound.borrow_mut().push(v.clone());
                    }
                    let body = self.tr(&cl.body);
                    if var.is_some() {
                        self.locals.borrow_mut().pop();
                        self.bound.borrow_mut().pop();
                    }
                    let body = body?;
                    let (hb, ob) = (
                        self.hoist(&body, "__some_body"),
                        self.operand_named(&body, "__some_body"),
                    );
                    let method_ident = &m.method;
                    let body_expr = if matches!(
                        method_name.as_str(),
                        "is_some_and" | "is_none_or" | "any" | "all"
                    ) {
                        quote! { #ops_id::value::<bool>(#arena_id, #ob) }
                    } else {
                        quote! { #ops_id::value(#arena_id, #ob) }
                    };
                    return Ok(Tr::Row(quote_spanned! { m.method.span()=> {
                        #h
                        #o.#method_ident(#arena_id, |#arena_id, #param_ident| {
                            #hb
                            #body_expr
                        })
                    } }));
                }
                if matches!(
                    method_name.as_str(),
                    "unwrap_or"
                        | "between"
                        | "contains"
                        | "l2_distance"
                        | "cosine_distance"
                        | "inner_product"
                ) {
                    let recv = self.tr(&m.receiver)?;
                    let (h, o) = (
                        self.hoist(&recv, "__recv"),
                        self.operand_named(&recv, "__recv"),
                    );
                    let mut arg_hoists = Vec::with_capacity(m.args.len());
                    let mut arg_ops = Vec::with_capacity(m.args.len());
                    for (idx, arg) in m.args.iter().enumerate() {
                        let translated = self.tr(arg)?;
                        let name = format!("__arg{idx}");
                        arg_hoists.push(self.hoist(&translated, &name));
                        arg_ops.push(self.operand_named(&translated, &name));
                    }
                    let method = &m.method;
                    return Ok(Tr::Row(quote_spanned! { m.method.span()=> {
                        #h
                        #(#arg_hoists)*
                        #o.#method(#arena_id #(, #arg_ops)*)
                    } }));
                }
                if let Some(bad) = m.args.iter().find(|a| self.mentions_row(a)) {
                    return self.unsupported(bad, "a column inside a method argument");
                }
                let recv = self.tr(&m.receiver)?;
                let (h, o) = (
                    self.hoist(&recv, "__recv"),
                    self.operand_named(&recv, "__recv"),
                );
                let (method, args) = (&m.method, m.args.iter());
                Ok(Tr::Row(
                    quote_spanned! { m.method.span()=> { #h #o.#method(#arena_id #(, #args)*) } },
                ))
            }

            Expr::Call(c) => {
                let row_arg = |a: &Expr| match a {
                    Expr::Path(p) => p.path.get_ident().and_then(|i| self.find_row(i)),
                    _ => None,
                };
                if !c.args.iter().any(|a| row_arg(a).is_some()) {
                    return self.unsupported(
                        e,
                        "a function call on column values (pass the row itself to a predicate helper instead)",
                    );
                }
                let rest: Vec<&Expr> = c.args.iter().filter(|a| row_arg(a).is_none()).collect();
                if let Some(bad) = rest.iter().find(|a| self.mentions_row(a)) {
                    return self.unsupported(*bad, "a column inside a helper argument");
                }
                if let Some(bad) = rest.iter().find(|a| {
                    let bound = self.bound.borrow();
                    Self::mentions_any(a, &bound)
                }) {
                    return self.unsupported(bad, "a binding made inside q! as a helper argument");
                }
                let args = c.args.iter().map(|a| match row_arg(a) {
                    Some(b) => b.px.to_token_stream(),
                    None => a.to_token_stream(),
                });
                let func = &c.func;
                let name = format_ident!("__h{}", self.helpers.borrow().len());
                self.helpers
                    .borrow_mut()
                    .push(quote_spanned! { c.func.span()=>
                        let #name = #func(#(#args),*);
                    });
                Ok(Tr::Row(quote! {{
                    let predicate: #krate::explicit::Ex<bool> =
                        #krate::explicit::QRoot::root(#name, #arena_id);
                    predicate
                }}))
            }

            Expr::Macro(m) if m.mac.path.is_ident("matches") => {
                let (scrutinee, pat) = match_operands(m)?;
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

            Expr::If(i) => {
                let Some((_, else_branch)) = &i.else_branch else {
                    return self.unsupported(&i.if_token, "an `if` without `else`");
                };
                let (c, t, e) = (
                    self.tr(&i.cond)?,
                    self.tr_block(&i.then_branch)?,
                    self.tr(else_branch)?,
                );
                let (hc, ht, he) = (
                    self.hoist(&c, "__c"),
                    self.hoist(&t, "__t"),
                    self.hoist(&e, "__e"),
                );
                let (oc, ot, oe) = (
                    self.operand_named(&c, "__c"),
                    self.operand_named(&t, "__t"),
                    self.operand_named(&e, "__e"),
                );
                Ok(Tr::Row(
                    quote_spanned! { i.if_token.span()=> { #hc #ht #he #ops_id::case(#arena_id, #oc, #ot, #oe) } },
                ))
            }

            Expr::Match(m) => {
                if !self.mentions_row(&m.expr) {
                    return self.unsupported(
                        &m.expr,
                        "matching on a captured value with columns in the arms (decide outside q!, or match on a column)",
                    );
                }
                let Some((last, rest)) = m.arms.split_last() else {
                    return self.unsupported(&m.match_token, "an empty match");
                };
                let (last_pat, last_guard) = arm_parts(last);
                if last_guard.is_some() {
                    return self.unsupported(
                        last_pat,
                        "a guard on the last arm (the last arm becomes ELSE)",
                    );
                }
                let s = self.tr(&m.expr)?;
                let (hs, os) = (self.hoist(&s, "__s"), self.operand_named(&s, "__s"));

                let check_arms = m.arms.iter().map(|arm| {
                    let (pat, guard) = arm_parts(arm);
                    let guard = guard.map(|_| quote! { if #krate::explicit::guard() });
                    quote_spanned! { pat.span()=> #pat #guard => (), }
                });
                let check = quote_spanned! { m.match_token.span()=>
                    #krate::explicit::match_check(&#os, |__v| match __v { #(#check_arms)* });
                };

                let lv = self.tr(&last.body)?;
                let (hl, ol) = (self.hoist(&lv, "__e"), self.operand_named(&lv, "__e"));
                let mut acc = quote! { { #hl #ops_id::value(#arena_id, #ol) } };
                for arm in rest.iter().rev() {
                    let (pat, guard) = arm_parts(arm);
                    let pat_cond = self.pat_cond(&os, pat)?;
                    let guard = match guard {
                        Some(g) => Some(self.tr(g)?),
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
                            return self
                                .unsupported(pat, "a catch-all arm that is not the last arm");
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

    fn mentions_any(expr: &Expr, names: &[Ident]) -> bool {
        let mut finder = MentionFinder {
            matches: |i: &Ident| names.contains(i),
            shadowed: Vec::new(),
            found: false,
        };
        finder.visit_expr(expr);
        finder.found
    }

    fn tr_block(&self, block: &Block) -> Result<Tr> {
        let Some((Stmt::Expr(tail, None), stmts)) = block.stmts.split_last() else {
            return self.unsupported(block, "a block without a final value expression");
        };
        if stmts.is_empty() {
            return self.tr(tail);
        }
        let locals = self.locals.borrow().len();
        let bound = self.bound.borrow().len();
        let result = self.tr_let_block(stmts, tail);
        self.locals.borrow_mut().truncate(locals);
        self.bound.borrow_mut().truncate(bound);
        result
    }

    fn tr_let_block(&self, stmts: &[Stmt], tail: &Expr) -> Result<Tr> {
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
                return self.unsupported(
                    *c,
                    "this pattern form (only unit variants, literals and `_`)",
                );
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
