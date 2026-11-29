//! The provider credential source seam: a credential store outside
//! `auth.json` that serves one provider id's requests (for example a
//! machine-wide account store shared with other tools).
//!
//! Nothing is installed in the native product: every lookup reads
//! `auth.json`, the environment and the fallback resolver exactly as it
//! always has. The composition root installs a source, once, before any
//! session or worker starts; native crates never name the implementation.
//!
//! An installed source sits after the runtime `--api-key` override and
//! before the stored `auth.json` credential. While it reports a login
//! ([`ProviderCredentialSource::status`]) it owns the provider: its
//! credential serves every request, and a failure to produce one is the
//! provider's OAuth authentication failure rather than a fall-through to
//! a credential the source may have superseded.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock, RwLock};

use pa_types::sync::RwLockExt;

/// A credential store that serves one provider id ahead of `auth.json`.
///
/// Implementations own their own coordination: a refresh runs under the
/// store's own lock (one refresh across every process sharing the store),
/// and nothing here caches the returned credential. Methods are called
/// from synchronous auth lookups, off the async runtime's critical path;
/// [`Self::status`] must stay cheap and offline because model listings
/// and status rows call it.
pub trait ProviderCredentialSource: Send + Sync {
    /// Whether the source holds a login for the provider, without network
    /// or refresh. `None` means nothing is configured and the lookup falls
    /// through to `auth.json`.
    fn status(&self) -> Option<CredentialSourceStatus>;

    /// A usable credential, refreshed on demand under the source's own
    /// lock. May block on disk and network.
    ///
    /// # Errors
    ///
    /// [`CredentialSourceError::NotConfigured`] when the login disappeared
    /// since [`Self::status`] (the lookup falls through), otherwise
    /// [`CredentialSourceError::Unavailable`]: the provider's
    /// authentication failure.
    fn credential(&self) -> Result<SourcedCredential, CredentialSourceError>;

    /// Offered the OAuth login `auth.json` holds for the provider, once per
    /// lookup while one is there: the source may take custody of it (a
    /// one-time migration into the source's store). The offer runs under
    /// `auth.json`'s lock, on the file as it is then (never an earlier read
    /// of it), and on [`StoredLoginCustody::Adopted`] the lookup removes the
    /// entry under the same lock, so no process offers a login another one
    /// already moved (and the source may since have rotated) and the two
    /// never both refresh it; on [`StoredLoginCustody::Kept`] `auth.json`
    /// keeps it and serves it as before while the source reports no login.
    ///
    /// The default keeps every stored login. May block on disk and network
    /// (while holding `auth.json`'s lock: keep it to one custody step).
    fn adopt_stored_login(&self, login: &StoredOAuthLogin) -> StoredLoginCustody {
        let _ = login;
        StoredLoginCustody::Kept
    }

    /// `/logout` for the provider: remove the login the source serves it
    /// now. May block on disk.
    ///
    /// # Errors
    ///
    /// [`CredentialSourceError::NotConfigured`] when the source holds no
    /// login (the default: a source that cannot remove logins), otherwise
    /// [`CredentialSourceError::Unavailable`] with a secret-free reason.
    fn remove_login(&self) -> Result<RemovedLogin, CredentialSourceError> {
        Err(CredentialSourceError::NotConfigured)
    }
}

/// A login a source removed on `/logout`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedLogin {
    /// What the logout should tell the user beyond "logged out" (where the
    /// login was, what still serves the provider), without secrets.
    pub notice: Option<String>,
}

/// An OAuth login `auth.json` holds, offered to the provider's source.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredOAuthLogin {
    /// The access token.
    pub access: String,
    /// The refresh token.
    pub refresh: String,
    /// When the access token expires, epoch milliseconds.
    pub expires_ms: i64,
}

impl std::fmt::Debug for StoredOAuthLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredOAuthLogin")
            .field("expires_ms", &self.expires_ms)
            .finish_non_exhaustive()
    }
}

/// What a source did with a stored login it was offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredLoginCustody {
    /// The source holds the login (or a login of the same account it keeps
    /// instead): `auth.json`'s copy is removed.
    Adopted,
    /// The source did not take it: `auth.json` keeps it.
    Kept,
}

/// What a source reports about its login, without secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialSourceStatus {
    /// The status row's label (where the login lives).
    pub label: String,
    /// An opaque, non-secret identifier of the credential the source would
    /// serve now; it changes when the source rotates or replaces it, which
    /// clears a stale mark set against the previous one.
    pub revision: String,
}

/// A credential a source produced for one request.
#[derive(Clone, PartialEq, Eq)]
pub struct SourcedCredential {
    /// The bearer or key the provider request authenticates with.
    pub api_key: String,
    /// Request headers the source's credential needs, merged into the
    /// request's headers (after the provider's own).
    pub headers: BTreeMap<String, String>,
}

impl std::fmt::Debug for SourcedCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourcedCredential")
            .field("api_key", &"<redacted>")
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Why a source produced no credential.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CredentialSourceError {
    /// The source no longer holds a login: the lookup falls through to the
    /// next candidate.
    #[error("no login is configured")]
    NotConfigured,
    /// The login exists but no credential could be produced (refresh
    /// failed, refresh token revoked, store unreadable, network down). The
    /// message is secret-free.
    #[error("{0}")]
    Unavailable(String),
}

type Registry = RwLock<HashMap<String, Arc<dyn ProviderCredentialSource>>>;

fn registry() -> &'static Registry {
    static SOURCES: OnceLock<Registry> = OnceLock::new();
    SOURCES.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Install `source` for `provider_id`, process-wide, replacing any earlier
/// one. Called by the composition root before any session or worker
/// starts.
pub fn install_credential_source(provider_id: &str, source: Arc<dyn ProviderCredentialSource>) {
    registry()
        .write_or_recover()
        .insert(provider_id.to_string(), source);
}

/// The source installed for `provider_id`, if any.
#[must_use]
pub fn credential_source(provider_id: &str) -> Option<Arc<dyn ProviderCredentialSource>> {
    registry().read_or_recover().get(provider_id).cloned()
}

/// The provider ids with an installed source, sorted.
#[must_use]
pub fn credential_source_providers() -> Vec<String> {
    let mut providers: Vec<String> = registry().read_or_recover().keys().cloned().collect();
    providers.sort();
    providers
}
