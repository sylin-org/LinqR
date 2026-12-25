//! Concolic capture of unadorned closures: the `Val<T>` proxy values that mirror `std`
//! operators and methods, the path tracer that replays a closure over every decision, and the
//! binary decision diagram that reduces the recorded outcomes to one expression.

use crate::expression::{self, Cap, Ex, NumSem, Operand, OrdSem, Ordered, ops};
use crate::ir::*;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::ops::{Add, Div, Mul, Sub};

mod bdd;
mod operators;
mod val;

pub use bdd::*;
pub use operators::*;
pub use val::*;
