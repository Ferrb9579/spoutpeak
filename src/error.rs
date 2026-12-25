//! What the modules' own error enums are built from.
//!
//! Each module that can fail has a `thiserror` enum. Text for people is made
//! from it only where it is shown. Errors that stay in UI state are `Clone`
//! and `PartialEq`, which most foreign errors aren't: those go in a
//! [`Cause`].

use std::error::Error;
use std::fmt;
use std::sync::Arc;

/// An error of another library. Shows as the whole chain of reasons
/// (`could not connect: connection refused`), and equals another cause that
/// reads the same.
#[derive(Clone)]
pub struct Cause(Arc<dyn Error + Send + Sync>);

impl Cause {
    pub fn new(error: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self(Arc::from(error.into()))
    }
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut shown = self.0.to_string();
        f.write_str(&shown)?;
        let mut next = self.0.source();
        while let Some(error) = next {
            let reason = error.to_string();
            // Many errors already quote the one below them.
            if !shown.contains(&reason) {
                write!(f, ": {reason}")?;
                shown = reason;
            }
            next = error.source();
        }
        Ok(())
    }
}

impl fmt::Debug for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl PartialEq for Cause {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.to_string() == other.to_string()
    }
}

/// An HTTP request that got no usable answer.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum NetworkError {
    #[error("timed out")]
    Timeout,
    #[error("could not connect")]
    Connect,
    #[error("{0}")]
    Http(Cause),
    /// The HTTP client itself could not start (no TLS, for example).
    #[error("networking is unavailable: {0}")]
    Client(Cause),
}

impl From<reqwest::Error> for NetworkError {
    fn from(error: reqwest::Error) -> Self {
        if error.is_builder() {
            Self::Client(Cause::new(error.without_url()))
        } else if error.is_timeout() {
            Self::Timeout
        } else if error.is_connect() {
            Self::Connect
        } else {
            // Addon and stream URLs can carry the user's keys.
            Self::Http(Cause::new(error.without_url()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("outer")]
    struct Outer(#[source] Quoting);

    #[derive(Debug, thiserror::Error)]
    #[error("middle: {0}")]
    struct Quoting(#[source] std::io::Error);

    #[test]
    fn a_cause_shows_each_reason_once() {
        let cause = Cause::new(Outer(Quoting(std::io::Error::other("disk full"))));
        assert_eq!(cause.to_string(), "outer: middle: disk full");
        assert_eq!(cause, Cause::new("outer: middle: disk full"));
        assert_ne!(cause, Cause::new("outer"));
    }

    #[test]
    fn network_errors_leave_the_url_out() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let error = runtime.block_on(async {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            client.get("http://127.0.0.1:1/secret-key/manifest.json").send().await.unwrap_err()
        });
        let error = NetworkError::from(error);
        assert_eq!(error, NetworkError::Connect);
        assert!(!error.to_string().contains("secret-key"));
    }
}
