//! Resolve generated library paths without rewriting user expressions.
use proc_macro2::TokenStream;
use quote::quote;
use syn::parse::{ParseStream, Parser};
use syn::{DeriveInput, Meta, Path, Result, Token, parse_quote};

pub fn default_root() -> Path {
    parse_quote!(::linqr)
}

pub fn setting(input: ParseStream) -> Result<Path> {
    input.parse::<Token![crate]>()?;
    input.parse::<Token![=]>()?;
    if input.peek(syn::LitStr) {
        input
            .parse::<syn::LitStr>()?
            .parse_with(Path::parse_mod_style)
    } else {
        input.call(Path::parse_mod_style)
    }
}

pub fn rules_root(args: TokenStream) -> Result<Path> {
    if args.is_empty() {
        return Ok(default_root());
    }
    (|input: ParseStream| {
        let path = setting(input)?;
        input.parse::<Option<Token![,]>>()?;
        Ok(path)
    })
    .parse2(args)
}

// Consume only the shared option. Leave each derive's other options and
// their spans for the existing type-specific parsers.
pub fn derive_root(input: &mut DeriveInput) -> Result<Path> {
    let mut path = None;
    for attr in &mut input.attrs {
        if !attr.path().is_ident("linqr") {
            continue;
        }
        let mut changed = false;
        let options = attr.parse_args_with(|args: ParseStream| {
            let mut rest = Vec::new();
            while !args.is_empty() {
                if args.peek(Token![crate]) {
                    if path.is_some() {
                        return Err(args.error("duplicate `crate` option in #[linqr(..)]"));
                    }
                    path = Some(setting(args)?);
                    changed = true;
                } else {
                    rest.push(args.parse::<Meta>()?);
                }
                if !args.is_empty() {
                    args.parse::<Token![,]>()?;
                }
            }
            Ok(rest)
        })?;
        if changed && let Meta::List(list) = &mut attr.meta {
            list.tokens = quote!(#(#options),*);
        }
    }
    Ok(path.unwrap_or_else(default_root))
}
