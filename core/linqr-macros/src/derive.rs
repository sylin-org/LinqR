//! `#[derive(Queryable)]` (structs and unit enums) and `#[derive(Projection)]`.

use proc_macro2::{Span, TokenStream as Ts};
use quote::{format_ident, quote};
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Error, Fields, Result, Type};

fn last_ident(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(p) if p.qself.is_none() => p.path.segments.last().map(|s| s.ident.to_string()),
        _ => None,
    }
}

fn is_known_non_flag(ty: &Type) -> bool {
    let Type::Path(p) = ty else { return false };
    if p.qself.is_some() {
        return false;
    }
    let Some(seg) = p.path.segments.last() else {
        return false;
    };
    if matches!(seg.arguments, syn::PathArguments::AngleBracketed(_)) {
        return true;
    }
    matches!(
        seg.ident.to_string().as_str(),
        "u8" | "u16"
            | "u32"
            | "u64"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "f32"
            | "f64"
            | "char"
            | "String"
            | "Decimal"
            | "Date"
            | "Timestamp"
            | "Uuid"
            | "NaiveDate"
            | "DateTime"
            | "OffsetDateTime"
    )
}

struct FieldAttrs {
    val: bool,
    key: bool,
    skip: bool,
    default_expr: Option<syn::Expr>,
    notes: Vec<Ts>,
}

