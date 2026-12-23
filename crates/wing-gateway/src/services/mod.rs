//! Implementation entry for the services domain.

pub mod memory;
pub mod ops;
mod wake;

pub use memory::open_memory;
pub use wake::{WakeService, new_wake};
