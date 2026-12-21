//! `#[guard]` column classification and veiling annotations.

use proc_macro2::TokenStream as Tokens;
use quote::quote;
use syn::{Attribute, Error, ItemStruct, LitStr};

fn notes(args: Tokens) -> syn::Result<Vec<Attribute>> {
    use syn::parse::Parser;
    if args.is_empty() {
        return Err(Error::new_spanned(
            args,
            "a guard field requires a nonempty class",
        ));
    }
    let mut entries = Vec::new();
    if let Ok(class) = syn::parse2::<LitStr>(args.clone()) {
        entries.push(("class".to_owned(), class));
    } else {
        syn::meta::parser(|meta| {
            let key = meta
                .path
                .get_ident()
                .filter(|id| *id == "class" || *id == "veil")
                .ok_or_else(|| meta.error("expected guard class or veil"))?
                .to_string();
            if entries.iter().any(|(existing, _)| *existing == key) {
                return Err(meta.error("duplicate guard option"));
            }
            let value = meta.value()?.parse::<LitStr>()?;
            if key == "veil"
                && !matches!(value.value().as_str(), "redact" | "zero" | "last4" | "email")
            {
                return Err(Error::new(
                    value.span(),
                    "unknown guard veil mode (expected \"redact\", \"zero\", \"last4\", or \"email\")",
                ));
            }
            entries.push((key, value));
            Ok(())
        })
        .parse2(args.clone())?;
    }
    if !entries
        .iter()
        .any(|(key, value)| key == "class" && !value.value().is_empty())
    {
        return Err(Error::new_spanned(
            args,
            "a guard field requires a nonempty class",
        ));
    }
    Ok(entries
        .into_iter()
        .map(|(key, value)| syn::parse_quote!(#[linqr(note("guard", #key, #value))]))
        .collect())
}

pub fn expand_guard(args: Tokens, mut item: ItemStruct) -> syn::Result<Tokens> {
    if !args.is_empty() {
        return Err(Error::new_spanned(
            args,
            "put the classification on a field inside a #[guard] struct",
        ));
    }
    for field in &mut item.fields {
        let mut rewritten = Vec::new();
        for attr in std::mem::take(&mut field.attrs) {
            if attr.path().is_ident("guard") {
                rewritten.extend(notes(attr.meta.require_list()?.tokens.clone())?);
            } else {
                rewritten.push(attr);
            }
        }
        field.attrs = rewritten;
    }
    Ok(quote!(#item))
}
