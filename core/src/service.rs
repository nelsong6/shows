//! Asking the Shows service, which holds the one library.
//!
//! Every call is one `POST /call` naming a [`crate::replica::Replica`] method
//! and carrying its arguments; [`crate::calls`] is the service's side. The
//! device signs in with a token OpenBao signs for it, fetched by the caller's
//! [`Token`] so this crate stays free of how each device proves itself.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Gives the token to sign in with, or `None` where the service asks for none
/// (a test one on this computer).
pub type Token = Box<dyn Fn() -> Result<Option<String>, String> + Send + Sync>;

/// How long one call may take. The service answers in milliseconds at home;
/// this leaves room for the tailnet.
const CALL_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, PartialEq)]
pub enum CallError {
    /// The service couldn't be asked, or couldn't answer.
    Unreachable(String),
    /// The service answered that the call can't be done.
    Refused(String),
}

/// The service's answer to a call: the value, or why not.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Value(Value),
    Refused(String),
}

pub struct Service {
    address: String,
    agent: ureq::Agent,
    token: Token,
    /// The term this device leads under, 0 while it doesn't. Sent with every
    /// call, since the service takes a place only from the current leader.
    term: AtomicU64,
}

impl Service {
    pub fn new(address: &str, token: Token) -> Service {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(CALL_TIMEOUT))
            .http_status_as_error(false)
            .build()
            .into();
        Service {
            address: address.trim_end_matches('/').to_string(),
            agent,
            token,
            term: AtomicU64::new(0),
        }
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    /// What this device signs in with, here and to another device's player.
    pub fn token(&self) -> Result<Option<String>, String> {
        (self.token)()
    }

    /// The term this device leads under from now on; 0 once it doesn't lead.
    pub fn set_term(&self, term: u64) {
        self.term.store(term, Ordering::SeqCst);
    }

    pub fn term(&self) -> u64 {
        self.term.load(Ordering::SeqCst)
    }

    /// Ask for the library call `name`. Never retried here: whether doing a
    /// call twice is safe is the caller's to know.
    pub fn call<T: DeserializeOwned>(
        &self,
        name: &str,
        args: impl Serialize,
    ) -> Result<T, CallError> {
        self.post(
            "/call",
            &json!({"call": name, "args": args, "term": self.term()}),
        )
    }

    /// Send `body` to `path` and read the service's [`Reply`].
    pub fn post<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T, CallError> {
        let away = |e: String| CallError::Unreachable(e);
        let mut request = self.agent.post(format!("{}{path}", self.address));
        if let Some(token) = (self.token)().map_err(away)? {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let mut response = request
            .content_type("application/json")
            .send(body.to_string())
            .map_err(|e| away(e.to_string()))?;
        let status = response.status();
        // A whole library is a few megabytes, past ureq's own 10 MB guard only
        // if it grows several times over.
        let text = response
            .body_mut()
            .with_config()
            .limit(64 << 20)
            .read_to_string()
            .map_err(|e| away(e.to_string()))?;
        if !status.is_success() {
            return Err(away(format!("the Shows service answered {status}: {text}")));
        }
        match serde_json::from_str(&text) {
            Ok(Reply::Value(value)) => serde_json::from_value(value)
                .map_err(|e| CallError::Refused(format!("unexpected answer to {path}: {e}"))),
            Ok(Reply::Refused(why)) => Err(CallError::Refused(why)),
            Err(e) => Err(away(format!("not the Shows service: {e}"))),
        }
    }
}
