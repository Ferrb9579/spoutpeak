//! The `/auth/*` HTTP bodies.

use crate::Secret;
use serde::{Deserialize, Serialize};

/// `POST /auth/signup`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SignUp {
    pub email: String,
    pub name: String,
    pub password: Secret,
}

/// `POST /auth/login`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LogIn {
    pub email: String,
    pub password: Secret,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: i64,
    pub email: String,
    pub name: String,
}

/// The answer to signing up or in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub token: Secret,
    pub user: User,
}

/// The answer to `GET /auth/me`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Me {
    pub user: User,
}

/// Why a request was refused. `message` is for people.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub error: RefusalCode,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    /// The server runs without a database.
    Disabled,
    Email,
    Name,
    Password,
    /// The email already has an account.
    Taken,
    Credentials,
    /// The session token is no longer valid.
    Session,
    Throttled,
    Unavailable,
    Internal,
    #[serde(other)]
    Unknown,
}
