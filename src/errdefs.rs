//! Typed error classes shared by the CLI and the Engine API.
//!
//! The API server maps errors to HTTP status codes. Errors raised through these
//! types carry their class explicitly, so the status code does not depend on the
//! wording of the message (see `api::status_of`).

/// A request was malformed or asked for something the engine rejects (HTTP 400,
/// moby's `errdefs.InvalidParameter`).
#[derive(Debug)]
pub struct InvalidParameter(pub String);

impl std::fmt::Display for InvalidParameter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidParameter {}

pub fn invalid_parameter(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(InvalidParameter(msg.into()))
}
