//! Generate rule expressions and validation code for `linqr-rules`.

use proc_macro::TokenStream;
use proc_macro2::{Group, Ident, TokenStream as Tokens, TokenTree};
use quote::{format_ident, quote, ToTokens};
use syn::{
    parse_macro_input, Error, FnArg, ImplItem, Item, ItemImpl, LitStr, Pat, ReturnType, Type,
};

#[proc_macro_attribute]
pub fn rules(args: TokenStream, input: TokenStream) -> TokenStream {
    if !args.is_empty() {
        return Error::new(proc_macro2::Span::call_site(), "rules takes no arguments")
            .to_compile_error()
            .into();
    }
    expand(parse_macro_input!(input as Item))
        .unwrap_or_else(|err| err.to_compile_error())
        .into()
}

fn expand(item: Item) -> syn::Result<Tokens> {
    match item {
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
            item,
            "rules requires a struct or inherent impl",
        )),
    }
}

fn expand_impl(item: ItemImpl) -> syn::Result<Tokens> {
    let Type::Path(entity) = item.self_ty.as_ref() else {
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
    for member in &item.items {
        let ImplItem::Fn(method) = member else {
            return Err(Error::new_spanned(member, "rules expects methods"));
        };
        let sig = &method.sig;
        if !sig
            .receiver()
            .is_some_and(|receiver| receiver.reference.is_some() && receiver.mutability.is_none())
            || !sig.generics.params.is_empty()
            || sig.asyncness.is_some()
            || sig.unsafety.is_some()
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
            arg_idents.push(&pat_ident.ident);
        }
        let name = &sig.ident;
        let receiver = format_ident!("__linqr_rule_row");
        let q_name = format_ident!("__linqr_q_{}", name);
        let inputs = &sig.inputs;
        let vis = &method.vis;
        let attrs = &method.attrs;
        let body = &method.block;
        let expression = match body.stmts.as_slice() {
            [syn::Stmt::Expr(expr, None)] => expr.to_token_stream(),
            _ => body.to_token_stream(),
        };
        let explicit = replace_receiver(expression, &receiver);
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
    Ok(quote! { #item impl #proxy { #(#methods)* } })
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

fn replace_receiver(tokens: Tokens, receiver: &Ident) -> Tokens {
    tokens
        .into_iter()
        .map(|token| match token {
            TokenTree::Ident(ident) if ident == "self" => TokenTree::Ident(receiver.clone()),
            TokenTree::Group(group) => {
                let mut replacement = Group::new(
                    group.delimiter(),
                    replace_receiver(group.stream(), receiver),
                );
                replacement.set_span(group.span());
                TokenTree::Group(replacement)
            }
            token => token,
        })
        .collect()
}

#[proc_macro_derive(Validatable, attributes(validatable))]
pub fn validatable(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as syn::DeriveInput);
    derive_validatable(input)
        .unwrap_or_else(|err| err.to_compile_error())
        .into()
}

fn derive_validatable(input: syn::DeriveInput) -> syn::Result<Tokens> {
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
        impl #impl_generics ::linqr_rules::Validate<#row> for #name #ty_generics #clause {
            fn validate(self, policy: &::linqr_rules::Policy<#row>) -> Result<Self, ::linqr_rules::Rejected<Self>> {
                ::linqr_rules::RuleBatch::validate_batch(self, policy)
            }
        }
    })
}