/// `note("owner", "key", "value")`: carried into the schema untouched. Written by an adapter's
/// own attribute, not by hand.
fn parse_note(m: &syn::meta::ParseNestedMeta) -> Result<Ts> {
    let content;
    syn::parenthesized!(content in m.input);
    let parts =
        content.parse_terminated(<syn::LitStr as syn::parse::Parse>::parse, syn::Token![,])?;
    let [owner, key, value] = parts.iter().collect::<Vec<_>>()[..] else {
        return Err(m.error("a note is `note(\"owner\", \"key\", \"value\")`"));
    };
    Ok(quote! { ::linqr::entity::Note { owner: #owner, key: #key, value: #value } })
}

fn field_attrs(attrs: &[syn::Attribute]) -> Result<FieldAttrs> {
    let mut out = FieldAttrs {
        val: false,
        key: false,
        skip: false,
        default_expr: None,
        notes: Vec::new(),
    };
    for a in attrs.iter().filter(|a| a.path().is_ident("linqr")) {
        a.parse_nested_meta(|m| {
            if m.path.is_ident("val") {
                out.val = true;
                Ok(())
            } else if m.path.is_ident("key") {
                out.key = true;
                Ok(())
            } else if m.path.is_ident("skip") {
                out.skip = true;
                Ok(())
            } else if m.path.is_ident("default") {
                let value = m.value()?;
                let lit: syn::LitStr = value.parse()?;
                let expr: syn::Expr = lit.parse().map_err(|e| {
                    Error::new(lit.span(), format!("invalid `#[linqr(default = \"...\")]` expression: {e}"))
                })?;
                out.default_expr = Some(expr);
                Ok(())
            } else if m.path.is_ident("note") {
                out.notes.push(parse_note(&m)?);
                Ok(())
            } else {
                Err(m.error("unknown #[linqr(..)] field option (expected `val`, `key`, `skip`, or `default = \"...\"`)"))
            }
        })?;
    }
    Ok(out)
}

fn named_fields(
    input: &DeriveInput,
    what: &str,
) -> Result<syn::punctuated::Punctuated<syn::Field, syn::token::Comma>> {
    let err = || {
        Error::new(
            input.span(),
            format!("{what} can only be derived for a struct with named fields"),
        )
    };
    let Data::Struct(data) = &input.data else {
        return Err(err());
    };
    let Fields::Named(named) = &data.fields else {
        return Err(err());
    };
    if !input.generics.params.is_empty() {
        return Err(Error::new(
            input.generics.span(),
            format!("{what} does not support generic structs"),
        ));
    }
    Ok(named.named.clone())
}

pub fn queryable(input: &DeriveInput) -> Result<Ts> {
    if matches!(input.data, Data::Enum(_)) {
        return queryable_enum(input);
    }
    struct_row(input, false)
}

fn struct_row(input: &DeriveInput, projection: bool) -> Result<Ts> {
    let named = named_fields(input, "Queryable")?;
    let name = &input.ident;
    let vis = &input.vis;
    let proxy = format_ident!("{name}Proxy");
    let fields_ty = format_ident!("{name}Fields");
    let opt_proxy = format_ident!("{name}OptProxy");
    let opt_fields = format_ident!("{name}OptFields");
    let opt_leaf = format_ident!("{name}OptLeaf");
    let root = quote! { ::linqr };
    let q = quote! { #root::entity::Queryable };

    let mut notes: Vec<Ts> = Vec::new();
    for a in input.attrs.iter().filter(|a| a.path().is_ident("linqr")) {
        a.parse_nested_meta(|m| {
            if m.path.is_ident("note") {
                notes.push(parse_note(&m)?);
                Ok(())
            } else {
                Err(m.error("Queryable: a struct takes no #[linqr(..)] option; where an entity is stored is decided by an adapter, through that adapter's own attribute"))
            }
        })?;
    }
    let entity = name.to_string();

    let mut explicit_keys: Vec<(Ts, &Type, &syn::Ident)> = Vec::new();
    let mut key_asserts: Vec<Ts> = Vec::new();
    let mut id_field: Option<(Ts, &Type, &syn::Ident)> = None;

    let mut proxy_fields = Vec::new();
    let mut accessors = Vec::new();
    let mut field_consts = Vec::new();
    let mut columns = Vec::new();
    let mut views = Vec::new();
    let mut make_proxy = Vec::new();
    let mut to_scalar = Vec::new();
    let mut scan_fields = Vec::new();
    let mut direct_fields = Vec::new();
    let mut visit_columns = Vec::new();
    let mut from_row = Vec::new();
    let mut duplicate = Vec::new();
    let mut opt_proxy_fields = Vec::new();
    let mut opt_make_proxy = Vec::new();
    let mut opt_accessors = Vec::new();
    let mut has_opt_method_collision = false;

    // Nested structs contribute a leaf count known only to rustc.
    // Compute offsets once in an O(F) const array instead of O(F^2) nested sums.
    let mut col_count: usize = 0;
    let mut prev_indices: Vec<usize> = Vec::with_capacity(named.len());
    let mut next_indices: Vec<usize> = Vec::with_capacity(named.len());
    let mut step_exprs: Vec<Ts> = Vec::with_capacity(named.len());
    let mut nested_visit_leaves = Vec::new();
    let mut witness_steps: Vec<Box<dyn FnOnce(Ts) -> Ts>> = Vec::new();

    // Projection fields are columns by contract, including custom `ColumnType`-only types.
    for f in &named {
        let fname = f.ident.as_ref().unwrap();
        let fty = &f.ty;
        let fvis = &f.vis;
        let attrs = field_attrs(&f.attrs)?;
        if attrs.default_expr.is_some() && !attrs.skip {
            return Err(Error::new(
                f.span(),
                "Queryable: `#[linqr(default = \"...\")]` requires `#[linqr(skip)]`",
            ));
        }
        if attrs.skip {
            if projection {
                return Err(Error::new(
                    f.span(),
                    "Projection: `#[linqr(skip)]` is not supported on projections",
                ));
            }
            if attrs.key || attrs.val || !attrs.notes.is_empty() {
                return Err(Error::new(
                    f.span(),
                    "Queryable: `#[linqr(skip)]` cannot be combined with `key`, `val`, or adapter options",
                ));
            }
            let init = match attrs.default_expr {
                Some(expr) => quote! { #expr },
                None => quote! { ::core::default::Default::default() },
            };
            from_row.push(quote! { #fname: #init, });
            duplicate.push(quote! { #fname: #init, });
            continue;
        }
        let idx = col_count;
        col_count += 1;
        let col = fname.to_string();
        let lo = quote! { #fields_ty::__OFFSETS[#idx] };
        let force_val = attrs.val || (projection && last_ident(fty).as_deref() != Some("bool"));
        let fld = quote! { <#fty as #root::entity::Field> };

        prev_indices.push(idx);
        next_indices.push(idx + 1);
        if force_val {
            step_exprs.push(quote! { 1usize });
        } else {
            step_exprs.push(quote! { #fld::LEAVES });
        }

        if attrs.key {
            if explicit_keys.len() >= 8 {
                return Err(Error::new(
                    f.span(),
                    "Queryable: at most 8 #[linqr(key)] fields are supported",
                ));
            }
            if !force_val {
                key_asserts.push(quote! {
                    ::core::assert!(
                        #fld::LEAVES == 1,
                        "Queryable: #[linqr(key)] must be a single-column field, not a nested struct"
                    );
                });
            }
            explicit_keys.push((lo.clone(), fty, fname));
        }
        if fname == "id" {
            id_field = Some((lo.clone(), fty, fname));
        }
        if !force_val {
            from_row.push(quote! { #fname: #fld::try_field_from_row(__it)?, });
        } else {
            from_row
                .push(quote! { #fname: <#fty as #root::entity::FromRow>::try_from_row(__it)?, });
        }

        let nav = format_ident!("__{}", fname);
        if !projection {
            if matches!(
                col.as_str(),
                "is_none" | "is_some" | "is_some_and" | "is_none_or"
            ) {
                has_opt_method_collision = true;
            }
            opt_proxy_fields.push(quote! { #fvis #fname: #fld::NullableProxy, });
            opt_make_proxy.push(quote! {
                #fname: #fld::make_nullable_proxy_at(probe, field_base + (#lo) as u16),
            });
            opt_accessors.push(quote! {
                pub fn #fname(self, a: &mut #root::ir::PlanArena) -> #fld::NullableLeaf {
                    #fld::nullable_leaf_at(a, self.__base + (#lo) as u16)
                }
                #[doc(hidden)]
                pub fn #nav(self) -> #fld::NullableFields {
                    #fld::nullable_fields_at(self.__base + (#lo) as u16)
                }
            });
        }

        let konst = format_ident!("F_{}", col.to_uppercase());
        field_consts.push(
            quote! { pub const #konst: #root::ir::FieldId = #root::ir::FieldId((#lo) as u16); },
        );

        if !force_val {
            let n = quote! { #fld::LEAVES };
            let leaves = quote! { ((#lo)..((#lo) + #n)) };
            direct_fields.push(quote! {
                [stringify!(#fname), rest @ ..] => #fld::direct_field(rest)
                    .map(|id| #root::ir::FieldId((#lo) as u16 + id.0)),
            });
            if is_known_non_flag(fty) {
                proxy_fields.push(quote! { #fvis #fname: #fld::Proxy, });
                make_proxy.push(quote! {
                    #fname: #fld::make_proxy_at(probe, field_base + (#lo) as u16),
                });
            } else {
                views.push((fname, fvis, fld.clone(), lo.clone()));
            }
            accessors.push(quote! {
                pub fn #fname(self, a: &mut #root::ir::PlanArena) -> #fld::Leaf {
                    #fld::leaf_at(a, self.__base + (#lo) as u16)
                }
                #[doc(hidden)]
                pub fn #nav(self) -> #fld::Fields {
                    #fld::fields_at(self.__base + (#lo) as u16)
                }
            });
            columns.push(quote! {
                const _: () = ::core::assert!(
                    #fld::VALID_FIELD,
                    "Option<Nested> requires the nested Queryable struct to contain at least one non-nullable column so None and Some(..) remain distinct"
                );
                #fld::push_columns(prefix, #col, out);
            });
            if !attrs.notes.is_empty() {
                let field_notes = &attrs.notes;
                columns.push(quote! {
                    const _: () = ::core::assert!(#fld::LEAVES == 1, "an adapter's field option applies to a single column, not to a nested struct");
                    out.last_mut().unwrap().notes = &[#(#field_notes),*];
                });
            }
            to_scalar.push(quote! {
                if #leaves.contains(&__i) {
                    return #root::entity::Field::scalar_at(&self.#fname, __i - (#lo));
                }
            });
            scan_fields.push(quote! {
                if #leaves.contains(&(field.0 as usize)) {
                    return #fld::scan_leaf::<Self, { (#lo) as u16 }>((field.0 as usize) - (#lo));
                }
            });
            visit_columns.push(quote! {
                if #leaves.contains(&(field.0 as usize)) {
                    let __read: fn(&Self) -> &#fty = |row: &Self| &row.#fname;
                    return #fld::visit_leaf::<Self, V>(
                        (field.0 as usize) - (#lo),
                        (#lo) as u16,
                        visitor,
                        __read,
                    );
                }
            });
            nested_visit_leaves.push(quote! {
                if #leaves.contains(&offset) {
                    return #fld::visit_leaf::<Root, V>(
                        offset - (#lo),
                        base + (#lo) as u16,
                        visitor,
                        |root: &Root| &read(root).#fname,
                    );
                }
            });
            duplicate.push(quote! { #fname: #root::entity::Field::duplicate(&self.#fname), });
            {
                let fld_c = fld.clone();
                let lo_c = lo.clone();
                witness_steps.push(Box::new(move |rest| {
                    quote! {
                        match #fld_c::FIRST_NON_NULL_LEAF {
                            ::core::option::Option::Some(__w) => ::core::option::Option::Some((#lo_c) + __w),
                            ::core::option::Option::None => #rest,
                        }
                    }
                }));
            }
            continue;
        }

        // Forced `Val<T>` column (`#[linqr(val)]` or non-bool projection field).
        direct_fields
            .push(quote! { [stringify!(#fname)] => Some(#root::ir::FieldId((#lo) as u16)), });
        duplicate.push(quote! { #fname: #root::entity::ColumnType::dup(&self.#fname), });
        let fid = quote! { #root::ir::FieldId(field_base + (#lo) as u16) };
        columns.push(quote! { out.push(#root::entity::leaf_column::<#fty>(prefix, #col)); });
        if !attrs.notes.is_empty() {
            let field_notes = &attrs.notes;
            columns.push(quote! { out.last_mut().unwrap().notes = &[#(#field_notes),*]; });
        }
        accessors.push(quote! {
            pub fn #fname(self, a: &mut #root::ir::PlanArena) -> #root::explicit::Ex<#fty> {
                #root::explicit::Ex::new(a.intern(#root::ir::ExprNode::Field(
                    #root::ir::FieldId(self.__base + (#lo) as u16),
                )))
            }
        });
        to_scalar.push(quote! {
            if __i == (#lo) { return #root::entity::ColumnType::to_scalar(&self.#fname); }
        });
        scan_fields.push(quote! {
            if field.0 as usize == (#lo) {
                return #root::collections::prepared::scalar_field::<Self, #fty, { (#lo) as u16 }>();
            }
        });
        visit_columns.push(quote! {
            if field.0 as usize == (#lo) {
                let __read: fn(&Self) -> &#fty = |row: &Self| &row.#fname;
                return visitor.column(__read);
            }
        });
        nested_visit_leaves.push(quote! {
            if offset == (#lo) { return visitor.column(|root: &Root| &read(root).#fname); }
        });
        proxy_fields.push(quote! { #fvis #fname: #root::capture::Val<#fty>, });
        make_proxy.push(quote! {
            #fname: #root::capture::Val::field(#fid),
        });
        {
            let fty_c = fty.clone();
            let lo_c = lo.clone();
            let root_c = root.clone();
            witness_steps.push(Box::new(move |rest| {
                quote! {
                    if <#fty_c as #root_c::entity::ColumnType>::NULLABLE {
                        #rest
                    } else {
                        ::core::option::Option::Some(#lo_c)
                    }
                }
            }));
        }
    }

    let offsets_len = col_count + 1;
    let leaf_off = quote! { #fields_ty::__OFFSETS[#col_count] };

    let mut first_non_null_leaf = quote! { ::core::option::Option::None };
    for step in witness_steps.into_iter().rev() {
        first_non_null_leaf = step(first_non_null_leaf);
    }

    // A struct without a key is a value struct (usable nested, or as a keyless root).
    let chosen_keys: Vec<(Ts, &Type, &syn::Ident)> = if !explicit_keys.is_empty() {
        explicit_keys
    } else if let Some(id) = id_field {
        vec![id]
    } else {
        Vec::new()
    };
    let key_fids: Vec<Ts> = chosen_keys
        .iter()
        .map(|(off, _, _)| quote! { #root::ir::FieldId((#off) as u16) })
        .collect();
    let key = quote! { &[#(#key_fids),*] };
    let has_key = (!projection && !chosen_keys.is_empty()).then(|| {
        let key_ty = if chosen_keys.len() == 1 {
            let kty = chosen_keys[0].1;
            quote! { #kty }
        } else {
            let ktys: Vec<&Type> = chosen_keys.iter().map(|(_, ty, _)| *ty).collect();
            quote! { (#(#ktys,)*) }
        };
        let fields = chosen_keys.iter().map(|(_, _, field)| {
            quote! { #root::entity::ColumnType::dup(&self.#field) }
        });
        quote! {
            impl #root::entity::HasKey for #name {
                type Key = #key_ty;
                const KEY_FIELDS: &'static [#root::ir::FieldId] = <#name as #q>::KEY;
                fn key(&self) -> Self::Key { (#(#fields),*) }
            }
        }
    });
    // Rust resolves `row.flag` by walking Deref to the first view containing that
    // field. A run of native flags is one lookup, refined at each step. A final
    // non-flag cancels the candidate. Rust resolves NATIVE_FLAG even for aliases.
    let mut layers = Vec::new();
    let mut tail = quote! {};
    let mut live = quote! {};
    for (i, (field, visibility, ty, offset)) in views.iter().enumerate().rev() {
        let view = format_ident!("__{name}Field{i}");
        let (parent, previous) = if i == 0 {
            (proxy.clone(), quote! { false })
        } else {
            let prev = &views[i - 1].2;
            (
                format_ident!("__{name}Field{}", i - 1),
                quote! { #prev::NATIVE_FLAG },
            )
        };
        layers.push(quote! {
            #[doc(hidden)]
            #vis struct #view {
                #visibility #field: #ty::Proxy,
                __flag: ::core::option::Option<#root::capture::Flag>,
                #tail
            }
            impl ::core::ops::Deref for #parent {
                type Target = #view;
                #[inline]
                fn deref(&self) -> &Self::Target {
                    if #previous || #ty::NATIVE_FLAG {
                        #root::capture::lookup_flag(#previous, self.__next.__flag);
                    }
                    &self.__next
                }
            }
        });
        tail = quote! { __next: #view, };
        live = quote! { __next: #view {
            #field: #ty::make_proxy_at(probe, field_base + (#offset) as u16),
            __flag: if #ty::NATIVE_FLAG { probe.flag(field_base + (#offset) as u16) } else { None },
            #live
        }, };
    }
    proxy_fields.push(tail);
    make_proxy.push(live);

    let prepare_fields = (!scan_fields.is_empty()).then(|| quote! {
        fn scan_field(field: #root::ir::FieldId) -> ::core::option::Option<#root::collections::prepared::Field<Self>> {
            type Slot = ::std::sync::OnceLock<::core::option::Option<#root::collections::prepared::Field<#name>>>;
            const EMPTY: Slot = Slot::new();
            static FIELDS: [Slot; <#name as #q>::LEAVES] = [EMPTY; <#name as #q>::LEAVES];
            *FIELDS.get(field.0 as usize)?.get_or_init(|| {
                #(#scan_fields)*
                ::core::option::Option::None
            })
        }
    });

    let field_nullable = if !projection {
        quote! {
            type NullableProxy = #opt_proxy;
            type NullableFields = #opt_fields;
            type NullableLeaf = #opt_leaf;
            #[allow(unused_variables)]
            fn make_nullable_proxy_at(
                probe: #root::capture::Probe,
                field_base: u16,
            ) -> #opt_proxy {
                <#name as #root::entity::OptionalField>::make_opt_proxy_at(probe, field_base)
            }
            fn nullable_fields_at(base: u16) -> #opt_fields {
                <#name as #root::entity::OptionalField>::opt_fields_at(base)
            }
            fn nullable_leaf_at(arena: &mut #root::ir::PlanArena, base: u16) -> #opt_leaf {
                <#name as #root::entity::OptionalField>::opt_leaf_at(arena, base)
            }
            fn try_field_from_row(
                __it: &mut dyn ::core::iter::Iterator<Item = #root::ir::Scalar>,
            ) -> ::core::result::Result<Self, #root::entity::DecodeError> {
                <#name as #root::entity::FromRow>::try_from_row(__it)
            }
        }
    } else {
        quote! {
            type NullableProxy = #root::entity::NotAColumn;
            type NullableFields = #root::entity::NotNested;
            type NullableLeaf = #root::entity::NotAColumn;
            fn make_nullable_proxy_at(
                _: #root::capture::Probe,
                _: u16,
            ) -> #root::entity::NotAColumn {
                #root::entity::NotAColumn
            }
            fn nullable_fields_at(_: u16) -> #root::entity::NotNested {
                #root::entity::NotNested
            }
            fn nullable_leaf_at(_: &mut #root::ir::PlanArena, _: u16) -> #root::entity::NotAColumn {
                #root::entity::NotAColumn
            }
            fn try_field_from_row(
                __it: &mut dyn ::core::iter::Iterator<Item = #root::ir::Scalar>,
            ) -> ::core::result::Result<Self, #root::entity::DecodeError> {
                <#name as #root::entity::FromRow>::try_from_row(__it)
            }
        }
    };

    let opt_proxy_methods = (!has_opt_method_collision).then(|| {
        quote! {
            #[allow(dead_code)]
            impl #opt_proxy {
                pub fn is_none(&self) -> bool {
                    #root::capture::opt_struct_is_none(
                        self,
                        <#name as #q>::LEAVES,
                        <#name as #root::entity::OptionalField>::WITNESS_LEAF,
                    )
                }
                pub fn is_some(&self) -> bool {
                    !self.is_none()
                }
                pub fn is_some_and(&self, f: impl Fn(&#proxy) -> bool) -> bool {
                    #root::capture::opt_struct_is_some_and::<#name>(
                        self,
                        <#name as #root::entity::OptionalField>::WITNESS_LEAF,
                        f,
                    )
                }
                pub fn is_none_or(&self, f: impl Fn(&#proxy) -> bool) -> bool {
                    #root::capture::opt_struct_is_none_or::<#name>(
                        self,
                        <#name as #root::entity::OptionalField>::WITNESS_LEAF,
                        f,
                    )
                }
                #[doc(hidden)]
                pub fn __linqr_q_is_none(&self) -> #root::explicit::Q<#root::explicit::Ex<bool>> {
                    #root::explicit::with_input(self, |__a, __base| {
                        #root::explicit::Q(#root::expression::opt_struct_is_none(
                            __a,
                            __base,
                            <#name as #q>::LEAVES,
                            <#name as #root::entity::OptionalField>::WITNESS_LEAF,
                        ))
                    })
                }
                #[doc(hidden)]
                pub fn __linqr_q_is_some(&self) -> #root::explicit::Q<#root::explicit::Ex<bool>> {
                    #root::explicit::with_input(self, |__a, __base| {
                        let n = #root::expression::opt_struct_is_none(
                            __a,
                            __base,
                            <#name as #q>::LEAVES,
                            <#name as #root::entity::OptionalField>::WITNESS_LEAF,
                        );
                        #root::explicit::Q(#root::expression::ops::not(__a, n))
                    })
                }
            }
        }
    });

    let opt_items = (!projection).then(|| quote! {
        /// Generated by `#[derive(Queryable)]`: the nullable proxy for `Option<Self>`.
        #vis struct #opt_proxy {
            #(#opt_proxy_fields)*
            #[doc(hidden)]
            pub __linqr: #root::entity::ProxyCtx,
        }

        #opt_proxy_methods

        impl #root::entity::QProxy for #opt_proxy {
            type Fields = #opt_fields;
            fn fields_at(base: u16) -> #opt_fields { #opt_fields { __base: base } }
            fn checked_base(&self) -> ::core::result::Result<u16, #root::ir::CaptureError> {
                self.__linqr.checked_base()
            }
        }

        /// Generated by `#[derive(Queryable)]`: typed nullable column accessors used by `q!`.
        #[derive(Clone, Copy)]
        #vis struct #opt_fields {
            #[doc(hidden)]
            pub __base: u16,
        }

        #[allow(dead_code)]
        impl #opt_fields {
            #(#opt_accessors)*
        }

        /// Generated by `#[derive(Queryable)]`: `Option<Self>` handle used by `q!`.
        #[derive(Clone, Copy)]
        #vis struct #opt_leaf {
            #[doc(hidden)]
            pub __base: u16,
        }

        #[allow(dead_code)]
        impl #opt_leaf {
            pub fn is_none(self, a: &mut #root::ir::PlanArena) -> #root::explicit::Ex<bool> {
                #root::expression::opt_struct_is_none(
                    a,
                    self.__base,
                    <#name as #q>::LEAVES,
                    <#name as #root::entity::OptionalField>::WITNESS_LEAF,
                )
            }
            pub fn is_some(self, a: &mut #root::ir::PlanArena) -> #root::explicit::Ex<bool> {
                let n = self.is_none(a);
                #root::expression::ops::not(a, n)
            }
            #[doc(hidden)]
            pub fn is_some_and<F>(self, a: &mut #root::ir::PlanArena, f: F) -> #root::explicit::Ex<bool>
            where
                F: FnOnce(&mut #root::ir::PlanArena, #fields_ty) -> #root::explicit::Ex<bool>,
            {
                let some = self.is_some(a);
                let cond = f(a, #fields_ty { __base: self.__base });
                #root::expression::ops::and(a, some, cond)
            }
            #[doc(hidden)]
            pub fn is_none_or<F>(self, a: &mut #root::ir::PlanArena, f: F) -> #root::explicit::Ex<bool>
            where
                F: FnOnce(&mut #root::ir::PlanArena, #fields_ty) -> #root::explicit::Ex<bool>,
            {
                let none = self.is_none(a);
                let cond = f(a, #fields_ty { __base: self.__base });
                #root::expression::ops::or(a, none, cond)
            }
        }

        impl #root::entity::OptionalField for #name {
            type OptProxy = #opt_proxy;
            type OptFields = #opt_fields;
            type OptLeaf = #opt_leaf;
            const LEAVES: usize = <#name as #q>::LEAVES;
            const WITNESS_LEAF: ::core::option::Option<usize> =
                <#name as #root::entity::Field>::FIRST_NON_NULL_LEAF;
            fn opt_direct_field(path: &[&str]) -> ::core::option::Option<#root::ir::FieldId> {
                <#proxy as #root::entity::QProxy>::direct_field(path)
            }
            fn push_opt_columns(
                prefix: &[&'static str],
                col_name: &'static str,
                out: &mut ::std::vec::Vec<#root::entity::ColumnDef>,
            ) {
                let start = out.len();
                <#name as #root::entity::Field>::push_columns(prefix, col_name, out);
                #root::entity::ColumnDef::optional_object(&mut out[start..], prefix.len() + 1);
            }
            #[allow(unused_variables)]
            fn make_opt_proxy_at(
                probe: #root::capture::Probe,
                field_base: u16,
            ) -> #opt_proxy {
                #opt_proxy {
                    #(#opt_make_proxy)*
                    __linqr: #root::entity::ProxyCtx::with_field_base(field_base),
                }
            }
            fn opt_fields_at(base: u16) -> #opt_fields {
                #opt_fields { __base: base }
            }
            fn opt_leaf_at(_: &mut #root::ir::PlanArena, base: u16) -> #opt_leaf {
                #opt_leaf { __base: base }
            }
            fn opt_scalar_at(val: &::core::option::Option<Self>, i: usize) -> #root::ir::Scalar {
                match val {
                    ::core::option::Option::Some(v) => <#name as #root::entity::Field>::scalar_at(v, i),
                    ::core::option::Option::None => #root::ir::Scalar::Null,
                }
            }
            fn opt_duplicate(val: &::core::option::Option<Self>) -> ::core::option::Option<Self> {
                val.as_ref().map(#q::duplicate)
            }
            fn opt_try_from_row(
                it: &mut dyn ::core::iter::Iterator<Item = #root::ir::Scalar>,
            ) -> ::core::result::Result<::core::option::Option<Self>, #root::entity::DecodeError> {
                let n = <#name as #q>::LEAVES;
                let buf: ::std::vec::Vec<#root::ir::Scalar> = it.take(n).collect();
                if buf.len() < n {
                    return ::core::result::Result::Err(
                        #root::entity::DecodeError::new("row is missing values"),
                    );
                }
                let witness_is_null = match <Self as #root::entity::OptionalField>::WITNESS_LEAF {
                    ::core::option::Option::Some(w) => buf[w] == #root::ir::Scalar::Null,
                    ::core::option::Option::None => true,
                };
                if witness_is_null && buf.iter().all(|s| *s == #root::ir::Scalar::Null) {
                    return ::core::result::Result::Ok(::core::option::Option::None);
                }
                <#name as #root::entity::FromRow>::try_from_row(&mut buf.into_iter())
                    .map(::core::option::Option::Some)
            }
        }
    });

    Ok(quote! {
        /// Generated by `#[derive(Queryable)]`: the value an unadorned query closure receives.
        #vis struct #proxy {
            #(#proxy_fields)*
            #[doc(hidden)]
            pub __linqr: #root::entity::ProxyCtx,
        }

        /// Generated by `#[derive(Queryable)]`: typed column accessors used by `q!`.
        #[derive(Clone, Copy)]
        #vis struct #fields_ty {
            #[doc(hidden)]
            pub __base: u16,
        }

        #[allow(dead_code)]
        impl #fields_ty {
            #[doc(hidden)]
            pub const __OFFSETS: [usize; #offsets_len] = {
                let mut __o = [0usize; #offsets_len];
                #(__o[#next_indices] = __o[#prev_indices] + #step_exprs;)*
                __o
            };
            #(#accessors)*
        }

        #[allow(dead_code)]
        impl #name {
            #(#field_consts)*
        }

        impl #root::entity::QProxy for #proxy {
            type Fields = #fields_ty;
            fn direct_field(path: &[&str]) -> Option<#root::ir::FieldId> {
                match path { #(#direct_fields)* _ => None }
            }
            fn fields_at(base: u16) -> #fields_ty { #fields_ty { __base: base } }
            fn checked_base(&self) -> ::core::result::Result<u16, #root::ir::CaptureError> {
                self.__linqr.checked_base()
            }
        }

        impl #root::entity::FromRow for #name {
            const WIDTH: usize = <#name as #q>::LEAVES;
            fn try_from_row(
                __it: &mut dyn ::core::iter::Iterator<Item = #root::ir::Scalar>,
            ) -> ::core::result::Result<Self, #root::entity::DecodeError> {
                ::core::result::Result::Ok(Self { #(#from_row)* })
            }
            fn from_entity(row: &dyn ::core::any::Any) -> ::core::option::Option<Self> {
                row.downcast_ref::<Self>().map(#q::duplicate)
            }
        }

        impl #root::collections::VecElement for #name {
            type Row = Self;
            type Borrowed<'a> = &'a Self;
            fn row(&self) -> &Self { self }
            fn as_rows(items: &[Self]) -> ::core::option::Option<#root::collections::prepared::Rows<'_, Self>> {
                ::core::option::Option::Some(#root::collections::prepared::Rows::Values(items))
            }
        }

        impl #q for #name {
            type Proxy = #proxy;
            const NAME: &'static str = #entity;
            const LEAVES: usize = #leaf_off;
            const KEY: &'static [#root::ir::FieldId] = #key;

            fn push_columns(prefix: &[&'static str], out: &mut ::std::vec::Vec<#root::entity::ColumnDef>) {
                #(#columns)*
            }
            fn schema() -> &'static #root::entity::Schema {
                static S: ::std::sync::OnceLock<#root::entity::Schema> = ::std::sync::OnceLock::new();
                S.get_or_init(|| {
                    let mut columns = ::std::vec::Vec::new();
                    <#name as #q>::push_columns(&[], &mut columns);
                    #root::entity::Schema { entity: #entity, notes: &[#(#notes),*], columns, key: <#name as #q>::KEY }
                })
            }
            #[allow(unused_variables)]
            fn make_proxy_at(
                probe: #root::capture::Probe,
                field_base: u16,
            ) -> #proxy {
                #proxy { #(#make_proxy)* __linqr: #root::entity::ProxyCtx::with_field_base(field_base) }
            }
            #[inline]
            fn field_scalar(&self, f: #root::ir::FieldId) -> #root::ir::Scalar {
                let __i = f.0 as usize;
                #(#to_scalar)*
                unreachable!("invalid FieldId({})", __i)
            }
            #prepare_fields
            #[inline]
            fn visit_column<V: #root::collections::prepared::ColumnVisitor<Self>>(field: #root::ir::FieldId, visitor: V) -> V::Out {
                #(#visit_columns)*
                visitor.indirect(field)
            }
            fn duplicate(&self) -> Self {
                Self { #(#duplicate)* }
            }
        }

        #has_key

        const _: () = {
            ::core::assert!(
                <#name as #q>::LEAVES <= ::core::primitive::u16::MAX as usize,
                "Queryable: entity exceeds 65,535 leaf columns"
            );
            #(#key_asserts)*
        };

        // What a struct that holds this one as a field needs: its leaves are inlined there.
        impl #root::entity::Field for #name {
            const FIRST_NON_NULL_LEAF: ::core::option::Option<usize> = #first_non_null_leaf;
            type Proxy = #proxy;
            type Fields = #fields_ty;
            type Leaf = #root::entity::NotAColumn;
            #field_nullable
            fn direct_field(path: &[&str]) -> Option<#root::ir::FieldId> {
                <#proxy as #root::entity::QProxy>::direct_field(path)
            }
            const LEAVES: usize = <#name as #q>::LEAVES;
            fn push_columns(prefix: &[&'static str], name: &'static str, out: &mut ::std::vec::Vec<#root::entity::ColumnDef>) {
                let mut __p = prefix.to_vec();
                __p.push(name);
                <#name as #q>::push_columns(&__p, out);
            }
            fn make_proxy_at(probe: #root::capture::Probe, field_base: u16) -> #proxy {
                <#name as #q>::make_proxy_at(probe, field_base)
            }
            fn fields_at(base: u16) -> #fields_ty { #fields_ty { __base: base } }
            fn leaf_at(_: &mut #root::ir::PlanArena, _: u16) -> #root::entity::NotAColumn { #root::entity::NotAColumn }
            fn scalar_at(&self, i: usize) -> #root::ir::Scalar {
                #q::field_scalar(self, #root::ir::FieldId(i as u16))
            }
            fn duplicate(&self) -> Self { #q::duplicate(self) }
            #[inline]
            fn visit_leaf<
                Root: #q,
                V: #root::collections::prepared::ColumnVisitor<Root>,
            >(
                offset: usize,
                base: u16,
                visitor: V,
                read: impl ::core::ops::Fn(&Root) -> &Self,
            ) -> V::Out {
                #(#nested_visit_leaves)*
                visitor.indirect(#root::ir::FieldId(base + offset as u16))
            }
        }
        #opt_items
        #(#layers)*
    })
}

/// `#[derive(Projection)]` on a plain struct `Name { a: A, b: B }` whose fields are column types.
/// Generates `NameProj<..>`, a struct with the same field names that a projection closure builds:
/// `.select(|p| NameProj { a: p.x, b: p.y - 1 })`, unadorned or inside `q!`, yields `Name` rows.
pub fn projection(input: &DeriveInput) -> Result<Ts> {
    let named = named_fields(input, "Projection")?;
    let name = &input.ident;
    let vis = &input.vis;
    let proj = format_ident!("{name}Proj");
    let root = quote! { ::linqr };
    let names: Vec<_> = named.iter().map(|f| f.ident.clone().unwrap()).collect();
    let tys: Vec<_> = named.iter().map(|f| f.ty.clone()).collect();
    let params: Vec<_> = (0..names.len()).map(|i| format_ident!("__P{i}")).collect();
    let n = names.len();
    if n == 0 {
        return Err(Error::new(
            Span::call_site(),
            "Projection needs at least one field",
        ));
    }

    let row = struct_row(input, true)?;
    Ok(quote! {
        #row
        /// Generated by `#[derive(Projection)]`: build it in a `.select(..)` closure.
        #vis struct #proj<#(#params = #root::explicit::Ex<#tys>),*> {
            #(pub #names: #params,)*
        }

        /// Build this projection in an unadorned closure using its struct name (`Summary(p.a, p.b)`).
        #[allow(non_snake_case, dead_code, clippy::too_many_arguments)]
        #vis fn #name<#(#params),*>(#(#names: #params),*) -> #proj<#(#params),*> {
            #proj { #(#names),* }
        }

        impl #root::explicit::ProjectionLiteral for #name {
            type Shape = #proj<#(#root::explicit::Ex<#tys>),*>;
        }
        impl<#(#params),*> #root::explicit::ProjectionLiteral for #proj<#(#params),*> {
            type Shape = Self;
        }

        // Unadorned closure: each field is a proxy field or expression of the declared type.
        impl<#(#params: #root::capture::Leaf<Out = #tys>),*> #root::query::SelectShape for #proj<#(#params),*> {
            type Out = #name;
            const ARITY: usize = #n;
            fn terms(&self) -> ::std::vec::Vec<#root::capture::LeafTerm> {
                ::std::vec![#(#root::capture::Leaf::term(&self.#names)),*]
            }
        }

        // `q!`: each field is a typed expression handle.
        impl #root::explicit::ExShape for #proj<#(#root::explicit::Ex<#tys>),*> {
            type Out = #name;
            fn ids(&self, arena: &mut #root::ir::PlanArena) -> ::std::vec::Vec<#root::ir::ExprId> {
                ::std::vec![#(self.#names.resolve(arena)),*]
            }
        }
        impl<#(#params),*> #root::explicit::QRoot for #proj<#(#params),*> {
            type Out = Self;
            fn root(self, _: &mut #root::ir::PlanArena) -> Self { self }
        }

        // Group and whole-query aggregate shapes: `StageRollupProj { stage: g.key(), deals: g.count(), .. }`.
        impl<#(#params: #root::group::SlotKind<Kind = #root::group::PortableKind>),*> #root::group::SlotKind for #proj<#(#params),*> {
            type Kind = #root::group::PortableKind;
            const INPUTS: usize = 0 #(+ #params::INPUTS)*;
            fn inputs(&mut self, owner: #root::capture::BuilderId, visit: &mut dyn ::std::ops::FnMut(&mut #root::ir::ExprId)) -> bool {
                true #(& #root::group::SlotKind::inputs(&mut self.#names, owner, visit))*
            }
        }
        impl<#(#params: #root::group::PortableGroupShape<Out = #tys>),*> #root::group::PortableGroupShape for #proj<#(#params),*> {
            type Out = #name;
            fn push_slots(&self, emit: &mut dyn ::std::ops::FnMut(#root::ir::GroupSlot)) {
                #(#root::group::PortableGroupShape::push_slots(&self.#names, emit);)*
            }
        }
    })
}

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
    })
}
