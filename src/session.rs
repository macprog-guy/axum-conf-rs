//! Helpers for telling authenticated sessions from anonymous ones.
//!
//! The OIDC authorization-code flow (`keycloak` feature) stores the access token
//! in the session under [`AUTHENTICATED_SESSION_KEY`] once a login completes.
//! Every session created before that — by the login redirect, or by the login
//! route storing its PKCE verifier — is **anonymous**.
//!
//! Custom [`SessionStore`](tower_sessions::SessionStore) implementations can use
//! [`is_authenticated`] to treat the two kinds differently (for example a shorter
//! TTL or eviction for anonymous records), and handlers can use
//! [`is_session_authenticated`] on a live [`Session`].
//!
//! The key name is a stable contract: renaming it is a breaking change.

use tower_sessions::{Session, session::Record};

/// Session key whose presence marks a session as authenticated by the OIDC
/// authorization-code flow.
pub const AUTHENTICATED_SESSION_KEY: &str = "oidc_access_token";

/// Returns `true` when a stored session record belongs to an authenticated
/// session, i.e. it holds [`AUTHENTICATED_SESSION_KEY`].
///
/// Intended for `SessionStore` implementations, which see records rather than
/// live sessions.
///
/// ```rust
/// use axum_conf::session::{AUTHENTICATED_SESSION_KEY, is_authenticated};
/// use tower_sessions::session::{Id, Record};
///
/// let mut record = Record {
///     id: Id::default(),
///     data: Default::default(),
///     expiry_date: tower_sessions::cookie::time::OffsetDateTime::now_utc(),
/// };
/// assert!(!is_authenticated(&record));
/// record.data.insert(AUTHENTICATED_SESSION_KEY.into(), "token".into());
/// assert!(is_authenticated(&record));
/// ```
#[must_use]
pub fn is_authenticated(record: &Record) -> bool {
    record.data.contains_key(AUTHENTICATED_SESSION_KEY)
}

/// Returns `true` when a live session is authenticated, i.e. it holds
/// [`AUTHENTICATED_SESSION_KEY`]. A session-store error counts as anonymous.
pub async fn is_session_authenticated(session: &Session) -> bool {
    session
        .get_value(AUTHENTICATED_SESSION_KEY)
        .await
        .ok()
        .flatten()
        .is_some()
}

/// The session lifetimes the OIDC routes apply, from `[http] session_ttl` and
/// `session_anonymous_ttl`. Inserted as a request extension next to the OIDC client.
#[cfg(feature = "keycloak")]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SessionTtls {
    /// Inactivity expiry of an authenticated session.
    pub(crate) authenticated: std::time::Duration,
    /// Inactivity expiry of the anonymous login-flow session.
    pub(crate) anonymous: std::time::Duration,
}

#[cfg(feature = "keycloak")]
impl SessionTtls {
    fn expiry(duration: std::time::Duration) -> tower_sessions::Expiry {
        let seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
        tower_sessions::Expiry::OnInactivity(tower_sessions::cookie::time::Duration::seconds(
            seconds,
        ))
    }

    /// Gives `session` the anonymous inactivity expiry.
    pub(crate) fn mark_anonymous(&self, session: &Session) {
        session.set_expiry(Some(Self::expiry(self.anonymous)));
    }

    /// Gives `session` the authenticated inactivity expiry.
    pub(crate) fn mark_authenticated(&self, session: &Session) {
        session.set_expiry(Some(Self::expiry(self.authenticated)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tower_sessions::{MemoryStore, cookie::time::OffsetDateTime, session::Id};

    fn record() -> Record {
        Record {
            id: Id::default(),
            data: Default::default(),
            expiry_date: OffsetDateTime::now_utc(),
        }
    }

    #[test]
    fn empty_record_is_anonymous() {
        assert!(!is_authenticated(&record()));
    }

    #[test]
    fn flow_state_only_record_is_anonymous() {
        let mut r = record();
        r.data.insert("oidc_pkce_verifier".into(), "v".into());
        r.data.insert("oidc_return_url".into(), "/x".into());
        assert!(!is_authenticated(&r));
    }

    #[test]
    fn record_with_access_token_is_authenticated() {
        let mut r = record();
        r.data
            .insert(AUTHENTICATED_SESSION_KEY.into(), "token".into());
        assert!(is_authenticated(&r));
    }

    #[tokio::test]
    async fn live_session_check() {
        let session = Session::new(None, Arc::new(MemoryStore::default()), None);
        assert!(!is_session_authenticated(&session).await);
        session
            .insert(AUTHENTICATED_SESSION_KEY, "token")
            .await
            .unwrap();
        assert!(is_session_authenticated(&session).await);
    }
}
