//! SDK tool hosts and the gateway's read-only workspace and upload routes.

mod casefold;
mod etag;
mod media;
mod mime;
mod remote;
mod routes;
mod workspace;

pub use media::MediaUploadCounts;
pub use remote::{Host, HostConnection, validate_selection};
pub use routes::routes;

#[cfg(test)]
pub(super) mod tests;

pub(super) use routes::quoted;
