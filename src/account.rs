//! Spoutpeak accounts: sign up / sign in with email, name and password
//! against the watch-together server (`watch-server/src/auth.rs`).
//!
//! Only the session token and the account's public details are kept, in
//! the profile; the password never touches the disk.

use crate::state::{App, spawn};
use crate::addons::http;
use crate::error::NetworkError;
use reqwest::{RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use spoutpeak_protocol::Secret;
use spoutpeak_protocol::accounts::{LogIn, Me, Refusal, RefusalCode, Session, SignUp, User};

/// The signed-in account, saved in the profile.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Account {
    pub token: Secret,
    pub id: i64,
    pub email: String,
    pub name: String,
}

/// The account server's HTTP address, from the watch-together WebSocket
/// URL (`wss://host/ws` -> `https://host`).
pub fn server_base() -> String {
    let url = crate::together::SERVER_URL;
    let url = url
        .strip_prefix("wss://")
        .map(|rest| format!("https://{rest}"))
        .or_else(|| url.strip_prefix("ws://").map(|rest| format!("http://{rest}")))
        .unwrap_or_else(|| url.to_owned());
    url.trim_end_matches('/').trim_end_matches("/ws").to_owned()
}

/// Passwords cross the network only encrypted, except to this computer
/// (a local test server).
pub fn transport_is_safe() -> bool {
    let base = server_base();
    base.starts_with("https://")
        || ["http://127.0.0.1", "http://localhost", "http://[::1]"].iter().any(|local| {
            base.strip_prefix(local).is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/']))
        })
}

/// Why signing up or in failed. Shown under the form.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum AccountError {
    #[error("Enter your email address")]
    NoEmail,
    #[error("Enter a name")]
    NoName,
    #[error("Use a password of at least {MIN_PASSWORD} characters")]
    ShortPassword,
    #[error("Enter your email and password")]
    NoCredentials,
    #[error(
        "The account server isn't using HTTPS, so your password would travel unencrypted. \
         Accounts stay off until it does."
    )]
    Unencrypted,
    #[error("Could not reach the account server: {0}")]
    Network(#[from] NetworkError),
    #[error("This server does not support accounts yet")]
    Unsupported,
    /// The server said no, and why.
    #[error("{}", .0.message)]
    Refused(Refusal),
    #[error("The account server answered {0}")]
    Status(u16),
    #[error("The account server sent an unexpected answer")]
    UnexpectedAnswer,
}

const MIN_PASSWORD: usize = 8;

fn url(path: &str) -> String {
    format!("{}{path}", server_base())
}

/// Sends `request`; the answer is only read when it was a success.
async fn send(request: RequestBuilder) -> Result<Response, AccountError> {
    let response =
        request.timeout(std::time::Duration::from_secs(30)).send().await.map_err(NetworkError::from)?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    Err(match response.json().await {
        Ok(refusal) => AccountError::Refused(refusal),
        Err(_) if status == StatusCode::NOT_FOUND => AccountError::Unsupported,
        Err(_) => AccountError::Status(status.as_u16()),
    })
}

/// Signs up or in: posts the form and reads the new session.
async fn open_session(path: &str, form: impl Serialize) -> Result<Session, AccountError> {
    let response = send(http()?.post(url(path)).json(&form)).await?;
    response.json().await.map_err(|_| AccountError::UnexpectedAnswer)
}

async fn close_session(token: Secret) -> Result<(), AccountError> {
    send(http()?.post(url("/auth/logout")).bearer_auth(token.expose())).await?;
    Ok(())
}

async fn who_am_i(token: Secret) -> Result<User, AccountError> {
    let response = send(http()?.get(url("/auth/me")).bearer_auth(token.expose())).await?;
    response.json().await.map(|me: Me| me.user).map_err(|_| AccountError::UnexpectedAnswer)
}

impl From<Session> for Account {
    fn from(Session { token, user }: Session) -> Self {
        Self { token, id: user.id, email: user.email, name: user.name }
    }
}

/// Which form the Account page shows while signed out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuthMode {
    #[default]
    SignIn,
    SignUp,
}

/// The Account page's progress, for its buttons and messages.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AuthState {
    pub mode: AuthMode,
    pub busy: bool,
    /// Why the last attempt failed.
    pub error: Option<AccountError>,
}

impl App {
    pub fn account(&self) -> Option<Account> {
        self.profile.read(|p| p.account.clone())
    }

    pub fn signed_in(&self) -> bool {
        self.profile.peek(|p| p.account.is_some())
    }

    fn auth_begin(&self) -> bool {
        if self.auth.peek(|a| a.busy) {
            return false;
        }
        if !transport_is_safe() {
            self.auth.write(|a| a.error = Some(AccountError::Unencrypted));
            return false;
        }
        self.auth.write(|a| {
            a.busy = true;
            a.error = None;
        });
        true
    }

