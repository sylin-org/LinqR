//! `#[rules]` domain vocabulary (including declarative `#[must]` / `#[should]` invariants)
//! and `#[derive(Validatable)]`.

use proc_macro2::{Group, Ident, TokenStream as Tokens, TokenTree};
use quote::{format_ident, quote, ToTokens};
use syn::parse::{Parse, ParseStream};
use syn::visit_mut::{self, VisitMut};
use syn::{
    Attribute, Block, Error, Expr, ExprLit, ExprMacro, ExprPath, FnArg, ImplItem, Item, ItemImpl,
    Lit, LitStr, Meta, Pat, ReceiverKind, ReturnType, Safety, Token, Type,
};

pub fn expand_rules(args: Tokens, input: Item) -> syn::Result<Tokens> {
    if !args.is_empty() {
        return Err(Error::new_spanned(args, "rules takes no arguments"));
    }
    match input {
        Item::Impl(item) => expand_impl(item),
        Item::Struct(mut item) => {
            for field in &mut item.fields {
                let mut label = None;
                for attr in field
                    .attrs
                    .iter()
                    .filter(|attr| attr.path().is_ident("rule"))
                {
                    attr.parse_nested_meta(|meta| {
                        if !meta.path.is_ident("label") || label.is_some() {
                            return Err(meta.error("expected one rule label"));
                        }
                        label = Some(meta.value()?.parse::<LitStr>()?);
                        Ok(())
                    })?;
                }
                field.attrs.retain(|attr| !attr.path().is_ident("rule"));
                if let Some(label) = label {
                    field
                        .attrs
                        .push(syn::parse_quote!(#[linqr(note("rules", "label", #label))]));
                }
            }
            Ok(quote!(#item))
        }
        _ => Err(Error::new_spanned(
            input,
            "rules requires a struct or inherent impl",
        )),
    }
}

struct RuleSpec {
    code: LitStr,
    description: Option<LitStr>,
}

impl Parse for RuleSpec {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let code: LitStr = input.parse()?;
        let description = if input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                None
            } else {
                Some(input.parse::<LitStr>()?)
            }
        } else {
            None
        };
        Ok(Self { code, description })
    }
}

fn harvest_doc(attrs: &[Attribute]) -> Option<String> {
    let mut lines = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let Meta::NameValue(nv) = &attr.meta {
            if let Expr::Lit(ExprLit {
                lit: Lit::Str(s), ..
            }) = &nv.value
            {
                let trimmed = s.value().trim().to_owned();
                if !trimmed.is_empty() {
                    lines.push(trimmed);
                }
            }
        }
    }
    (!lines.is_empty()).then(|| lines.join(" "))
}

