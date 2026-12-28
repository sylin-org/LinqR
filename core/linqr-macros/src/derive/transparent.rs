use super::*;

fn last_type_ident(ty: &Type) -> Option<String> {
    let Type::Path(p) = ty else { return None };
    if p.qself.is_some() {
        return None;
    }
    p.path.segments.last().map(|s| s.ident.to_string())
}

fn is_known_numeric(ty: &Type) -> bool {
    matches!(
        last_type_ident(ty).as_deref(),
        Some(
            "i8" | "i16"
                | "i32"
                | "i64"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "usize"
                | "f32"
                | "f64"
                | "Decimal"
        )
    )
}

fn is_vec_u8(ty: &Type) -> bool {
    let Type::Path(p) = ty else { return false };
    let Some(seg) = p.path.segments.last() else {
        return false;
    };
    if seg.ident != "Vec" {
        return false;
    }
    let syn::PathArguments::AngleBracketed(args) = &seg.arguments else {
        return false;
    };
    args.args.len() == 1
        && matches!(
            args.args.first(),
            Some(syn::GenericArgument::Type(inner)) if last_type_ident(inner).as_deref() == Some("u8")
        )
}

fn is_known_unordered(ty: &Type) -> bool {
    match last_type_ident(ty).as_deref() {
        Some("Vector") => true,
        Some("Vec") => !is_vec_u8(ty),
        _ => false,
    }
}

fn is_known_non_array_elem(ty: &Type) -> bool {
    matches!(
        last_type_ident(ty).as_deref(),
        Some("u8" | "Option" | "Vec" | "Vector")
    )
}

pub(super) fn has_transparent_attr(attrs: &[syn::Attribute]) -> Result<bool> {
    let mut found = false;
    for a in attrs.iter().filter(|a| a.path().is_ident("linqr")) {
        a.parse_nested_meta(|m| {
            if m.path.is_ident("transparent") {
                if found {
                    return Err(m.error("duplicate `transparent` option in #[linqr(..)]"));
                }
                if !m.input.is_empty() && !m.input.peek(syn::Token![,]) {
                    return Err(m.error("`transparent` takes no arguments"));
                }
                found = true;
                Ok(())
            } else {
                if m.input.peek(syn::Token![=]) {
                    let _ = m.value()?.parse::<syn::Expr>()?;
                } else if m.input.peek(syn::token::Paren) {
                    let content;
                    syn::parenthesized!(content in m.input);
                    let _: Ts = content.parse()?;
                }
                Ok(())
            }
        })?;
    }
    Ok(found)
}

