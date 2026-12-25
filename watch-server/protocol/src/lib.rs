//! What Spoutpeak and its watch-together server say to each other.
//!
//! Both sides use these types, so a field that changes on one side fails to
//! compile on the other instead of being quietly read as a default.
//!
//! The wire format is JSON and older apps and servers stay in use, so:
//! - add fields with a default, and never rename or retype existing ones;
//! - an unknown message type or error code reads as `Unknown`, not an error.

pub mod accounts;
pub mod room;
mod secret;

pub use secret::Secret;
