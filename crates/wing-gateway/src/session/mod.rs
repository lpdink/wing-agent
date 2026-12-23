//! Session ownership and its HTTP adapters.

pub mod api;
pub mod http;

mod owner;

pub use owner::{Sessions, new};