    fn auth_finished(&self, result: Result<Session, AccountError>, welcome: &str) {
        match result.map(Account::from) {
            Ok(account) => {
                let name = account.name.clone();
                self.profile.write(|p| p.account = Some(account));
                self.save_profile();
                self.controllers.account_password.set_text("");
                self.auth.write(|a| {
                    a.busy = false;
                    a.error = None;
                });
                self.notify(format!("{welcome}, {name}"));
            }
            Err(error) => self.auth.write(|a| {
                a.busy = false;
                a.error = Some(error);
            }),
        }
    }

    pub fn sign_up(&self) {
        let email = self.controllers.account_email.text().trim().to_owned();
        let name = self.controllers.account_name.text().trim().to_owned();
        let password = self.controllers.account_password.text();
        let problem = if email.is_empty() || !email.contains('@') {
            Some(AccountError::NoEmail)
        } else if name.is_empty() {
            Some(AccountError::NoName)
        } else if password.chars().count() < MIN_PASSWORD {
            Some(AccountError::ShortPassword)
        } else {
            None
        };
        if let Some(problem) = problem {
            self.auth.write(|a| a.error = Some(problem));
            return;
        }
        if !self.auth_begin() {
            return;
        }
        let form = SignUp { email, name, password: Secret::new(password) };
        spawn(open_session("/auth/signup", form), |app, result| {
            app.auth_finished(result, "Welcome")
        });
    }

    pub fn sign_in(&self) {
        let email = self.controllers.account_email.text().trim().to_owned();
        let password = self.controllers.account_password.text();
        if email.is_empty() || password.is_empty() {
            self.auth.write(|a| a.error = Some(AccountError::NoCredentials));
            return;
        }
        if !self.auth_begin() {
            return;
        }
        let form = LogIn { email, password: Secret::new(password) };
        spawn(open_session("/auth/login", form), |app, result| {
            app.auth_finished(result, "Welcome back")
        });
    }

    /// Signs out here and ends the session on the server.
    pub fn sign_out(&self) {
        let Some(account) = self.account() else { return };
        self.together_leave();
        self.profile.write(|p| p.account = None);
        self.save_profile();
        self.notify("Signed out");
        // Best effort: the token is gone from this computer either way.
        spawn(close_session(account.token), |_, _| {});
    }

    /// At startup: checks the saved session still works and picks up a
    /// renamed account. Network trouble keeps the session as it is.
    pub fn refresh_account(&self) {
        let Some(account) = self.account() else { return };
        spawn(who_am_i(account.token.clone()), move |app, result| match result {
            Ok(User { name, email, .. }) => {
                if name != account.name || email != account.email {
                    app.profile.write(|p| {
                        if let Some(saved) = p.account.as_mut() {
                            saved.name = name;
                            saved.email = email;
                        }
                    });
                    app.save_profile();
                }
            }
            Err(AccountError::Refused(Refusal { error: RefusalCode::Session, .. })) => {
                app.profile.write(|p| p.account = None);
                app.save_profile();
                app.notify("Your session ended. Sign in again.");
            }
            Err(_) => {}
        });
    }

    pub fn set_auth_mode(&self, mode: AuthMode) {
        self.auth.write(|a| {
            a.mode = mode;
            a.error = None;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_the_server_answer() {
        let session: Session = serde_json::from_value(
            json!({ "token": "t", "user": { "id": 7, "email": "a@b.co", "name": "Ann" } }),
        )
        .unwrap();
        let account = Account::from(session);
        assert_eq!((account.id, account.name.as_str(), account.token.expose()), (7, "Ann", "t"));
        assert!(serde_json::from_value::<Session>(json!({ "user": {} })).is_err());
    }

    #[test]
    fn errors_say_what_the_server_said() {
        let refusal: Refusal =
            serde_json::from_value(json!({ "error": "taken", "message": "Already there" })).unwrap();
        assert_eq!(AccountError::Refused(refusal).to_string(), "Already there");
        assert_eq!(AccountError::ShortPassword.to_string(), "Use a password of at least 8 characters");
    }

    #[test]
    fn profile_without_an_account_still_loads() {
        let profile: crate::store::Profile = serde_json::from_str("{}").unwrap();
        assert!(profile.account.is_none());
        // As earlier versions saved it.
        let saved = r#"{ "account": { "token": "x", "id": 1, "email": "a@b.co", "name": "A" } }"#;
        let profile: crate::store::Profile = serde_json::from_str(saved).unwrap();
        assert_eq!(profile.account.as_ref().unwrap().token.expose(), "x");
        let again: crate::store::Profile =
            serde_json::from_str(&serde_json::to_string(&profile).unwrap()).unwrap();
        assert_eq!(again.account, profile.account);
    }
}
