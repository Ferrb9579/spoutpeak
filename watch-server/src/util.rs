//! Small things every module needs.

use axum::http::HeaderMap;
use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

/// Prints a line to the server's log. Unlike `println!` it doesn't panic
/// when whoever read the output has gone.
macro_rules! log {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}
pub(crate) use log;

/// Locking that goes on after a panic elsewhere: one failed request must
/// not take every room down with it.
pub trait Hold<T> {
    fn hold(&self) -> MutexGuard<'_, T>;
}

impl<T> Hold<T> for Mutex<T> {
    fn hold(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Unix seconds.
pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The client's address, as the proxy in front of us reports it, else the
/// socket's.
pub fn peer(headers: &HeaderMap, socket: SocketAddr) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map_or_else(|| socket.ip().to_string(), |v| v.trim().to_owned())
}

/// The operating system gave no random numbers.
#[derive(Clone, Copy, Debug, Error)]
#[error("no random numbers from the system: {0}")]
pub struct RandomError(#[from] getrandom::Error);

pub fn random_bytes<const N: usize>() -> Result<[u8; N], RandomError> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)?;
    Ok(bytes)
}

/// `length` characters of `alphabet`, each equally likely.
pub fn random_text(length: usize, alphabet: &[u8]) -> Result<String, RandomError> {
    // Bytes past the last whole multiple of the alphabet would favour its
    // first characters.
    let usable = 256 / alphabet.len().max(1) * alphabet.len();
    let mut text = String::with_capacity(length);
    if usable == 0 {
        return Ok(text);
    }
    loop {
        for byte in random_bytes::<32>()?.map(usize::from) {
            if text.len() == length {
                return Ok(text);
            }
            if byte < usable
                && let Some(character) = alphabet.get(byte % alphabet.len())
            {
                text.push(char::from(*character));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_text_uses_the_whole_alphabet_and_only_that() {
        let text = random_text(2000, b"abc").unwrap();
        assert_eq!(text.len(), 2000);
        assert!(text.bytes().all(|b| b"abc".contains(&b)));
        for letter in ['a', 'b', 'c'] {
            assert!(text.matches(letter).count() > 500);
        }
        assert_eq!(random_text(5, b"").unwrap(), "");
    }

    #[test]
    fn a_poisoned_lock_still_opens() {
        let lock = Mutex::new(1);
        let _ = std::thread::scope(|scope| {
            scope.spawn(|| {
                let _guard = lock.hold();
                panic!("poison it");
            })
            .join()
        });
        assert!(lock.is_poisoned());
        assert_eq!(*lock.hold(), 1);
    }
}
