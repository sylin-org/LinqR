//! `#[derive(Queryable)]` (structs and unit enums) and `#[derive(Projection)]`.

mod enum_derive;
mod projection;
mod struct_derive;
mod transparent;

use proc_macro2::{Span, TokenStream as Ts};
use quote::{format_ident, quote};
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Error, Fields, Result, Type};

use enum_derive::queryable_enum;
pub use projection::projection;
pub use struct_derive::queryable;
