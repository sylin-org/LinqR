//! `#[relational(..)]` and `#[sql(..)]`: how a relational adapter names an entity's table and columns.
//!
//! Both attributes rewrite into schema notes (`linqr::entity::Note`, owner `"relational"`), which
//! `linqr_store::sql` reads while `linqr` core carries them opaquely without knowing storage names.

use proc_macro::TokenStream;
use quote::quote;
use syn::spanned::Spanned;
use syn::{Error, ItemStruct, LitStr, Result, parse_macro_input};

/// Overrides table and column names for SQL adapters (`#[relational(table = "people")]`,
/// `#[relational(column = "full_name")]`). Place above `#[derive(Queryable)]`.
#[proc_macro_attribute]
pub fn relational(args: TokenStream, item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as ItemStruct);
    expand(args.into(), item, "relational")
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

/// Hyper-terse synonym for [`relational`] (`#[sql(table = "people")]`, `#[sql(column = "full_name")]`).
/// Place above `#[derive(Queryable)]`.
#[proc_macro_attribute]
pub fn sql(args: TokenStream, item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as ItemStruct);
    expand(args.into(), item, "sql")
        .unwrap_or_else(|e| e.to_compile_error())
        .into()
}

fn identifier(lit: &LitStr) -> Result<String> {
    let name = lit.value();
    let mut chars = name.chars();
    let starts = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    if starts && chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Ok(name)
    } else {
        Err(Error::new(
            lit.span(),
            "a relational name is ASCII letters, digits and `_`, and does not start with a digit",
        ))
    }
}

fn note(key: &str, value: &str) -> syn::Attribute {
    syn::parse_quote! { #[linqr(note("relational", #key, #value))] }
}

fn is_field_attr(attr: &syn::Attribute) -> bool {
    attr.path().is_ident("relational") || attr.path().is_ident("sql")
}

fn expand(
    args: proc_macro2::TokenStream,
    mut item: ItemStruct,
    attr_name: &str,
) -> Result<proc_macro2::TokenStream> {
    let derives_queryable = item.attrs.iter().any(|a| {
        let mut found = false;
        if a.path().is_ident("derive") {
            let _ = a.parse_nested_meta(|m| {
                found |= m
                    .path
                    .segments
                    .last()
                    .is_some_and(|s| s.ident == "Queryable");
                Ok(())
            });
        }
        found
    });
    if !derives_queryable {
        return Err(Error::new(
            item.ident.span(),
            format!("#[{attr_name}] goes above `#[derive(Queryable)]` on the same struct"),
        ));
    }

    let mut table: Option<String> = None;
    let parser = syn::meta::parser(|m| {
        if m.path.is_ident("table") {
            if table.is_some() {
                return Err(m.error(format!("duplicate `table` option in #[{attr_name}(..)]")));
            }
            table = Some(identifier(&m.value()?.parse::<LitStr>()?)?);
            Ok(())
        } else {
            Err(m.error(format!(
                "unknown #[{attr_name}(..)] struct option (expected `table = \"..\"`)"
            )))
        }
    });
    syn::parse::Parser::parse2(parser, args)?;
    if let Some(table) = &table {
        item.attrs.push(note("table", table));
    }

    for field in item.fields.iter_mut() {
        let mut column: Option<String> = None;
        for a in field.attrs.iter().filter(|a| is_field_attr(a)) {
            a.parse_nested_meta(|m| {
                if m.path.is_ident("column") {
                    if column.is_some() {
                        return Err(
                            m.error(format!("duplicate `column` option in #[{attr_name}(..)]"))
                        );
                    }
                    column = Some(identifier(&m.value()?.parse::<LitStr>()?)?);
                    Ok(())
                } else {
                    Err(m.error(format!(
                        "unknown #[{attr_name}(..)] field option (expected `column = \"..\"`)"
                    )))
                }
            })?;
        }
        field.attrs.retain(|a| !is_field_attr(a));
        if let Some(column) = &column {
            let span = field.span();
            let mut attr = note("column", column);
            attr.pound_token.span = span;
            field.attrs.push(attr);
        }
    }
    Ok(quote! { #item })
}
