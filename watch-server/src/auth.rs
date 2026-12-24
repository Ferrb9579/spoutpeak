//! Accounts: sign up and sign in with email, name and password.
//!
//! Stored in a Postgres-compatible database (pgrust, or Postgres itself),
//! reached through `DATABASE_URL`. Passwords are kept only as Argon2id
//! hashes. A sign-in hands out a random session token; the database keeps
//! only its SHA-256, so a leaked table cannot be replayed.
//!
//! HTTP, JSON bodies:
//! - `POST /auth/signup {email, name, password}` -> `{token, user}`
//! - `POST /auth/login {email, password}` -> `{token, user}`
//! - `POST /auth/logout` (Authorization: Bearer) -> 204
//! - `GET /auth/me` (Authorization: Bearer) -> `{user}`
//!
//! Errors answer `{error, message}` with 400 (bad input), 401 (wrong email or
//! password, or a dead session), 409 (email taken), 429 (too many tries) or
//! 503 (the database is unreachable).

use crate::util::{Hold, RandomError, log, peer, random_bytes};
use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use axum::Json;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use spoutpeak_protocol::Secret;
use spoutpeak_protocol::accounts::{LogIn, Me, Refusal, RefusalCode, Session, SignUp, User};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio_postgres::{Client, NoTls, Row};

/// Sessions not used for this long expire.
const SESSION_SECONDS: i64 = 90 * 86_400;
const MIN_PASSWORD: usize = 8;
const MAX_PASSWORD: usize = 128;
const MAX_NAME: usize = 32;
const MAX_EMAIL: usize = 254;
const MAX_TOKEN: usize = 128;
/// Failed sign-ins allowed per address within [`WINDOW`].
const LOGIN_TRIES: u32 = 10;
/// Accounts made per address within [`WINDOW`].
const SIGNUPS: u32 = 5;
const WINDOW: Duration = Duration::from_secs(15 * 60);

/// The schema's history: SQL files in `migrations/`, compiled in and
/// applied in version order by refinery, which records each one in
/// `refinery_schema_history`.
mod embedded {
    refinery::embed_migrations!("migrations");
}

