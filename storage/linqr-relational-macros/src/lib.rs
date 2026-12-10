//! `#[relational(..)]`: how a relational adapter should name an entity's table and columns.
//!
//! The attribute rewrites itself into notes on the entity's schema (`linqr::entity::Note`, owner
//! `"relational"`), which `linqr-relational` reads. The core carries the notes and gives them no
//! meaning.

use proc_macro::TokenStream;
use quote::quote;
use syn::spanned::Spanned;
use syn::{parse_macro_input, Error, ItemStruct, LitStr, Result};

/// On a struct, above `#[derive(Queryable)]`: `#[relational(table = "people")]`.
/// On a field of that struct: `#[relational(column = "full_name")]`.
/// `#[relational]` alone enables the field form without renaming the table.
#[proc_macro_attribute]
pub fn relational(args: TokenStream, item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as ItemStruct);
    expand(args.into(), item).unwrap_or_else(|e| e.to_compile_error()).into()
}

/// A name is spliced into SQL, so it is restricted to what needs no quoting.
fn identifier(lit: &LitStr) -> Result<String> {
    let name = lit.value();
    let mut chars = name.chars();
    let starts = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    if starts && chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Ok(name)
    } else {
        Err(Error::new(lit.span(), "a relational name is ASCII letters, digits and `_`, and does not start with a digit"))
    }
}

fn note(key: &str, value: &str) -> syn::Attribute {
    syn::parse_quote! { #[linqr(note("relational", #key, #value))] }
}

fn expand(args: proc_macro2::TokenStream, mut item: ItemStruct) -> Result<proc_macro2::TokenStream> {
    let derives_queryable = item.attrs.iter().any(|a| {
        let mut found = false;
        if a.path().is_ident("derive") {
            let _ = a.parse_nested_meta(|m| {
                found |= m.path.segments.last().is_some_and(|s| s.ident == "Queryable");
                Ok(())
            });
        }
        found
    });
    if !derives_queryable {
        return Err(Error::new(item.ident.span(), "#[relational] goes above `#[derive(Queryable)]` on the same struct"));
    }

    let mut table: Option<String> = None;
    let parser = syn::meta::parser(|m| {
        if m.path.is_ident("table") {
            table = Some(identifier(&m.value()?.parse::<LitStr>()?)?);
            Ok(())
        } else {
            Err(m.error("unknown #[relational(..)] struct option (expected `table = \"..\"`)"))
        }
    });
    syn::parse::Parser::parse2(parser, args)?;
    if let Some(table) = &table {
        item.attrs.push(note("table", table));
    }

    for field in item.fields.iter_mut() {
        let mut column: Option<String> = None;
        for a in field.attrs.iter().filter(|a| a.path().is_ident("relational")) {
            a.parse_nested_meta(|m| {
                if m.path.is_ident("column") {
                    column = Some(identifier(&m.value()?.parse::<LitStr>()?)?);
                    Ok(())
                } else {
                    Err(m.error("unknown #[relational(..)] field option (expected `column = \"..\"`)"))
                }
            })?;
        }
        field.attrs.retain(|a| !a.path().is_ident("relational"));
        if let Some(column) = &column {
            let span = field.span();
            let mut attr = note("column", column);
            attr.pound_token.span = span;
            field.attrs.push(attr);
        }
    }
    Ok(quote! { #item })
}