pub(super) fn transparent_struct(input: &DeriveInput) -> Result<Ts> {
    if !input.generics.params.is_empty() {
        return Err(Error::new(
            input.generics.span(),
            "Queryable does not support generic structs",
        ));
    }

    let Data::Struct(data) = &input.data else {
        return Err(Error::new(
            input.span(),
            "#[linqr(transparent)] can only be used on a single-field tuple struct",
        ));
    };

    let mut explicit_numeric = false;
    let mut explicit_unordered = false;
    for a in input.attrs.iter().filter(|a| a.path().is_ident("linqr")) {
        a.parse_nested_meta(|m| {
            if m.path.is_ident("transparent") {
                Ok(())
            } else if m.path.is_ident("numeric") {
                explicit_numeric = true;
                Ok(())
            } else if m.path.is_ident("unordered") {
                explicit_unordered = true;
                Ok(())
            } else {
                Err(m.error(
                    "unknown #[linqr(..)] option on transparent newtype (expected `transparent`, optional `numeric` or `unordered`)",
                ))
            }
        })?;
    }

    let Fields::Unnamed(unnamed) = &data.fields else {
        return Err(Error::new(
            data.fields.span(),
            "#[linqr(transparent)] requires a tuple struct with exactly one field, e.g. `struct TenantId(u64);`",
        ));
    };
    if unnamed.unnamed.len() != 1 {
        return Err(Error::new(
            unnamed.span(),
            "#[linqr(transparent)] requires a tuple struct with exactly one field",
        ));
    }

    let inner_field = unnamed.unnamed.first().unwrap();
    if let Some(bad_attr) = inner_field
        .attrs
        .iter()
        .find(|a| a.path().is_ident("linqr"))
    {
        return Err(Error::new(
            bad_attr.span(),
            "#[linqr(transparent)] inner field cannot carry #[linqr(..)] options",
        ));
    }

    let name = &input.ident;
    let inner = &inner_field.ty;
    let root = quote! { ::linqr };

    let is_ordered = !explicit_unordered && !is_known_unordered(inner);
    let is_numeric = explicit_numeric || is_known_numeric(inner);
    let is_array_elem = is_ordered && !is_known_non_array_elem(inner);

    let array_elem_impl = if is_array_elem {
        quote! {
            impl #root::entity::ArrayElem for #name {
                const ELEM_COL: #root::entity::ArrayElemType =
                    <#inner as #root::entity::ArrayElem>::ELEM_COL;
            }
        }
    } else {
        quote! {}
    };

    let ordered_impls = if is_ordered {
        quote! {
            #[diagnostic::do_not_recommend]
            impl #root::expression::OrdSem for #name {}

            impl ::core::cmp::PartialEq<#root::capture::Val<#name>> for #name {
                fn eq(&self, other: &#root::capture::Val<#name>) -> bool {
                    other == self
                }
                #[allow(clippy::partialeq_ne_impl)]
                fn ne(&self, other: &#root::capture::Val<#name>) -> bool {
                    other != self
                }
            }

            impl ::core::cmp::PartialOrd<#root::capture::Val<#name>> for #name {
                fn partial_cmp(
                    &self,
                    other: &#root::capture::Val<#name>,
                ) -> ::core::option::Option<::core::cmp::Ordering> {
                    other.partial_cmp(self).map(::core::cmp::Ordering::reverse)
                }
                fn lt(&self, other: &#root::capture::Val<#name>) -> bool {
                    other.gt(self)
                }
                fn le(&self, other: &#root::capture::Val<#name>) -> bool {
                    other.ge(self)
                }
                fn gt(&self, other: &#root::capture::Val<#name>) -> bool {
                    other.lt(self)
                }
                fn ge(&self, other: &#root::capture::Val<#name>) -> bool {
                    other.le(self)
                }
            }
        }
    } else {
        quote! {}
    };

    let numeric_impls = if is_numeric {
        quote! {
            impl #root::expression::NumSem for #name {}

            impl #root::group::Summable for #name {
                type Total = <#inner as #root::group::Summable>::Total;
            }

            impl ::core::ops::Add<#root::capture::Val<#name>> for #name {
                type Output = #root::capture::Val<#name>;
                fn add(self, rhs: #root::capture::Val<#name>) -> Self::Output {
                    #root::capture::literal_add(self, rhs)
                }
            }

            impl ::core::ops::Sub<#root::capture::Val<#name>> for #name {
                type Output = #root::capture::Val<#name>;
                fn sub(self, rhs: #root::capture::Val<#name>) -> Self::Output {
                    #root::capture::literal_sub(self, rhs)
                }
            }

            impl ::core::ops::Mul<#root::capture::Val<#name>> for #name {
                type Output = #root::capture::Val<#name>;
                fn mul(self, rhs: #root::capture::Val<#name>) -> Self::Output {
                    #root::capture::literal_mul(self, rhs)
                }
            }

            impl ::core::ops::Div<#root::capture::Val<#name>> for #name {
                type Output = #root::capture::Val<#name>;
                fn div(self, rhs: #root::capture::Val<#name>) -> Self::Output {
                    #root::capture::literal_div(self, rhs)
                }
            }
        }
    } else {
        quote! {}
    };

    Ok(quote! {
        impl #root::entity::ColumnType for #name {
            const VALIDATES: bool = <#inner as #root::entity::ColumnType>::VALIDATES;
            const COL: #root::entity::ColType = <#inner as #root::entity::ColumnType>::COL;
            const DOMAIN: #root::entity::ScalarDomain = <#inner as #root::entity::ColumnType>::DOMAIN;
            const ELEMENT_DOMAIN: ::core::option::Option<#root::entity::ScalarDomain> = <#inner as #root::entity::ColumnType>::ELEMENT_DOMAIN;
            const NULLABLE: bool = <#inner as #root::entity::ColumnType>::NULLABLE;
            const VARIANTS: ::core::option::Option<&'static [&'static str]> =
                <#inner as #root::entity::ColumnType>::VARIANTS;

            #[inline]
            fn to_scalar(&self) -> #root::ir::Scalar {
                <#inner as #root::entity::ColumnType>::to_scalar(&self.0)
            }

            #[inline]
            fn try_from_scalar(
                s: #root::ir::Scalar,
            ) -> ::core::result::Result<Self, #root::entity::DecodeError> {
                <#inner as #root::entity::ColumnType>::try_from_scalar(s).map(Self)
            }

            #[inline]
            fn dup(&self) -> Self {
                Self(<#inner as #root::entity::ColumnType>::dup(&self.0))
            }
        }

        impl #root::entity::Field for #name {
            const FIRST_NON_NULL_LEAF: ::core::option::Option<usize> =
                if <#inner as #root::entity::ColumnType>::NULLABLE {
                    ::core::option::Option::None
                } else {
                    ::core::option::Option::Some(0)
                };
            type Proxy = #root::capture::Val<Self>;
            fn direct_field(path: &[&str]) -> ::core::option::Option<#root::ir::FieldId> {
                path.is_empty().then_some(#root::ir::FieldId(0))
            }
            type Fields = #root::entity::NotNested;
            type Leaf = #root::explicit::Ex<Self>;
            type NullableProxy = #root::capture::Val<::core::option::Option<Self>>;
            type NullableFields = #root::entity::NotNested;
            type NullableLeaf = #root::explicit::Ex<::core::option::Option<Self>>;
            const LEAVES: usize = 1;
            fn push_columns(
                prefix: &[&'static str],
                name: &'static str,
                out: &mut ::std::vec::Vec<#root::entity::ColumnDef>,
            ) {
                out.push(#root::entity::leaf_column::<Self>(prefix, name));
            }
            fn make_proxy_at(
                _: #root::capture::Probe<'_>,
                field_base: u16,
            ) -> #root::capture::Val<Self> {
                #root::capture::Val::field(#root::ir::FieldId(field_base))
            }
            fn fields_at(_: u16) -> #root::entity::NotNested {
                #root::entity::NotNested
            }
            fn leaf_at(a: &mut #root::ir::PlanArena, base: u16) -> #root::explicit::Ex<Self> {
                #root::explicit::Ex::new(
                    a.intern(#root::ir::ExprNode::Field(#root::ir::FieldId(base))),
                )
            }
            fn make_nullable_proxy_at(
                _: #root::capture::Probe<'_>,
                field_base: u16,
            ) -> Self::NullableProxy {
                #root::capture::Val::field(#root::ir::FieldId(field_base))
            }
            fn nullable_fields_at(_: u16) -> Self::NullableFields {
                #root::entity::NotNested
            }
            fn nullable_leaf_at(
                a: &mut #root::ir::PlanArena,
                base: u16,
            ) -> Self::NullableLeaf {
                #root::explicit::Ex::new(
                    a.intern(#root::ir::ExprNode::Field(#root::ir::FieldId(base))),
                )
            }
            #[inline]
            fn scalar_at(&self, _: usize) -> #root::ir::Scalar {
                <#name as #root::entity::ColumnType>::to_scalar(self)
            }
            fn duplicate(&self) -> Self {
                <#name as #root::entity::ColumnType>::dup(self)
            }
            fn try_field_from_row(
                it: &mut dyn ::core::iter::Iterator<Item = #root::ir::Scalar>,
            ) -> ::core::result::Result<Self, #root::entity::DecodeError> {
                <Self as #root::entity::FromRow>::try_from_row(it)
            }
            #[inline]
            fn scan_leaf<Root: #root::entity::Queryable, const BASE: u16>(
                offset: usize,
            ) -> ::core::option::Option<#root::collections::prepared::Field<Root>> {
                (offset == 0)
                    .then(|| #root::collections::prepared::scalar_field::<Root, Self, BASE>())
                    .flatten()
            }
            #[inline]
            fn visit_leaf<
                Root: #root::entity::Queryable,
                V: #root::collections::prepared::ColumnVisitor<Root>,
            >(
                offset: usize,
                base: u16,
                visitor: V,
                read: impl ::core::ops::Fn(&Root) -> &Self,
            ) -> V::Out {
                if offset == 0 {
                    visitor.column(read)
                } else {
                    visitor.indirect(#root::ir::FieldId(base + offset as u16))
                }
            }
        }

        impl #root::entity::OptionalField for #name {
            type OptProxy = #root::capture::Val<::core::option::Option<Self>>;
            type OptFields = #root::entity::NotNested;
            type OptLeaf = #root::explicit::Ex<::core::option::Option<Self>>;
            const LEAVES: usize = 1;
            const WITNESS_LEAF: ::core::option::Option<usize> =
                if <#inner as #root::entity::ColumnType>::NULLABLE {
                    ::core::option::Option::None
                } else {
                    ::core::option::Option::Some(0)
                };
            fn opt_direct_field(path: &[&str]) -> ::core::option::Option<#root::ir::FieldId> {
                path.is_empty().then_some(#root::ir::FieldId(0))
            }
            fn push_opt_columns(
                prefix: &[&'static str],
                name: &'static str,
                out: &mut ::std::vec::Vec<#root::entity::ColumnDef>,
            ) {
                out.push(#root::entity::leaf_column::<::core::option::Option<Self>>(
                    prefix, name,
                ));
            }
            fn make_opt_proxy_at(
                _: #root::capture::Probe<'_>,
                field_base: u16,
            ) -> Self::OptProxy {
                #root::capture::Val::field(#root::ir::FieldId(field_base))
            }
            fn opt_fields_at(_: u16) -> #root::entity::NotNested {
                #root::entity::NotNested
            }
            fn opt_leaf_at(
                a: &mut #root::ir::PlanArena,
                base: u16,
            ) -> Self::OptLeaf {
                #root::explicit::Ex::new(
                    a.intern(#root::ir::ExprNode::Field(#root::ir::FieldId(base))),
                )
            }
            #[inline]
            fn opt_scalar_at(val: &::core::option::Option<Self>, _: usize) -> #root::ir::Scalar {
                match val {
                    ::core::option::Option::Some(v) => {
                        <#name as #root::entity::ColumnType>::to_scalar(v)
                    }
                    ::core::option::Option::None => #root::ir::Scalar::Null,
                }
            }
            fn opt_duplicate(val: &::core::option::Option<Self>) -> ::core::option::Option<Self> {
                val.as_ref().map(#root::entity::ColumnType::dup)
            }
            fn opt_try_from_row(
                it: &mut dyn ::core::iter::Iterator<Item = #root::ir::Scalar>,
            ) -> ::core::result::Result<::core::option::Option<Self>, #root::entity::DecodeError>
            {
                <::core::option::Option<Self> as #root::entity::FromRow>::try_from_row(it)
            }
            #[inline]
            fn opt_scan_leaf<Root: #root::entity::Queryable, const BASE: u16>(
                offset: usize,
            ) -> ::core::option::Option<#root::collections::prepared::Field<Root>> {
                (offset == 0)
                    .then(|| {
                        #root::collections::prepared::scalar_field::<
                            Root,
                            ::core::option::Option<Self>,
                            BASE,
                        >()
                    })
                    .flatten()
            }
            #[inline]
            fn opt_visit_leaf<
                Root: #root::entity::Queryable,
                V: #root::collections::prepared::ColumnVisitor<Root>,
            >(
                offset: usize,
                base: u16,
                visitor: V,
                read: impl ::core::ops::Fn(&Root) -> &::core::option::Option<Self>,
            ) -> V::Out {
                if offset == 0 {
                    visitor.column(read)
                } else {
                    visitor.indirect(#root::ir::FieldId(base + offset as u16))
                }
            }
        }

        impl #root::capture::RuleOutput for #name {
            type Proxy = #root::capture::Val<Self>;
            fn from_expr(id: #root::ir::ExprId) -> Self::Proxy {
                #root::capture::Val::new(id)
            }
        }

        impl #root::group::Measure for #name {
            type Base = Self;
        }

        impl #root::capture::IntoScalar for #name {
            fn into_scalar(self) -> #root::ir::Scalar {
                <#name as #root::entity::ColumnType>::to_scalar(&self)
            }
        }

        impl #root::collections::VecElement for #name {
            type Row = Self;
            type Borrowed<'a> = &'a Self;
            fn row(&self) -> &Self {
                self
            }
            fn as_rows(items: &[Self]) -> ::core::option::Option<#root::collections::prepared::Rows<'_, Self>> {
                ::core::option::Option::Some(#root::collections::prepared::Rows::Values(items))
            }
        }

        impl #root::expression::Argument for #name {
            fn placeholder() -> #root::ir::Scalar {
                <#inner as #root::expression::Argument>::placeholder()
            }
        }

        #ordered_impls
        #numeric_impls
        #array_elem_impl
    })
}
