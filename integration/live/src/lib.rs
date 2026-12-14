//! Private, reusable live test fixtures. No adapter depends on this code at runtime.
#[cfg(feature = "mongo")]
pub mod mongo;
#[cfg(feature = "postgres")]
pub mod postgres;
