//! Account and token persistence on top of a [`CredentialStore`].
//! Extracted from zamsse `chatgpt/storage.rs`: the data model and the "hold the lock
//! across exchange + write" discipline are kept; paths, DPAPI and the Tauri `Account`
//! command type are replaced by the store abstraction.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    credentials::{CredentialStore, LockGuard},
    error::{Error, Result},
};

pub(super) const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Credentials {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub expires_at: u64,
    pub refresh_after: Option<u64>,
    pub scopes: Vec<String>,
}

impl Credentials {
    /// Subscription (plan) usage is authorized only with both scopes.
    pub fn plan_enabled(&self) -> bool {
        [PLAN_SCOPE, "resource.invoke"]
            .iter()
            .all(|required| self.scopes.iter().any(|scope| scope == required))
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Profile {
    pub id: String,
    pub client_id: String,
    pub subject: String,
    pub email: Option<String>,
    pub credentials: Option<Credentials>,
}

/// Public view of a saved account (never contains tokens).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Account {
    pub id: String,
    pub label: String,
    pub email: Option<String>,
    pub signed_in: bool,
    /// Subscription usage is authorized for this account.
    pub plan_enabled: bool,
}

impl From<&Profile> for Account {
    fn from(profile: &Profile) -> Self {
        let suffix = profile.id.get(..8).unwrap_or(&profile.id);
        let label = profile.email.as_deref().unwrap_or("ChatGPT account");
        Self {
            id: profile.id.clone(),
            label: format!("{label} · {suffix}"),
            email: profile.email.clone(),
            signed_in: profile.credentials.is_some(),
            plan_enabled: profile
                .credentials
                .as_ref()
                .is_some_and(Credentials::plan_enabled),
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Store {
    pub host_id: String,
    pub profiles: Vec<Profile>,
}

/// Exclusive access to this application's account data.
pub(super) struct Locked {
    store: Arc<dyn CredentialStore>,
    key: String,
    _guard: LockGuard,
}

impl Locked {
    pub async fn open(store: &Arc<dyn CredentialStore>, key: &str) -> Result<Self> {
        let guard = store.lock(key).await?;
        Ok(Self {
            store: store.clone(),
            key: key.to_owned(),
            _guard: guard,
        })
    }

    pub async fn read(&self) -> Result<Option<Store>> {
        let Some(bytes) = self.store.load(&self.key).await? else {
            return Ok(None);
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| Error::Credential("the stored ChatGPT account data is invalid".into()))
    }

    /// Existing data or a new registration with a fresh host id.
    pub async fn initialize(&self) -> Result<Store> {
        if let Some(store) = self.read().await? {
            return Ok(store);
        }
        let store = Store {
            host_id: format!("urn:uuid:{}", Uuid::new_v4()),
            profiles: Vec::new(),
        };
        self.save(&store).await?;
        Ok(store)
    }

    pub async fn save(&self, store: &Store) -> Result<()> {
        let bytes = serde_json::to_vec(store)
            .map_err(|_| Error::Credential("could not encode account data".into()))?;
        self.store.save(&self.key, &bytes).await
    }
}
