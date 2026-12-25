use super::*;

#[derive(Clone, Copy)]
enum RenameRule {
    Lower,
    Upper,
    Pascal,
    Camel,
    Snake,
    ScreamingSnake,
    Kebab,
    ScreamingKebab,
}

impl RenameRule {
    fn parse(lit: &syn::LitStr) -> Result<Self> {
        match lit.value().as_str() {
            "lowercase" => Ok(Self::Lower),
            "UPPERCASE" => Ok(Self::Upper),
            "PascalCase" => Ok(Self::Pascal),
            "camelCase" => Ok(Self::Camel),
            "snake_case" => Ok(Self::Snake),
            "SCREAMING_SNAKE_CASE" => Ok(Self::ScreamingSnake),
            "kebab-case" => Ok(Self::Kebab),
            "SCREAMING-KEBAB-CASE" => Ok(Self::ScreamingKebab),
            _ => Err(Error::new(
                lit.span(),
                "unknown #[linqr(rename_all = \"...\")] rule (expected one of \"lowercase\", \"UPPERCASE\", \"PascalCase\", \"camelCase\", \"snake_case\", \"SCREAMING_SNAKE_CASE\", \"kebab-case\", or \"SCREAMING-KEBAB-CASE\")",
            )),
        }
    }

    /// Matches `serde`'s `RenameRule::apply_to_variant` so enums deriving both `serde` and
    /// `Queryable` with the same `rename_all` produce identical symbol names.
    fn apply(self, variant: &str) -> String {
        match self {
            Self::Pascal => variant.to_owned(),
            Self::Lower => variant.to_ascii_lowercase(),
            Self::Upper => variant.to_ascii_uppercase(),
            Self::Camel => {
                let mut chars = variant.chars();
                match chars.next() {
                    Some(first) => first.to_ascii_lowercase().to_string() + chars.as_str(),
                    None => String::new(),
                }
            }
            Self::Snake => to_delimited_case(variant, '_', false),
            Self::ScreamingSnake => to_delimited_case(variant, '_', true),
            Self::Kebab => to_delimited_case(variant, '-', false),
            Self::ScreamingKebab => to_delimited_case(variant, '-', true),
        }
    }
}

fn to_delimited_case(variant: &str, sep: char, upper: bool) -> String {
    let mut out = String::with_capacity(variant.len() + 4);
    for (i, ch) in variant.char_indices() {
        if i > 0 && ch.is_uppercase() {
            out.push(sep);
        }
        out.push(if upper {
            ch.to_ascii_uppercase()
        } else {
            ch.to_ascii_lowercase()
        });
    }
    out
}

