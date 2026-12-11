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

struct FieldAttrs {
    val: bool,
    key: bool,
    notes: Vec<Ts>,
}

/// `note("owner", "key", "value")`: carried into the schema untouched. Written by an adapter's
/// own attribute, not by hand.
fn parse_note(m: &syn::meta::ParseNestedMeta) -> Result<Ts> {
    let content;
    syn::parenthesized!(content in m.input);
    let parts = content.parse_terminated(<syn::LitStr as syn::parse::Parse>::parse, syn::Token![,])?;
    let [owner, key, value] = parts.iter().collect::<Vec<_>>()[..] else {
        return Err(m.error("a note is `note(\"owner\", \"key\", \"value\")`"));
    };
    Ok(quote! { ::linqr::entity::Note { owner: #owner, key: #key, value: #value } })
}

fn field_attrs(attrs: &[syn::Attribute]) -> Result<FieldAttrs> {
    let mut out = FieldAttrs { val: false, key: false, notes: Vec::new() };
    for a in attrs.iter().filter(|a| a.path().is_ident("linqr")) {
        a.parse_nested_meta(|m| {
            if m.path.is_ident("val") {
                out.val = true;
                Ok(())
            } else if m.path.is_ident("key") {
                out.key = true;
                Ok(())
            } else if m.path.is_ident("note") {
                out.notes.push(parse_note(&m)?);
                Ok(())
            } else {
                Err(m.error("unknown #[linqr(..)] field option (expected `val` or `key`)"))
            }
        })?;
    }
    Ok(out)
}

fn named_fields(input: &DeriveInput, what: &str) -> Result<syn::punctuated::Punctuated<syn::Field, syn::token::Comma>> {
    let err = || Error::new(input.span(), format!("{what} can only be derived for a struct with named fields"));
    let Data::Struct(data) = &input.data else { return Err(err()) };
    let Fields::Named(named) = &data.fields else { return Err(err()) };
    if !input.generics.params.is_empty() {
        return Err(Error::new(input.generics.span(), format!("{what} does not support generic structs")));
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

    let mut key: Option<Ts> = None;
    let mut id_field: Option<Ts> = None;

    let mut proxy_fields = Vec::new();
    let mut accessors = Vec::new();
    let mut field_consts = Vec::new();
    let mut columns = Vec::new();
    let mut dims = Vec::new();
    let mut dim_states = Vec::new();
    let mut make_proxy = Vec::new();
    let mut inert_proxy = Vec::new();
    let mut to_scalar = Vec::new();
    let mut scan_fields = Vec::new();
    let mut direct_fields = Vec::new();
    let mut integer_fields = Vec::new();
    let mut visit_columns = Vec::new();
    let mut from_row = Vec::new();
    let mut duplicate = Vec::new();

    // Leaf-column and native-dimension offsets of the current field, as constant expressions:
    // a nested struct contributes `<Nested as Queryable>::LEAVES` / `::DIMS`, known only to rustc.
    let mut leaf_off = quote! { 0usize };
    let mut dim_off = quote! { 0usize };
    let mut nested_visit_leaves = Vec::new();

    // Projection fields are columns by contract, including custom `ColumnType`-only types.
    // A wide boolean DTO can always use explicit expressions without a combinatorial probe.
    let wide_bool_projection = projection && named.iter()
        .filter(|f| last_ident(&f.ty).as_deref() == Some("bool")).count() > 6;
    for f in named.iter() {
        let fname = f.ident.as_ref().unwrap();
        let fty = &f.ty;
        let fvis = &f.vis;
        let attrs = field_attrs(&f.attrs)?;
        let col = fname.to_string();
        let (lo, d) = (leaf_off.clone(), dim_off.clone());
        let force_val = attrs.val
            || (projection && (wide_bool_projection || last_ident(fty).as_deref() != Some("bool")));
        let fld = quote! { <#fty as #root::entity::Field> };

        if attrs.key {
            if key.is_some() {
                return Err(Error::new(f.span(), "Queryable: more than one #[linqr(key)] field"));
            }
            key = Some(lo.clone());
        }
        if fname == "id" {
            id_field = Some(lo.clone());
        }
        from_row.push(quote! { #fname: <#fty as #root::entity::FromRow>::try_from_row(__it)?, });

        let konst = format_ident!("F_{}", col.to_uppercase());
        field_consts.push(quote! { pub const #konst: #root::ir::FieldId = #root::ir::FieldId((#lo) as u16); });

        if !force_val {
            let n = quote! { #fld::LEAVES };
            let nav = format_ident!("__{}", fname);
            direct_fields.push(quote! {
                [stringify!(#fname), rest @ ..] => #fld::direct_field(rest)
                    .map(|id| #root::ir::FieldId((#lo) as u16 + id.0)),
            });
            integer_fields.push(quote! {
                [stringify!(#fname), rest @ ..] => #fld::direct_integer_field(rest)
                    .map(|id| #root::ir::FieldId((#lo) as u16 + id.0)),
            });
            proxy_fields.push(quote! { #fvis #fname: #fld::Proxy, });
            accessors.push(quote! {
                pub fn #fname(self, a: &mut #root::ir::PlanArena) -> #fld::Leaf {
                    #fld::leaf_at(a, self.__base + (#lo) as u16)
                }
                #[doc(hidden)]
                pub fn #nav(self) -> #fld::Fields {
                    #fld::fields_at(self.__base + (#lo) as u16)
                }
            });
            columns.push(quote! { #fld::push_columns(prefix, #col, out); });
            if !attrs.notes.is_empty() {
                let field_notes = &attrs.notes;
                columns.push(quote! {
                    const _: () = ::core::assert!(#fld::LEAVES == 1, "an adapter's field option applies to a single column, not to a nested struct");
                    out.last_mut().unwrap().notes = &[#(#field_notes),*];
                });
            }
            dims.push(quote! { #fld::push_static_dims(field_base + (#lo) as u16, out); });
            dim_states.push(quote! { #fld::STATES });
            make_proxy.push(quote! {
                #fname: #fld::make_proxy_at(arena, picks, field_base + (#lo) as u16, dim_base + (#d)),
            });
            inert_proxy.push(quote! { #fname: #fld::inert_proxy(), });
            to_scalar.push(quote! {
                if __i >= (#lo) && __i < (#lo) + #n {
                    return #root::entity::Field::scalar_at(&self.#fname, __i - (#lo));
                }
            });
            scan_fields.push(quote! {
                if (field.0 as usize) >= (#lo) && (field.0 as usize) < (#lo) + #n {
                    return #fld::scan_leaf::<Self, { (#lo) as u16 }>((field.0 as usize) - (#lo));
                }
            });
            visit_columns.push(quote! {
                if (field.0 as usize) >= (#lo) && (field.0 as usize) < (#lo) + #n {
                    return #fld::visit_leaf::<Self, V>(
                        (field.0 as usize) - (#lo),
                        (#lo) as u16,
                        visitor,
                        |row: &Self| &row.#fname,
                    );
                }
            });
            nested_visit_leaves.push(quote! {
                if offset >= (#lo) && offset < (#lo) + #n {
                    return #fld::visit_leaf::<Root, V>(
                        offset - (#lo),
                        base + (#lo) as u16,
                        visitor,
                        |root: &Root| &read(root).#fname,
                    );
                }
            });
            duplicate.push(quote! { #fname: #root::entity::Field::duplicate(&self.#fname), });
            leaf_off = quote! { #lo + #n };
            dim_off = quote! { #d + #fld::DIMS };
            continue;
        }

        // Forced `Val<T>` column (`#[linqr(val)]` or non-bool projection field).
        direct_fields.push(quote! { [stringify!(#fname)] => Some(#root::ir::FieldId((#lo) as u16)), });
        integer_fields.push(quote! {
            [stringify!(#fname)] if #root::entity::is_primitive_integer::<#fty>() =>
                Some(#root::ir::FieldId((#lo) as u16)),
        });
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
            if field.0 as usize == (#lo) { return visitor.column(|row: &Self| &row.#fname); }
        });
        nested_visit_leaves.push(quote! {
            if offset == (#lo) { return visitor.column(|root: &Root| &read(root).#fname); }
        });
        proxy_fields.push(quote! { #fvis #fname: #root::capture::Val<#fty>, });
        make_proxy.push(quote! {
            #fname: #root::capture::Val::new(arena.intern(#root::ir::ExprNode::Field(#fid))),
        });
        inert_proxy.push(quote! { #fname: #root::capture::Val::new(#root::entity::INERT_EXPR), });
        leaf_off = quote! { #lo + 1usize };
    }

    // A struct without a key is a value struct (usable nested, or as a keyless root).
    let key = match key.or(id_field) {
        Some(off) => quote! { ::core::option::Option::Some(#root::ir::FieldId((#off) as u16)) },
        None => quote! { ::core::option::Option::None },
    };
    let concolic_impl = quote! {
        impl #root::entity::ConcolicBudgetCheck for #name {
            type Tag = #root::entity::WithinBudget<
                { <#name as #q>::STATIC_STATES <= #root::ir::MAX_STATIC_BRANCH_STATES },
            >;
        }
    };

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
            fn direct_integer_field(path: &[&str]) -> Option<#root::ir::FieldId> {
                match path { #(#integer_fields)* _ => None }
            }
            fn fields_at(base: u16) -> #fields_ty { #fields_ty { __base: base } }
            fn with_ctx<R>(&self, f: impl FnOnce(&#root::entity::ProxyCtx) -> R) -> R { f(&self.__linqr) }
        }

        impl #root::entity::FromRow for #name {
            const WIDTH: usize = <#name as #q>::LEAVES;
            fn try_from_row(
                __it: &mut dyn ::core::iter::Iterator<Item = #root::ir::Scalar>,
            ) -> ::core::result::Result<Self, #root::entity::DecodeError> {
                ::core::result::Result::Ok(Self { #(#from_row)* })
            }
            fn from_row(__it: &mut dyn ::core::iter::Iterator<Item = #root::ir::Scalar>) -> Self {
                <Self as #root::entity::FromRow>::try_from_row(__it)
                    .unwrap_or_else(|e| panic!("{e}"))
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
            const DIMS: usize = #dim_off;
            const STATIC_STATES: usize = 1usize #(.saturating_mul(#dim_states))*;
            const KEY: ::core::option::Option<#root::ir::FieldId> = #key;

            fn push_columns(prefix: &[&'static str], out: &mut ::std::vec::Vec<#root::entity::ColumnDef>) {
                #(#columns)*
            }
            #[allow(unused_variables)]
            fn push_static_dims(field_base: u16, out: &mut ::std::vec::Vec<#root::entity::StaticDim>) {
                #(#dims)*
            }
            fn schema() -> &'static #root::entity::Schema {
                static S: ::std::sync::OnceLock<#root::entity::Schema> = ::std::sync::OnceLock::new();
                S.get_or_init(|| {
                    let mut columns = ::std::vec::Vec::new();
                    <#name as #q>::push_columns(&[], &mut columns);
                    #root::entity::Schema { entity: #entity, notes: &[#(#notes),*], columns, key: <#name as #q>::KEY }
                })
            }
            fn static_dims() -> &'static [#root::entity::StaticDim] {
                static D: ::std::sync::OnceLock<::std::vec::Vec<#root::entity::StaticDim>> = ::std::sync::OnceLock::new();
                D.get_or_init(|| {
                    let mut dims = ::std::vec::Vec::new();
                    <#name as #q>::push_static_dims(0, &mut dims);
                    dims
                })
            }

            #[allow(unused_variables)]
            fn make_proxy_at(
                arena: &mut #root::ir::PlanArena,
                picks: &[usize],
                field_base: u16,
                dim_base: usize,
            ) -> #proxy {
                #proxy { #(#make_proxy)* __linqr: #root::entity::ProxyCtx::with_field_base(field_base) }
            }
            fn inert_proxy(arena: #root::ir::PlanArena) -> #proxy {
                #proxy { #(#inert_proxy)* __linqr: #root::entity::ProxyCtx::new(arena) }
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

        // What a struct that holds this one as a field needs: its leaves are inlined there.
        impl #root::entity::Field for #name {
            type Proxy = #proxy;
            type Fields = #fields_ty;
            type Leaf = #root::entity::NotAColumn;
            fn direct_field(path: &[&str]) -> Option<#root::ir::FieldId> {
                <#proxy as #root::entity::QProxy>::direct_field(path)
            }
            fn direct_integer_field(path: &[&str]) -> Option<#root::ir::FieldId> {
                <#proxy as #root::entity::QProxy>::direct_integer_field(path)
            }
            const LEAVES: usize = <#name as #q>::LEAVES;
            const DIMS: usize = <#name as #q>::DIMS;
            const STATES: usize = <#name as #q>::STATIC_STATES;
            fn push_columns(prefix: &[&'static str], name: &'static str, out: &mut ::std::vec::Vec<#root::entity::ColumnDef>) {
                let mut __p = prefix.to_vec();
                __p.push(name);
                <#name as #q>::push_columns(&__p, out);
            }
            fn push_static_dims(field_base: u16, out: &mut ::std::vec::Vec<#root::entity::StaticDim>) {
                <#name as #q>::push_static_dims(field_base, out);
            }
            fn make_proxy_at(arena: &mut #root::ir::PlanArena, picks: &[usize], field_base: u16, dim_base: usize) -> #proxy {
                <#name as #q>::make_proxy_at(arena, picks, field_base, dim_base)
            }
            fn inert_proxy() -> #proxy {
                <#name as #q>::inert_proxy(#root::ir::PlanArena::default())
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
        #concolic_impl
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
        return Err(Error::new(Span::call_site(), "Projection needs at least one field"));
    }

    let row = struct_row(input, true)?;
    Ok(quote! {
        #row
        /// Generated by `#[derive(Projection)]`: build it in a `.select(..)` closure.
        #vis struct #proj<#(#params = #root::explicit::Ex<#tys>),*> {
            #(pub #names: #params,)*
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
            fn ids(&self) -> ::std::vec::Vec<#root::ir::ExprId> {
                ::std::vec![#(self.#names.id),*]
            }
        }
        impl<#(#params),*> #root::explicit::QRoot for #proj<#(#params),*> {
            type Out = Self;
            fn root(self, _: &mut #root::ir::PlanArena) -> Self { self }
        }

        // Group and whole-query aggregate shapes: `StageRollupProj { stage: g.key, deals: g.count(), .. }`.
        impl<#(#params: #root::group::PortableGroupShape<Out = #tys>),*> #root::group::SlotKind for #proj<#(#params),*> {
            type Kind = #root::group::PortableKind;
        }
        impl<#(#params: #root::group::PortableGroupShape<Out = #tys>),*> #root::group::PortableGroupShape for #proj<#(#params),*> {
            type Out = #name;
            fn push_slots(
                &self,
                intern_field: &mut dyn ::std::ops::FnMut(#root::ir::FieldId) -> #root::ir::ExprId,
                num_keys: usize,
                out: &mut ::std::vec::Vec<#root::ir::GroupSlot>,
            ) {
                #(#root::group::PortableGroupShape::push_slots(&self.#names, intern_field, num_keys, out);)*
            }
        }
        impl<#(#params: #root::group::SummaryShape<Out = #tys>),*> #root::group::SummaryShape for #proj<#(#params),*> {
            type Out = #name;
            fn push_ops(
                &self,
                intern_field: &mut dyn ::std::ops::FnMut(#root::ir::FieldId) -> #root::ir::ExprId,
                out: &mut ::std::vec::Vec<#root::ir::AggregateOp>,
            ) {
                #(#root::group::SummaryShape::push_ops(&self.#names, intern_field, out);)*
            }
        }
    })
}

pub fn queryable_enum(input: &DeriveInput) -> Result<Ts> {
    let Data::Enum(data) = &input.data else {
        return Err(Error::new(input.span(), "Queryable can only be derived for a struct with named fields or a unit enum"));
    };
    if data.variants.is_empty() {
        return Err(Error::new(input.span(), "Queryable: an enum needs at least one variant"));
    }
    for v in &data.variants {
        if !matches!(v.fields, Fields::Unit) {
            return Err(Error::new(v.span(), "Queryable: an enum may have unit variants only"));
        }
    }
    let name = &input.ident;
    let root = quote! { ::linqr };
    let idents: Vec<_> = data.variants.iter().map(|v| &v.ident).collect();
    let names: Vec<String> = idents.iter().map(|i| i.to_string()).collect();
    let indexes: Vec<usize> = (0..idents.len()).collect();
    let count = idents.len();

    Ok(quote! {
        impl #root::collections::VecElement for #name {
            type Row = Self;
            type Borrowed<'a> = &'a Self;
            fn row(&self) -> &Self { self }
        }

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

        // What a struct that holds this enum as a field needs: one column, one native dimension.
        impl #root::entity::Field for #name {
            type Proxy = Self;
            fn direct_field(path: &[&str]) -> Option<#root::ir::FieldId> {
                path.is_empty().then_some(#root::ir::FieldId(0))
            }
            type Fields = #root::entity::NotNested;
            type Leaf = #root::explicit::Ex<Self>;
            const LEAVES: usize = 1;
            const DIMS: usize = 1;
            const STATES: usize = #count;
            fn push_columns(prefix: &[&'static str], name: &'static str, out: &mut ::std::vec::Vec<#root::entity::ColumnDef>) {
                out.push(#root::entity::leaf_column::<Self>(prefix, name));
            }
            fn push_static_dims(field_base: u16, out: &mut ::std::vec::Vec<#root::entity::StaticDim>) {
                out.push(#root::entity::StaticDim::Enum(
                    #root::ir::FieldId(field_base),
                    <Self as #root::entity::QueryableEnum>::VARIANTS,
                ));
            }
            fn make_proxy_at(_: &mut #root::ir::PlanArena, picks: &[usize], _: u16, dim_base: usize) -> Self {
                <Self as #root::entity::QueryableEnum>::from_index(picks[dim_base])
            }
            fn inert_proxy() -> Self { <Self as #root::entity::QueryableEnum>::from_index(0) }
            fn fields_at(_: u16) -> #root::entity::NotNested { #root::entity::NotNested }
            fn leaf_at(a: &mut #root::ir::PlanArena, base: u16) -> #root::explicit::Ex<Self> {
                #root::explicit::Ex::new(a.intern(#root::ir::ExprNode::Field(#root::ir::FieldId(base))))
            }
            fn scalar_at(&self, _: usize) -> #root::ir::Scalar { #root::entity::ColumnType::to_scalar(self) }
            fn duplicate(&self) -> Self { #root::entity::ColumnType::dup(self) }
            fn scan_leaf<Root: #root::entity::Queryable, const BASE: u16>(
                offset: usize,
            ) -> ::core::option::Option<#root::collections::prepared::Field<Root>> {
                (offset == 0)
                    .then(|| #root::collections::prepared::scalar_field::<Root, Self, BASE>())
                    .flatten()
            }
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

        impl #root::capture::LinqField for #name {
            type Proxy = Self;
            const BRANCH_STATES: usize = #count;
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
            const COL: #root::entity::ColType = #root::entity::ColType::Sym;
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
            fn from_scalar(s: #root::ir::Scalar) -> Self {
                <Self as #root::entity::ColumnType>::try_from_scalar(s)
                    .unwrap_or_else(|e| panic!("{e}"))
            }
            fn dup(&self) -> Self {
                <Self as #root::entity::QueryableEnum>::from_index(#root::entity::QueryableEnum::index(self))
            }
        }

        // Usable inside `q!`: `p.tier == Tier::Vip`, `matches!(p.tier, ..)`, `match p.tier { .. }`.
        impl<'a> #root::explicit::Operand<#name> for #root::explicit::Cap<'a, #name> {
            fn into_ex(self, a: &mut #root::ir::PlanArena) -> #root::explicit::Ex<#name> {
                #root::explicit::Ex::new(a.bind_param(#root::entity::ColumnType::to_scalar(self.0)))
            }
        }
        impl #root::explicit::EqSem for #name {
            fn eq(
                a: &mut #root::ir::PlanArena,
                l: #root::explicit::Ex<Self>,
                r: #root::explicit::Ex<Self>,
            ) -> #root::ir::ExprId {
                a.intern(#root::ir::ExprNode::Cmp(#root::ir::CmpOp::Eq, l.id, r.id))
            }
        }
        // `p.priority >= Priority::High` inside `q!`: declaration order, as the enum's `Ord`.
        impl #root::explicit::OrdSem for #name {}
    })
}