fn expand_impl(mut item: ItemImpl) -> syn::Result<Tokens> {
    let Type::Path(entity) = item.self_ty.as_ref().clone() else {
        return Err(Error::new_spanned(
            item.self_ty,
            "rules requires a named entity",
        ));
    };
    let Some(segment) = entity.path.segments.last() else {
        unreachable!()
    };
    if item.trait_.is_some() || !item.generics.params.is_empty() || entity.path.segments.len() != 1
    {
        return Err(Error::new_spanned(
            entity,
            "rules requires a local entity name in a non-generic inherent impl",
        ));
    }
    let proxy = format_ident!("{}Proxy", segment.ident);
    let mut methods = Vec::new();
    let mut declared_invariants = Vec::new();

    for member in &mut item.items {
        let ImplItem::Fn(method) = member else {
            return Err(Error::new_spanned(member, "rules expects methods"));
        };
        let sig = &method.sig;
        if !sig.receiver().is_some_and(|receiver| {
            matches!(receiver.kind, ReceiverKind::Reference(_, _, None))
                && receiver.mutability.is_none()
        }) || !sig.generics.params.is_empty()
            || sig.asyncness.is_some()
            || !matches!(sig.safety, Safety::Default)
            || sig.constness.is_some()
        {
            return Err(Error::new_spanned(
                sig,
                "a domain rule needs a plain &self method",
            ));
        }
        let ReturnType::Type(_, output) = &sig.output else {
            return Err(Error::new_spanned(
                sig,
                "a domain rule must declare a return type",
            ));
        };
        let col_ty = rule_column_type(output);
        let is_bool_return = matches!(
            output.as_ref(),
            Type::Path(p) if p.qself.is_none() && p.path.is_ident("bool")
        );

        let mut arg_idents = Vec::new();
        for input in sig.inputs.iter().skip(1) {
            let FnArg::Typed(typed) = input else {
                return Err(Error::new_spanned(
                    input,
                    "a rule argument must have a name",
                ));
            };
            let Pat::Ident(pat_ident) = typed.pat.as_ref() else {
                return Err(Error::new_spanned(
                    input,
                    "a rule argument must have a name",
                ));
            };
            arg_idents.push(pat_ident.ident.clone());
        }

        let doc_summary = harvest_doc(&method.attrs);
        let mut kept_attrs = Vec::with_capacity(method.attrs.len());
        for attr in std::mem::take(&mut method.attrs) {
            let is_must = attr.path().is_ident("must");
            let is_should = attr.path().is_ident("should");
            if is_must || is_should {
                if !is_bool_return || !arg_idents.is_empty() {
                    return Err(Error::new_spanned(
                        attr,
                        "#[must(..)] and #[should(..)] require a zero-argument `&self -> bool` rule method",
                    ));
                }
                let spec: RuleSpec = attr.parse_args()?;
                let code = spec.code;
                let desc = spec
                    .description
                    .map(|d| d.value())
                    .or_else(|| doc_summary.clone())
                    .unwrap_or_else(|| format!("Rule {}", code.value()));
                let q_name = format_ident!("__linqr_q_{}", sig.ident);
                let builder_fn = if is_must {
                    format_ident!("must")
                } else {
                    format_ident!("warn")
                };
                declared_invariants.push(quote! {
                    __policy = __policy
                        .#builder_fn(#code, #desc, |__p| __p.#q_name())
                        .expect("declarative #[rules] invariant is valid and unique");
                });
            } else {
                kept_attrs.push(attr);
            }
        }
        method.attrs = kept_attrs;

        let name = &sig.ident;
        let receiver = format_ident!("__linqr_rule_row");
        let q_name = format_ident!("__linqr_q_{}", name);
        let inputs = &sig.inputs;
        let vis = &method.vis;
        let attrs = &method.attrs;
        let body = &method.block;
        let explicit = match body.stmts.as_slice() {
            [syn::Stmt::Expr(expr, None)] => {
                let mut cloned = expr.clone();
                replace_receiver_expr(&mut cloned, &receiver);
                cloned.to_token_stream()
            }
            _ => {
                let mut cloned = body.clone();
                replace_receiver_block(&mut cloned, &receiver);
                cloned.to_token_stream()
            }
        };
        methods.push(quote! {
            #(#attrs)*
            #vis fn #name(#inputs) -> <#col_ty as ::linqr::capture::RuleOutput>::Proxy {
                ::linqr::capture::eval_explicit_rule::<#entity, #col_ty, _>(
                    self,
                    |__p| __p.#q_name(#(#arg_idents),*),
                )
            }

            #(#attrs)*
            #[doc(hidden)]
            #vis fn #q_name(#inputs) -> ::linqr::explicit::Q<::linqr::explicit::Ex<#col_ty>> {
                (::linqr::q!(#entity => |#receiver| #explicit))(self)
            }
        });
    }

    let policy_block = (!declared_invariants.is_empty()).then(|| {
        quote! {
            impl #entity {
                /// Returns the [`Policy`](::linqr::policy::Policy) declared by `#[must(..)]` and
                /// `#[should(..)]` methods in this `#[rules]` block.
                pub fn policy() -> ::linqr::policy::Policy<Self> {
                    let mut __policy = ::linqr::policy::Policy::<Self>::new();
                    #(#declared_invariants)*
                    __policy
                }
            }
        }
    });

    Ok(quote! {
        #item
        impl #proxy { #(#methods)* }
        #policy_block
    })
}