pub fn queryable_enum(input: &DeriveInput) -> Result<Ts> {
    let Data::Enum(data) = &input.data else {
        return Err(Error::new(
            input.span(),
            "Queryable can only be derived for a struct with named fields or a unit enum",
        ));
    };
    if data.variants.is_empty() {
        return Err(Error::new(
            input.span(),
            "Queryable: an enum needs at least one variant",
        ));
    }
    let mut rename_all: Option<RenameRule> = None;
    for a in input.attrs.iter().filter(|a| a.path().is_ident("linqr")) {
        a.parse_nested_meta(|m| {
            if m.path.is_ident("rename_all") {
                if rename_all.is_some() {
                    return Err(m.error("duplicate `rename_all` option in #[linqr(..)]"));
                }
                let lit = m.value()?.parse::<syn::LitStr>()?;
                rename_all = Some(RenameRule::parse(&lit)?);
                Ok(())
            } else {
                Err(m.error("unknown #[linqr(..)] enum option (expected `rename_all = \"...\"`)"))
            }
        })?;
    }
    for v in &data.variants {
        if !matches!(v.fields, Fields::Unit) {
            return Err(Error::new(
                v.span(),
                "Queryable: an enum may have unit variants only",
            ));
        }
    }
    let name = &input.ident;
    let root = quote! { ::linqr };
    let idents: Vec<_> = data.variants.iter().map(|v| &v.ident).collect();
    let mut names: Vec<String> = Vec::with_capacity(idents.len());
    let mut seen: Vec<(String, &syn::Ident)> = Vec::with_capacity(idents.len());
    for v in &data.variants {
        let mut explicit_rename: Option<syn::LitStr> = None;
        for a in v.attrs.iter().filter(|a| a.path().is_ident("linqr")) {
            a.parse_nested_meta(|m| {
                if m.path.is_ident("rename") {
                    if explicit_rename.is_some() {
                        return Err(m.error("duplicate `rename` option in #[linqr(..)]"));
                    }
                    let lit = m.value()?.parse::<syn::LitStr>()?;
                    if lit.value().is_empty() {
                        return Err(Error::new(
                            lit.span(),
                            "Queryable: #[linqr(rename = \"...\")] must not be empty",
                        ));
                    }
                    explicit_rename = Some(lit);
                    Ok(())
                } else {
                    Err(m.error(
                        "unknown #[linqr(..)] enum variant option (expected `rename = \"...\"`)",
                    ))
                }
            })?;
        }
        let symbol = match explicit_rename {
            Some(lit) => lit.value(),
            None => {
                let raw = v.ident.to_string();
                let base = raw.strip_prefix("r#").unwrap_or(&raw);
                match rename_all {
                    Some(rule) => rule.apply(base),
                    None => base.to_owned(),
                }
            }
        };
        if let Some((_, prev)) = seen.iter().find(|(existing, _)| *existing == symbol) {
            return Err(Error::new(
                v.span(),
                format!(
                    "Queryable: duplicate enum symbol name `{symbol}` (collides with variant `{prev}`)"
                ),
            ));
        }
        seen.push((symbol.clone(), &v.ident));
        names.push(symbol);
    }
    let indexes: Vec<usize> = (0..idents.len()).collect();

    Ok(quote! {
        impl #root::collections::VecElement for #name {
            type Row = Self;
            type Borrowed<'a> = &'a Self;
            fn row(&self) -> &Self { self }
            fn as_rows(items: &[Self]) -> Option<#root::collections::prepared::Rows<'_, Self>> {
                Some(#root::collections::prepared::Rows::Values(items))
            }
        }

        const _: () = ::core::assert!(
            <#name as #root::entity::QueryableEnum>::VARIANTS.len() <= ::core::primitive::u16::MAX as usize,
            "Queryable: enum exceeds 65,535 variants"
        );

        impl #root::entity::QueryableEnum for #name {
            const VARIANTS: &'static [&'static str] = &[#(#names),*];
            const ALL: &'static [Self] = &[#(#name::#idents),*];
            fn index(&self) -> usize {
                match self { #(#name::#idents => #indexes,)* }
            }
            fn from_index(i: usize) -> Self {
                match i {
                    #(#indexes => #name::#idents,)*
                    _ => panic!("enum variant index {i} is out of range"),
                }
            }
        }

        impl #root::capture::RuleOutput for #name {
            type Proxy = #root::capture::Val<#name>;
            fn from_expr(id: #root::ir::ExprId) -> Self::Proxy {
                #root::capture::Val::new(id)
            }
        }

        impl ::core::cmp::PartialEq<#root::capture::Val<#name>> for #name {
            fn eq(&self, other: &#root::capture::Val<#name>) -> bool {
                other == self
            }
        }

        impl ::core::cmp::PartialOrd<#root::capture::Val<#name>> for #name {
            fn partial_cmp(&self, other: &#root::capture::Val<#name>) -> ::core::option::Option<::core::cmp::Ordering> {
                other.partial_cmp(self).map(::core::cmp::Ordering::reverse)
            }
        }

        impl #root::capture::IntoScalar for #name {
            fn into_scalar(self) -> #root::ir::Scalar {
                #root::entity::ColumnType::to_scalar(&self)
            }
        }

        impl #root::group::Measure for #name {
            type Base = Self;
        }

        impl #root::entity::ColumnType for #name {
            const SCAN_READ: ::core::option::Option<#root::collections::prepared::NativeRead<Self>> =
                ::core::option::Option::Some(#root::collections::prepared::NativeRead::Enum(|v| {
                    #root::entity::QueryableEnum::index(v) as u16
                }));
            const VALIDATES: bool = false;
            const COL: #root::entity::ColType = #root::entity::ColType::Sym;
            const DOMAIN: #root::entity::ScalarDomain =
                #root::entity::ScalarDomain::Enum(<Self as #root::entity::QueryableEnum>::VARIANTS);
            const VARIANTS: ::core::option::Option<&'static [&'static str]> =
                ::core::option::Option::Some(<Self as #root::entity::QueryableEnum>::VARIANTS);
            fn to_scalar(&self) -> #root::ir::Scalar {
                #root::ir::Scalar::Sym(#root::entity::QueryableEnum::to_sym(self))
            }
            fn try_from_scalar(
                s: #root::ir::Scalar,
            ) -> ::core::result::Result<Self, #root::entity::DecodeError> {
                match s {
                    #root::ir::Scalar::Sym(v)
                        if ::core::ptr::eq(
                            v.variants,
                            <Self as #root::entity::QueryableEnum>::VARIANTS,
                        ) || v.variants == <Self as #root::entity::QueryableEnum>::VARIANTS =>
                    {
                        <Self as #root::entity::QueryableEnum>::try_from_index(v.ord as usize)
                    }
                    #root::ir::Scalar::Sym(_) => ::core::result::Result::Err(
                        #root::entity::DecodeError::new("enum scalar belongs to a different enum"),
                    ),
                    other => ::core::result::Result::Err(#root::entity::DecodeError::new(
                        ::std::format!("expected an enum value, got {:?}", other.kind()),
                    )),
                }
            }
            fn dup(&self) -> Self {
                <Self as #root::entity::QueryableEnum>::from_index(#root::entity::QueryableEnum::index(self))
            }
        }

        // Enum comparisons use column declaration order.
        impl #root::expression::OrdSem for #name {}

        impl #root::entity::ArrayElem for #name {
            const ELEM_COL: #root::entity::ArrayElemType = #root::entity::ArrayElemType::Sym;
        }

        impl #root::expression::Argument for #name {
            fn placeholder() -> #root::ir::Scalar {
                <#name as #root::entity::ColumnType>::to_scalar(
                    &<#name as #root::entity::QueryableEnum>::ALL[0],
                )
            }
        }
    })
}
