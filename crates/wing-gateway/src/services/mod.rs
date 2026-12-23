//! Implementation entry for the services domain.

pub mod memory;
mod wake;

pub use memory::open_memory;
pub use wake::{WakeService, new_wake};