fn rule_column_type(ty: &Type) -> Tokens {
    if let Type::Reference(r) = ty {
        if r.mutability.is_none() {
            match r.elem.as_ref() {
                Type::Path(p) if p.qself.is_none() && p.path.is_ident("str") => {
                    return quote!(::std::string::String);
                }
                Type::Slice(s) => {
                    if let Type::Path(p) = s.elem.as_ref() {
                        if p.qself.is_none() && p.path.is_ident("u8") {
                            return quote!(::std::vec::Vec<u8>);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    ty.to_token_stream()
}

struct ReceiverRewriter<'a> {
    receiver: &'a Ident,
}

impl VisitMut for ReceiverRewriter<'_> {
    fn visit_expr_path_mut(&mut self, node: &mut ExprPath) {
        if node.qself.is_none() && node.path.is_ident("self") {
            let span = node.path.segments[0].ident.span();
            node.path.segments[0].ident = Ident::new(&self.receiver.to_string(), span);
            return;
        }
        visit_mut::visit_expr_path_mut(self, node);
    }

    fn visit_expr_macro_mut(&mut self, node: &mut ExprMacro) {
        node.mac.tokens = replace_receiver_tokens(node.mac.tokens.clone(), self.receiver);
    }
}

fn replace_receiver_expr(expr: &mut Expr, receiver: &Ident) {
    ReceiverRewriter { receiver }.visit_expr_mut(expr);
}

fn replace_receiver_block(block: &mut Block, receiver: &Ident) {
    ReceiverRewriter { receiver }.visit_block_mut(block);
}

fn replace_receiver_tokens(tokens: Tokens, receiver: &Ident) -> Tokens {
    tokens
        .into_iter()
        .map(|token| match token {
            TokenTree::Ident(ident) if ident == "self" => {
                TokenTree::Ident(Ident::new(&receiver.to_string(), ident.span()))
            }
            TokenTree::Group(group) => {
                let mut replacement = Group::new(
                    group.delimiter(),
                    replace_receiver_tokens(group.stream(), receiver),
                );
                replacement.set_span(group.span());
                TokenTree::Group(replacement)
            }
            token => token,
        })
        .collect()
}

pub fn derive_validatable(input: syn::DeriveInput) -> syn::Result<Tokens> {
    let syn::Data::Struct(data) = &input.data else {
        return Err(Error::new_spanned(
            &input,
            "Validatable requires a single-field wrapper",
        ));
    };
    let syn::Fields::Unnamed(fields) = &data.fields else {
        return Err(Error::new_spanned(
            &input,
            "Validatable requires a tuple wrapper",
        ));
    };
    if fields.unnamed.len() != 1 {
        return Err(Error::new_spanned(
            fields,
            "Validatable requires a single-field wrapper",
        ));
    }
    let Type::Path(path) = &fields.unnamed[0].ty else {
        return Err(Error::new_spanned(
            fields,
            "Validatable requires a Vec<Row> wrapper",
        ));
    };
    let Some(segment) = path
        .path
        .segments
        .last()
        .filter(|segment| segment.ident == "Vec")
    else {
        return Err(Error::new_spanned(
            path,
            "Validatable requires a Vec<Row> wrapper",
        ));
    };
    let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
        return Err(Error::new_spanned(segment, "expected Vec<Row>"));
    };
    let Some(syn::GenericArgument::Type(row)) = args.args.first() else {
        return Err(Error::new_spanned(args, "expected Vec<Row>"));
    };
    let name = &input.ident;
    let (impl_generics, ty_generics, clause) = input.generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics ::core::convert::AsRef<[#row]> for #name #ty_generics #clause {
            fn as_ref(&self) -> &[#row] { &self.0 }
        }
        impl #impl_generics ::linqr::policy::Validate<#row> for #name #ty_generics #clause {
            fn validate(self, policy: &::linqr::policy::Policy<#row>) -> Result<Self, ::linqr::policy::Rejected<Self>> {
                ::linqr::policy::RuleBatch::validate_batch(self, policy)
            }
        }
    })
}
