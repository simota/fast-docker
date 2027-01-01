//! The part of `anyhow` the verified modules use, with errors that carry no text, so
//! that proofs do not execute message formatting. Trusted: building a message never fails.

#[derive(Debug)]
pub struct Error;
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl<E: std::error::Error> From<E> for Error {
    fn from(_: E) -> Error {
        Error
    }
}

impl Error {
    pub fn downcast_ref<T>(&self) -> Option<&T> {
        None
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, _: &mut std::fmt::Formatter) -> std::fmt::Result {
        Ok(())
    }
}

#[macro_export]
macro_rules! anyhow {
    ($($t:tt)*) => {
        $crate::Error
    };
}

#[macro_export]
macro_rules! bail {
    ($($t:tt)*) => {
        return Err($crate::Error)
    };
}
