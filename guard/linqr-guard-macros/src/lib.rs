//! Generate column access declarations for `linqr-guard`.

use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, Attribute, ItemStruct, LitStr};

#[proc_macro_attribute]
pub fn guard(args: TokenStream, item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as ItemStruct);
    expand(args.into(), item)
        .unwrap_or_else(|error| error.to_compile_error())
        .into()
}

fn notes(args: proc_macro2::TokenStream) -> syn::Result<Vec<Attribute>> {
    use syn::parse::Parser;
    if args.is_empty() {
        return Err(syn::Error::new_spanned(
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
            entries.push((key, value));
            Ok(())
        })
        .parse2(args.clone())?;
    }
    if !entries
        .iter()
        .any(|(key, value)| key == "class" && !value.value().is_empty())
    {
        return Err(syn::Error::new_spanned(
            args,
            "a guard field requires a nonempty class",
        ));
    }
    Ok(entries
        .into_iter()
        .map(|(key, value)| syn::parse_quote!(#[linqr(note("guard", #key, #value))]))
        .collect())
}

fn expand(
    args: proc_macro2::TokenStream,
    mut item: ItemStruct,
) -> syn::Result<proc_macro2::TokenStream> {
    if !args.is_empty() {
        return Err(syn::Error::new_spanned(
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