/// Something in the server or its database went wrong; for the log, not for
/// the person asking.
#[derive(Debug, Error)]
pub enum AccountsError {
    #[error("connecting to the database: {0}")]
    Connect(#[source] tokio_postgres::Error),
    #[error("migrating the database: {0}")]
    Migrate(#[from] refinery::Error),
    #[error("querying the database: {0}")]
    Query(#[from] tokio_postgres::Error),
    #[error("hashing a password: {0}")]
    Hash(argon2::password_hash::Error),
    #[error("a background task ended early: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Random(#[from] RandomError),
}

/// Why a request is refused. The text is shown to the person.
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("This server has no accounts")]
    Disabled,
    #[error("Enter a valid email address")]
    Email,
    #[error("Enter a name of up to {MAX_NAME} characters")]
    Name,
    #[error("Use a password of {MIN_PASSWORD} to {MAX_PASSWORD} characters")]
    Password,
    #[error("An account with this email already exists")]
    Taken,
    #[error("Wrong email or password")]
    Credentials,
    #[error("Signed out: sign in again")]
    Session,
    #[error("Too many new accounts. Try again later.")]
    TooManySignUps,
    #[error("Too many attempts. Try again in a few minutes.")]
    TooManyLogIns,
    #[error("Accounts are unavailable right now. Try again soon.")]
    Unavailable(#[from] AccountsError),
}

impl AuthError {
    fn answer(&self) -> (StatusCode, RefusalCode) {
        match self {
            Self::Disabled => (StatusCode::SERVICE_UNAVAILABLE, RefusalCode::Disabled),
            Self::Email => (StatusCode::BAD_REQUEST, RefusalCode::Email),
            Self::Name => (StatusCode::BAD_REQUEST, RefusalCode::Name),
            Self::Password => (StatusCode::BAD_REQUEST, RefusalCode::Password),
            Self::Taken => (StatusCode::CONFLICT, RefusalCode::Taken),
            Self::Credentials => (StatusCode::UNAUTHORIZED, RefusalCode::Credentials),
            Self::Session => (StatusCode::UNAUTHORIZED, RefusalCode::Session),
            Self::TooManySignUps | Self::TooManyLogIns => (StatusCode::TOO_MANY_REQUESTS, RefusalCode::Throttled),
            Self::Unavailable(_) => (StatusCode::SERVICE_UNAVAILABLE, RefusalCode::Unavailable),
        }
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        if let Self::Unavailable(error) = &self {
            log!("accounts: {error}");
        }
        let (status, error) = self.answer();
        (status, Json(Refusal { error, message: self.to_string() })).into_response()
    }
}

/// Attempts per address within [`WINDOW`].
#[derive(Default)]
struct Throttle(Mutex<HashMap<String, (u32, Instant)>>);

impl Throttle {
    /// Counts an attempt; false once the address has used up its window.
    fn allow(&self, address: &str, limit: u32) -> bool {
        let mut table = self.0.hold();
        table.retain(|_, (_, start)| start.elapsed() < WINDOW);
        let (attempts, _) = table.entry(address.to_owned()).or_insert((0, Instant::now()));
        *attempts = attempts.saturating_add(1);
        *attempts <= limit
    }

    /// The address has used up its window; counts nothing.
    fn is_spent(&self, address: &str, limit: u32) -> bool {
        self.0.hold().get(address).is_some_and(|(attempts, start)| *attempts >= limit && start.elapsed() < WINDOW)
    }
}

/// The database, reconnected on demand when the connection drops.
pub struct Accounts {
    url: String,
    client: tokio::sync::Mutex<Option<Arc<Client>>>,
    logins: Throttle,
    signups: Throttle,
}

pub type Shared = Arc<Accounts>;

/// An account as the database has it.
struct Stored {
    user: User,
    password_hash: String,
}

impl Accounts {
    /// Connects and creates the tables when missing.
    pub async fn open(url: String) -> Result<Shared, AccountsError> {
        let accounts = Self {
            url,
            client: tokio::sync::Mutex::new(None),
            logins: Throttle::default(),
            signups: Throttle::default(),
        };
        accounts.migrate().await?;
        Ok(Arc::new(accounts))
    }

    /// Brings the database up to the newest migration, on a connection of
    /// its own (refinery needs it exclusively).
    async fn migrate(&self) -> Result<(), AccountsError> {
        let (mut client, connection) =
            tokio_postgres::connect(&self.url, NoTls).await.map_err(AccountsError::Connect)?;
        let driver = tokio::spawn(connection);
        let report = embedded::migrations::runner().run_async(&mut client).await?;
        for migration in report.applied_migrations() {
            log!("Applied migration {migration}");
        }
        drop(client);
        let _ = driver.await;
        Ok(())
    }

    async fn client(&self) -> Result<Arc<Client>, AccountsError> {
        let mut slot = self.client.lock().await;
        if let Some(client) = slot.as_ref().filter(|c| !c.is_closed()) {
            return Ok(client.clone());
        }
        let (client, connection) =
            tokio_postgres::connect(&self.url, NoTls).await.map_err(AccountsError::Connect)?;
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                log!("database connection ended: {error}");
            }
        });
        let client = Arc::new(client);
        *slot = Some(client.clone());
        Ok(client)
    }

    /// The account a session token belongs to; refreshes its last use.
    pub async fn user_for_token(&self, token: &Secret) -> Result<Option<User>, AccountsError> {
        if token.is_empty() || token.expose().len() > MAX_TOKEN {
            return Ok(None);
        }
        let client = self.client().await?;
        let now = unix_now();
        let session = client
            .query_opt(
                "UPDATE sessions SET last_used = $2 WHERE token_hash = $1 AND last_used > $3 \
                 RETURNING account_id",
                &[&hash_token(token), &now, &(now - SESSION_SECONDS)],
            )
            .await?;
        let Some(session) = session else { return Ok(None) };
        let id: i64 = session.try_get("account_id")?;
        let row = client.query_opt("SELECT id, email, name FROM accounts WHERE id = $1", &[&id]).await?;
        Ok(row.as_ref().map(user_from).transpose()?)
    }

    async fn find(&self, email: &str) -> Result<Option<Stored>, AccountsError> {
        let row = self
            .client()
            .await?
            .query_opt("SELECT id, email, name, password_hash FROM accounts WHERE email = $1", &[&email])
            .await?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(Stored { user: user_from(&row)?, password_hash: row.try_get("password_hash")? }))
    }

    /// Adds an account; `None` when the email already has one.
    async fn create(&self, email: &str, name: &str, password_hash: &str) -> Result<Option<User>, AccountsError> {
        let row = self
            .client()
            .await?
            .query_opt(
                "INSERT INTO accounts (email, name, password_hash, created_at) VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (email) DO NOTHING RETURNING id, email, name",
                &[&email, &name, &password_hash, &unix_now()],
            )
            .await?;
        Ok(row.as_ref().map(user_from).transpose()?)
    }

    /// Signs `user` in.
    async fn new_session(&self, user: User) -> Result<Session, AccountsError> {
        let client = self.client().await?;
        let token = random_token()?;
        let now = unix_now();
        client
            .execute(
                "INSERT INTO sessions (token_hash, account_id, created_at, last_used) VALUES ($1, $2, $3, $3)",
                &[&hash_token(&token), &user.id, &now],
            )
            .await?;
        // Expired sessions of this account go while we're here.
        let _ = client
            .execute(
                "DELETE FROM sessions WHERE account_id = $1 AND last_used <= $2",
                &[&user.id, &(now - SESSION_SECONDS)],
            )
            .await;
        Ok(Session { token, user })
    }

    async fn end_session(&self, token: &Secret) -> Result<(), AccountsError> {
        self.client().await?.execute("DELETE FROM sessions WHERE token_hash = $1", &[&hash_token(token)]).await?;
        Ok(())
    }
}

