//! A bounded in-memory session store.
//!
//! `tower_sessions::MemoryStore` has no size limit and only drops an expired
//! record when it is loaded again, so anonymous visitors (crawlers, abandoned
//! logins) can grow it without bound. This store:
//!
//! - caps the number of **anonymous** records (those without the authenticated
//!   marker, see [`crate::session::is_authenticated`]): when a new anonymous
//!   record would exceed the cap, expired records are purged and then the
//!   anonymous record closest to expiry is evicted. Authenticated records are
//!   never evicted;
//! - sweeps expired records periodically ([`BoundedMemoryStore::delete_expired`]).

use async_trait::async_trait;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
};
use tower_sessions::{
    SessionStore,
    cookie::time::OffsetDateTime,
    session::{Id, Record},
    session_store,
};

#[derive(Debug, Default)]
struct Inner {
    records: HashMap<Id, Record>,
    /// Ids of the anonymous records in `records`.
    anonymous: HashSet<Id>,
}

impl Inner {
    fn remove(&mut self, id: &Id) {
        self.records.remove(id);
        self.anonymous.remove(id);
    }

    fn purge_expired(&mut self, now: OffsetDateTime) {
        let expired: Vec<Id> = self
            .records
            .iter()
            .filter(|(_, r)| r.expiry_date <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            self.remove(&id);
        }
    }

    /// Evicts the anonymous record closest to expiry.
    fn evict_one_anonymous(&mut self) {
        let oldest = self
            .anonymous
            .iter()
            .filter_map(|id| self.records.get(id).map(|r| (r.expiry_date, *id)))
            .min_by_key(|(expiry, _)| *expiry)
            .map(|(_, id)| id);
        if let Some(id) = oldest {
            self.remove(&id);
        }
    }
}

/// In-memory session store with a cap on anonymous records.
#[derive(Debug, Clone)]
pub(crate) struct BoundedMemoryStore {
    inner: Arc<Mutex<Inner>>,
    max_anonymous: Option<usize>,
}

impl BoundedMemoryStore {
    /// Creates a store; `None` means no cap.
    pub(crate) fn new(max_anonymous: Option<usize>) -> Self {
        Self {
            inner: Arc::default(),
            max_anonymous,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Removes every expired record.
    pub(crate) fn delete_expired(&self) {
        self.lock().purge_expired(OffsetDateTime::now_utc());
    }

    #[cfg(test)]
    fn counts(&self) -> (usize, usize) {
        let inner = self.lock();
        (inner.records.len(), inner.anonymous.len())
    }
}

#[async_trait]
impl SessionStore for BoundedMemoryStore {
    async fn create(&self, record: &mut Record) -> session_store::Result<()> {
        let mut inner = self.lock();
        while inner.records.contains_key(&record.id) {
            record.id = Id::default();
        }
        let anonymous = !crate::session::is_authenticated(record);
        if anonymous && let Some(max) = self.max_anonymous {
            if inner.anonymous.len() >= max {
                inner.purge_expired(OffsetDateTime::now_utc());
            }
            while inner.anonymous.len() >= max && !inner.anonymous.is_empty() {
                inner.evict_one_anonymous();
            }
        }
        if anonymous {
            inner.anonymous.insert(record.id);
        }
        inner.records.insert(record.id, record.clone());
        Ok(())
    }

    async fn save(&self, record: &Record) -> session_store::Result<()> {
        let mut inner = self.lock();
        if crate::session::is_authenticated(record) {
            inner.anonymous.remove(&record.id);
        } else {
            inner.anonymous.insert(record.id);
        }
        inner.records.insert(record.id, record.clone());
        Ok(())
    }

    async fn load(&self, session_id: &Id) -> session_store::Result<Option<Record>> {
        let mut inner = self.lock();
        match inner.records.get(session_id) {
            Some(record) if record.expiry_date > OffsetDateTime::now_utc() => {
                Ok(Some(record.clone()))
            }
            Some(_) => {
                inner.remove(session_id);
                Ok(None)
            }
            None => Ok(None),
        }
    }

    async fn delete(&self, session_id: &Id) -> session_store::Result<()> {
        self.lock().remove(session_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::AUTHENTICATED_SESSION_KEY;
    use tower_sessions::cookie::time::Duration;

    fn record(ttl_secs: i64, authenticated: bool) -> Record {
        let mut data = HashMap::new();
        if authenticated {
            data.insert(AUTHENTICATED_SESSION_KEY.to_string(), "token".into());
        } else {
            data.insert("oidc_pkce_verifier".to_string(), "v".into());
        }
        Record {
            id: Id::default(),
            data,
            expiry_date: OffsetDateTime::now_utc() + Duration::seconds(ttl_secs),
        }
    }

    #[tokio::test]
    async fn anonymous_records_are_capped_by_evicting_the_oldest() {
        let store = BoundedMemoryStore::new(Some(2));
        let mut first = record(10, false);
        let mut second = record(20, false);
        let mut third = record(30, false);
        store.create(&mut first).await.unwrap();
        store.create(&mut second).await.unwrap();
        store.create(&mut third).await.unwrap();
        assert_eq!(store.counts(), (2, 2));
        // The one closest to expiry was evicted.
        assert!(store.load(&first.id).await.unwrap().is_none());
        assert!(store.load(&third.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn authenticated_records_are_never_evicted() {
        let store = BoundedMemoryStore::new(Some(1));
        let mut authed = record(1, true);
        store.create(&mut authed).await.unwrap();
        for _ in 0..5 {
            store.create(&mut record(100, false)).await.unwrap();
        }
        assert_eq!(store.counts(), (2, 1));
        assert!(store.load(&authed.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn expired_records_are_purged_before_evicting() {
        let store = BoundedMemoryStore::new(Some(2));
        let mut expired = record(-1, false);
        let mut live = record(100, false);
        store.create(&mut expired).await.unwrap();
        store.create(&mut live).await.unwrap();
        store.create(&mut record(50, false)).await.unwrap();
        // The expired record went first; `live` survived.
        assert!(store.load(&live.id).await.unwrap().is_some());
        assert_eq!(store.counts(), (2, 2));
    }

    #[tokio::test]
    async fn save_tracks_authentication_changes() {
        let store = BoundedMemoryStore::new(Some(10));
        let mut r = record(100, false);
        store.create(&mut r).await.unwrap();
        assert_eq!(store.counts(), (1, 1));
        r.data
            .insert(AUTHENTICATED_SESSION_KEY.to_string(), "token".into());
        store.save(&r).await.unwrap();
        assert_eq!(store.counts(), (1, 0));
    }

    #[tokio::test]
    async fn unlimited_store_and_sweep() {
        let store = BoundedMemoryStore::new(None);
        for _ in 0..50 {
            store.create(&mut record(-1, false)).await.unwrap();
        }
        store.create(&mut record(100, true)).await.unwrap();
        assert_eq!(store.counts(), (51, 50));
        store.delete_expired();
        assert_eq!(store.counts(), (1, 0));
    }

    #[tokio::test]
    async fn expired_record_is_not_loaded() {
        let store = BoundedMemoryStore::new(None);
        let mut r = record(-1, true);
        store.create(&mut r).await.unwrap();
        assert!(store.load(&r.id).await.unwrap().is_none());
        assert_eq!(store.counts(), (0, 0));
    }
}
