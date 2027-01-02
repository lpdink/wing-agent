//! App-layer tests, split by subject.
//!
//! Rust visibility keeps them inside the `app` subtree: they reach `App`'s
//! private fields and the lanes' `pub(super)` entry points. `support` holds
//! only the fixtures shared by more than one file.

mod aside;
mod clipboard;
mod commands;
mod composer;
mod core;
mod frame;
mod images;
mod interaction;
mod modal;
mod program_status;
mod projection;
mod question_record;
mod render_performance;
mod scrollbar;
mod selection;
mod send;
mod session_sidebar;
mod settings;
mod splash_frame;
mod support;
mod usage;
mod welcome;
mod wire;