fn user_from(row: &Row) -> Result<User, tokio_postgres::Error> {
    Ok(User { id: row.try_get("id")?, email: row.try_get("email")?, name: row.try_get("name")? })
}

/// Unix seconds, as the database stores them.
fn unix_now() -> i64 {
    i64::try_from(crate::util::unix_now()).unwrap_or(i64::MAX)
}

/// 32 bytes from the operating system's secure generator.
fn random_token() -> Result<Secret, RandomError> {
    use base64::Engine;
    let bytes = random_bytes::<32>()?;
    Ok(Secret::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)))
}

fn hash_token(token: &Secret) -> String {
    Sha256::digest(token.expose().as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn hash_password(password: &Secret) -> Result<String, AccountsError> {
    // Argon2id with a fresh random salt from the operating system.
    Argon2::default()
        .hash_password(password.expose().as_bytes())
        .map(|hash| hash.to_string())
        .map_err(AccountsError::Hash)
}

fn password_matches(password: &Secret, hash: &str) -> bool {
    PasswordHash::new(hash)
        .is_ok_and(|parsed| Argon2::default().verify_password(password.expose().as_bytes(), &parsed).is_ok())
}

/// A valid hash of nothing in particular: checked against when the email is
/// unknown, so a wrong email takes as long as a wrong password.
fn decoy_hash() -> &'static str {
    static DECOY: OnceLock<String> = OnceLock::new();
    DECOY.get_or_init(|| hash_password(&Secret::new("decoy password")).unwrap_or_default())
}

pub fn normalize_email(email: &str) -> Option<String> {
    let email = email.trim().to_lowercase();
    let (local, domain) = email.split_once('@')?;
    let ok = !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains('@')
        && email.len() <= MAX_EMAIL
        && !email.chars().any(|c| c.is_whitespace() || c.is_control());
    ok.then_some(email)
}

pub fn clean_name(name: &str) -> Option<String> {
    let name: String = name.trim().chars().filter(|c| !c.is_control()).collect();
    (!name.is_empty() && name.chars().count() <= MAX_NAME).then_some(name)
}

fn bearer(headers: &HeaderMap) -> Secret {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default();
    Secret::new(token.trim())
}

pub async fn signup(
    State(accounts): State<Option<Shared>>,
    ConnectInfo(socket): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<SignUp>,
) -> Result<Json<Session>, AuthError> {
    let accounts = accounts.ok_or(AuthError::Disabled)?;
    let email = normalize_email(&body.email).ok_or(AuthError::Email)?;
    let name = clean_name(&body.name).ok_or(AuthError::Name)?;
    let length = body.password.expose().chars().count();
    if !(MIN_PASSWORD..=MAX_PASSWORD).contains(&length) {
        return Err(AuthError::Password);
    }
    if !accounts.signups.allow(&peer(&headers, socket), SIGNUPS) {
        return Err(AuthError::TooManySignUps);
    }
    let hash = tokio::task::spawn_blocking(move || hash_password(&body.password))
        .await
        .map_err(AccountsError::Task)??;
    let user = accounts.create(&email, &name, &hash).await?.ok_or(AuthError::Taken)?;
    Ok(Json(accounts.new_session(user).await?))
}

pub async fn login(
    State(accounts): State<Option<Shared>>,
    ConnectInfo(socket): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<LogIn>,
) -> Result<Json<Session>, AuthError> {
    let accounts = accounts.ok_or(AuthError::Disabled)?;
    let address = peer(&headers, socket);
    if accounts.logins.is_spent(&address, LOGIN_TRIES) {
        return Err(AuthError::TooManyLogIns);
    }
    let email = normalize_email(&body.email).unwrap_or_default();
    let found = accounts.find(&email).await?;
    let (user, hash) = match found {
        Some(Stored { user, password_hash }) => (Some(user), password_hash),
        None => (None, decoy_hash().to_owned()),
    };
    let matches = tokio::task::spawn_blocking(move || password_matches(&body.password, &hash))
        .await
        .map_err(AccountsError::Task)?;
    let Some(user) = user.filter(|_| matches) else {
        accounts.logins.allow(&address, LOGIN_TRIES);
        return Err(AuthError::Credentials);
    };
    Ok(Json(accounts.new_session(user).await?))
}

pub async fn logout(
    State(accounts): State<Option<Shared>>,
    headers: HeaderMap,
) -> Result<StatusCode, AuthError> {
    let accounts = accounts.ok_or(AuthError::Disabled)?;
    let token = bearer(&headers);
    if !token.is_empty() {
        accounts.end_session(&token).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn me(State(accounts): State<Option<Shared>>, headers: HeaderMap) -> Result<Json<Me>, AuthError> {
    let accounts = accounts.ok_or(AuthError::Disabled)?;
    let user = accounts.user_for_token(&bearer(&headers)).await?.ok_or(AuthError::Session)?;
    Ok(Json(Me { user }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emails_are_checked_and_lowercased() {
        assert_eq!(normalize_email("  Ann@Example.COM "), Some("ann@example.com".into()));
        for bad in ["", "ann", "ann@", "@example.com", "ann@example", "a b@example.com", "ann@.com", "a@b@c.com"] {
            assert_eq!(normalize_email(bad), None, "{bad}");
        }
    }

    #[test]
    fn names_are_trimmed_and_limited() {
        assert_eq!(clean_name("  Ann "), Some("Ann".into()));
        assert_eq!(clean_name("   "), None);
        assert_eq!(clean_name(&"x".repeat(33)), None);
    }

    #[test]
    fn passwords_round_trip_through_argon2() {
        let hash = hash_password(&Secret::new("correct horse")).unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(password_matches(&Secret::new("correct horse"), &hash));
        assert!(!password_matches(&Secret::new("wrong horse"), &hash));
        assert!(!password_matches(&Secret::new("anything"), decoy_hash()) || decoy_hash().is_empty());
    }

    #[test]
    fn tokens_are_random_and_stored_hashed() {
        let (a, b) = (random_token().unwrap(), random_token().unwrap());
        assert_ne!(a, b);
        assert_eq!(a.expose().len(), 43);
        assert_eq!(hash_token(&a).len(), 64);
        assert_ne!(hash_token(&a), a.expose());
    }

    #[test]
    fn throttle_stops_after_the_limit() {
        let table = Throttle::default();
        assert!((0..3).all(|_| table.allow("1.2.3.4", 3)));
        assert!(table.is_spent("1.2.3.4", 3));
        assert!(!table.allow("1.2.3.4", 3));
        assert!(table.allow("5.6.7.8", 3) && !table.is_spent("5.6.7.8", 3));
    }

    #[tokio::test]
    async fn refusals_keep_their_wire_format() {
        let response = AuthError::Taken.into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body, serde_json::json!({ "error": "taken", "message": "An account with this email already exists" }));
        assert_eq!(AuthError::Password.to_string(), "Use a password of 8 to 128 characters");
    }
}
