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

/// A reference did not identify exactly one container. Frontends may try
/// another object kind for these errors, but must not hide store I/O errors.
#[derive(Debug)]
pub struct ContainerLookupError(pub String);

impl std::fmt::Display for ContainerLookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ContainerLookupError {}

pub fn container_lookup_error(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ContainerLookupError(msg.into()))
}

/// Reading persisted data failed. A corrupt file is a server failure, even
/// when its parser's diagnostic happens to contain the word "invalid".
#[derive(Debug)]
pub struct StoreReadError(pub String);

impl std::fmt::Display for StoreReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreReadError {}
