//! Tenants and their API keys (`settings.tenants_file`, default
//! `tenants.yaml`), managed from the web UI.
//!
//! A request carrying a tenant's key (`Authorization: Bearer <key>` or
//! `X-Api-Key: <key>`) queues under the tenant's name, whatever `X-User-ID`
//! it sends. Requests with no key or an unknown one fall back to `X-User-ID`
//! exactly as before, so a deployment without tenants behaves unchanged.
//!
//! Keys are stored in plaintext so an operator can look one up again later;
//! the file should be readable by the proxy only. Every mutation is written
//! to a temporary file and renamed over the old one, and the in-memory state
//! only changes once that write succeeded.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::auth::constant_time_eq;

pub const DEFAULT_TENANTS_FILE: &str = "tenants.yaml";

const MIN_KEY_LEN: usize = 8;
const MAX_KEY_LEN: usize = 256;
const MAX_NAME_LEN: usize = 64;
const MAX_TEXT_LEN: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKey {
    /// Generated at load when a hand-written file leaves it out.
    #[serde(default)]
    pub id: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// Keep this key's log entries but store no request/response text for the
    /// requests it sends (see [`Tenant::redact_log`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redact_log: bool,
    #[serde(default, skip_serializing_if = "is_zero_ms")]
    pub created_at_ms: u64,
}

/// A key in a hand-written file: the bare key string, or the full form.
#[derive(Deserialize)]
#[serde(untagged)]
enum KeySpec {
    Bare(String),
    Full(ApiKey),
}

fn de_keys<'de, D>(d: D) -> Result<Vec<ApiKey>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let specs = Vec::<KeySpec>::deserialize(d)?;
    Ok(specs
        .into_iter()
        .map(|spec| match spec {
            KeySpec::Bare(key) => ApiKey {
                id: String::new(),
                key,
                label: String::new(),
                redact_log: false,
                created_at_ms: 0,
            },
            KeySpec::Full(k) => k,
        })
        .collect())
}

pub(crate) fn is_zero_ms(v: &u64) -> bool {
    *v == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tenant {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    /// Log entries stay, but no request/response body text is stored for
    /// requests this tenant sends (and none for its keys' requests either — a
    /// key can only turn capture off, never re-enable it).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redact_log: bool,
    #[serde(default, skip_serializing_if = "is_zero_ms")]
    pub created_at_ms: u64,
    #[serde(default, deserialize_with = "de_keys", skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<ApiKey>,
}

#[derive(Default, Serialize, Deserialize)]
struct TenantsFile {
    /// Written as `tenants:`; old stores (pre-rename `clients.yaml`) carry
    /// `clients:` and still load through the alias.
    #[serde(default, alias = "clients")]
    tenants: Vec<Tenant>,
}

/// A key as the web UI lists it: the stored key plus when it last
/// identified a request (in memory only, so `0` after a restart).
#[derive(Serialize)]
pub struct KeyView {
    #[serde(flatten)]
    pub key: ApiKey,
    pub last_used_ms: u64,
}

#[derive(Serialize)]
pub struct TenantView {
    pub name: String,
    pub note: String,
    pub disabled: bool,
    pub redact_log: bool,
    pub created_at_ms: u64,
    pub keys: Vec<KeyView>,
}

/// Who a request's API key belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub tenant: String,
    pub disabled: bool,
    /// True when body-text capture is off for this request: the tenant's flag
    /// or the key's own flag (`ApiKey::redact_log`).
    pub redact_log: bool,
    /// The key that matched (id and label; for metrics, never the secret).
    pub key_id: String,
    pub key_label: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StoreError {
    Invalid(String),
    NotFound(String),
    Conflict(String),
    Io(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Invalid(m)
            | StoreError::NotFound(m)
            | StoreError::Conflict(m)
            | StoreError::Io(m) => f.write_str(m),
        }
    }
}

/// Changes to a tenant; `None` leaves a field as it is.
#[derive(Default, Deserialize)]
pub struct TenantPatch {
    pub name: Option<String>,
    pub note: Option<String>,
    pub disabled: Option<bool>,
    pub redact_log: Option<bool>,
}

pub struct TenantStore {
    /// `None` keeps the store in memory only (tests).
    path: Option<PathBuf>,
    tenants: Vec<Tenant>,
    /// Key id → epoch ms of the last request it identified.
    last_used: HashMap<String, u64>,
    /// Enrol `<tenant>:<label>` keys on first use (see [`Self::autopin`]).
    /// Set from `settings.label_autopin` by `settings::apply`.
    label_autopin: bool,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("OS random number generator unavailable");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// A fresh API key: `omq-` and 128 bits of randomness.
pub fn generate_key() -> String {
    format!("omq-{}", random_hex(16))
}

/// Tenant names become queue user ids, so they stay short and plain.
pub fn validate_name(name: &str) -> Result<(), StoreError> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(StoreError::Invalid(format!(
            "tenant name must be 1–{MAX_NAME_LEN} characters of letters, digits, '.', '_' or '-'"
        )))
    }
}

/// Keys travel in an HTTP header, so: printable ASCII, no whitespace.
pub fn validate_key(key: &str) -> Result<(), StoreError> {
    let ok = (MIN_KEY_LEN..=MAX_KEY_LEN).contains(&key.len())
        && key.bytes().all(|b| b.is_ascii_graphic());
    if ok {
        Ok(())
    } else {
        Err(StoreError::Invalid(format!(
            "key must be {MIN_KEY_LEN}–{MAX_KEY_LEN} printable ASCII characters with no whitespace"
        )))
    }
}

fn clip(text: &str) -> String {
    text.trim().chars().take(MAX_TEXT_LEN).collect()
}

impl TenantStore {
    /// An empty store that is never written to disk.
    pub fn in_memory() -> Self {
        Self {
            path: None,
            tenants: Vec::new(),
            last_used: HashMap::new(),
            label_autopin: false,
        }
    }

    /// Switch label autopin on or off (`settings.label_autopin`).
    pub fn set_label_autopin(&mut self, on: bool) {
        self.label_autopin = on;
    }

    /// Load the store from `path`; a missing file is an empty store. A file
    /// that exists but cannot be parsed is an error: starting with an empty
    /// store would overwrite every key on the first change.
    ///
    /// One-time upgrade: when `path` is the default `tenants.yaml`, it does
    /// not exist yet and a plain `clients.yaml` sits beside it, the old store
    /// is renamed to the new name and the rename is logged. An explicit
    /// non-default path is never guessed at.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        migrate_legacy_clients_file(&path);
        let mut tenants = match read_store_or_migrate::<TenantsFile>(&path)? {
            Some(f) => f.tenants,
            None => Vec::new(),
        };
        for c in &mut tenants {
            for k in &mut c.keys {
                if k.id.is_empty() {
                    k.id = format!("k{}", random_hex(6));
                }
            }
        }
        Ok(Self {
            path: Some(path),
            tenants,
            last_used: HashMap::new(),
            label_autopin: false,
        })
    }

    /// Whether no tenant is registered at all (the admin gate asks this).
    pub fn is_empty(&self) -> bool {
        self.tenants.is_empty()
    }

    pub fn len(&self) -> usize {
        self.tenants.len()
    }

    /// Find the tenant owning `key`. Every stored key is compared in constant
    /// time, so the lookup does not reveal how much of a key matched. A miss
    /// may still enrol the key under label autopin (see [`Self::autopin`]).
    pub fn resolve(&mut self, key: &str) -> Option<Resolved> {
        let mut found = None;
        for c in &self.tenants {
            for k in &c.keys {
                if constant_time_eq(&k.key, key) && found.is_none() {
                    found = Some((
                        k.id.clone(),
                        k.label.clone(),
                        c.name.clone(),
                        c.disabled,
                        c.redact_log || k.redact_log,
                    ));
                }
            }
        }
        let (key_id, key_label, tenant, disabled, redact_log) = match found {
            Some(hit) => hit,
            None => return self.autopin(key),
        };
        self.last_used.insert(key_id.clone(), now_ms());
        Some(Resolved {
            tenant,
            disabled,
            redact_log,
            key_id,
            key_label,
        })
    }

    /// Label autopin (`settings.label_autopin`, off by default): a presented
    /// key that no tenant owns, shaped `<tenant>:<label>` with `<tenant>` an
    /// enabled registered tenant and `<label>` non-empty, is enrolled as that
    /// tenant's key — the presented string is the key, the rest the label —
    /// and saved at once. An exact stored key always wins (this runs only on
    /// a miss), so the pattern never reinterprets an owned key. A disabled
    /// tenant is never enrolled: blocking must not undo itself. A write
    /// failure enrols nothing and resolves as unknown — serving on a key that
    /// did not persist would hand out an unmanaged secret.
    fn autopin(&mut self, key: &str) -> Option<Resolved> {
        if !self.label_autopin {
            return None;
        }
        let (tenant, label) = key.split_once(':')?;
        let label = clip(label);
        if tenant.is_empty() || label.is_empty() {
            return None;
        }
        let idx = self
            .tenants
            .iter()
            .position(|c| c.name == tenant && !c.disabled)?;
        validate_key(key).ok()?;
        let new_key = ApiKey {
            id: format!("k{}", random_hex(6)),
            key: key.to_string(),
            label,
            redact_log: false,
            created_at_ms: now_ms(),
        };
        let mut next = self.tenants.clone();
        next[idx].keys.push(new_key.clone());
        if self.commit(next).is_err() {
            tracing::warn!("label autopin could not save the new key for {tenant}");
            return None;
        }
        let redact_log = self.tenants[idx].redact_log;
        self.last_used.insert(new_key.id.clone(), now_ms());
        tracing::info!("label autopin: enrolled key '{}' for tenant {tenant}", new_key.label);
        Some(Resolved {
            tenant: tenant.to_string(),
            disabled: false,
            redact_log,
            key_id: new_key.id,
            key_label: new_key.label,
        })
    }

    pub fn list(&self) -> Vec<TenantView> {
        self.tenants
            .iter()
            .map(|c| TenantView {
                name: c.name.clone(),
                note: c.note.clone(),
                disabled: c.disabled,
                redact_log: c.redact_log,
                created_at_ms: c.created_at_ms,
                keys: c
                    .keys
                    .iter()
                    .map(|k| KeyView {
                        key: k.clone(),
                        last_used_ms: self.last_used.get(&k.id).copied().unwrap_or(0),
                    })
                    .collect(),
            })
            .collect()
    }

    /// Whether `name` is a registered tenant. Registered names are reserved:
    /// only a request presenting one of the tenant's keys may queue under it.
    pub fn is_registered(&self, name: &str) -> bool {
        self.tenants.iter().any(|c| c.name == name)
    }

    /// True only for a registered tenant that is disabled.
    pub fn is_disabled(&self, name: &str) -> bool {
        self.tenants.iter().any(|c| c.name == name && c.disabled)
    }

    pub fn names(&self) -> Vec<String> {
        self.tenants.iter().map(|c| c.name.clone()).collect()
    }

    pub fn disabled_names(&self) -> Vec<String> {
        self.tenants
            .iter()
            .filter(|c| c.disabled)
            .map(|c| c.name.clone())
            .collect()
    }

    pub fn set_disabled(&mut self, name: &str, disabled: bool) -> Result<(), StoreError> {
        self.update_tenant(
            name,
            TenantPatch {
                disabled: Some(disabled),
                ..Default::default()
            },
        )
    }

    pub fn create_tenant(&mut self, name: &str, note: &str) -> Result<(), StoreError> {
        let name = name.trim();
        validate_name(name)?;
        if self.tenants.iter().any(|c| c.name == name) {
            return Err(StoreError::Conflict(format!(
                "tenant '{name}' already exists"
            )));
        }
        let mut next = self.tenants.clone();
        next.push(Tenant {
            name: name.to_string(),
            note: clip(note),
            disabled: false,
            redact_log: false,
            created_at_ms: now_ms(),
            keys: Vec::new(),
        });
        self.commit(next)
    }

    pub fn update_tenant(&mut self, name: &str, patch: TenantPatch) -> Result<(), StoreError> {
        let mut next = self.tenants.clone();
        let idx = Self::tenant_idx(&next, name)?;
        if let Some(new_name) = patch.name.as_deref().map(str::trim)
            && new_name != name
        {
            validate_name(new_name)?;
            if next.iter().any(|c| c.name == new_name) {
                return Err(StoreError::Conflict(format!(
                    "tenant '{new_name}' already exists"
                )));
            }
            next[idx].name = new_name.to_string();
        }
        if let Some(note) = patch.note {
            next[idx].note = clip(&note);
        }
        if let Some(disabled) = patch.disabled {
            next[idx].disabled = disabled;
        }
        if let Some(redact_log) = patch.redact_log {
            next[idx].redact_log = redact_log;
        }
        self.commit(next)
    }

    pub fn delete_tenant(&mut self, name: &str) -> Result<(), StoreError> {
        let mut next = self.tenants.clone();
        let idx = Self::tenant_idx(&next, name)?;
        next.remove(idx);
        self.commit(next)
    }

    /// Add a key to `tenant`: the given one, or a generated one when `key` is
    /// `None`. Keys are unique across all tenants.
    pub fn add_key(
        &mut self,
        tenant: &str,
        key: Option<&str>,
        label: &str,
        redact_log: bool,
    ) -> Result<ApiKey, StoreError> {
        let key = match key.map(str::trim) {
            Some(k) => {
                validate_key(k)?;
                k.to_string()
            }
            None => generate_key(),
        };
        if self
            .tenants
            .iter()
            .flat_map(|c| &c.keys)
            .any(|k| k.key == key)
        {
            return Err(StoreError::Conflict(
                "that key is already assigned to a tenant".into(),
            ));
        }
        let mut next = self.tenants.clone();
        let idx = Self::tenant_idx(&next, tenant)?;
        let new_key = ApiKey {
            id: format!("k{}", random_hex(6)),
            key,
            label: clip(label),
            redact_log,
            created_at_ms: now_ms(),
        };
        next[idx].keys.push(new_key.clone());
        self.commit(next)?;
        Ok(new_key)
    }

    pub fn delete_key(&mut self, id: &str) -> Result<(), StoreError> {
        let mut next = self.tenants.clone();
        Self::take_key(&mut next, id)?;
        self.commit(next)?;
        self.last_used.remove(id);
        Ok(())
    }

    /// Change a key's label and/or its capture switch; `None` leaves that field
    /// as it is. The key string and its owner never change — a key moves by
    /// deleting it and handing out a new one.
    pub fn update_key(
        &mut self,
        id: &str,
        label: Option<&str>,
        redact_log: Option<bool>,
    ) -> Result<(), StoreError> {
        let mut next = self.tenants.clone();
        let mut hit = false;
        for c in &mut next {
            for k in &mut c.keys {
                if k.id == id {
                    if let Some(label) = label {
                        k.label = clip(label);
                    }
                    if let Some(redact_log) = redact_log {
                        k.redact_log = redact_log;
                    }
                    hit = true;
                }
            }
        }
        if !hit {
            return Err(StoreError::NotFound(format!("no key '{id}'")));
        }
        self.commit(next)
    }

    fn tenant_idx(tenants: &[Tenant], name: &str) -> Result<usize, StoreError> {
        tenants
            .iter()
            .position(|c| c.name == name)
            .ok_or_else(|| StoreError::NotFound(format!("no tenant '{name}'")))
    }

    fn take_key(tenants: &mut [Tenant], id: &str) -> Result<ApiKey, StoreError> {
        for c in tenants.iter_mut() {
            if let Some(pos) = c.keys.iter().position(|k| k.id == id) {
                return Ok(c.keys.remove(pos));
            }
        }
        Err(StoreError::NotFound(format!("no key '{id}'")))
    }

    /// Persist `next`, then make it the live state.
    fn commit(&mut self, next: Vec<Tenant>) -> Result<(), StoreError> {
        if let Some(path) = &self.path {
            write_atomic(path, &next)
                .map_err(|e| StoreError::Io(format!("cannot save {}: {e}", path.display())))?;
        }
        self.tenants = next;
        Ok(())
    }
}

fn write_atomic(path: &Path, tenants: &[Tenant]) -> std::io::Result<()> {
    write_store_atomic(
        path,
        &TenantsFile {
            tenants: tenants.to_vec(),
        },
    )
}

/// Rename a pre-rename `clients.yaml` over the default `tenants.yaml` path
/// once (see [`TenantStore::load`]). Best effort: any error just leaves the
/// old file where it is and the store starts empty, as before.
fn migrate_legacy_clients_file(path: &Path) {
    if path.file_name().and_then(|n| n.to_str()) != Some(DEFAULT_TENANTS_FILE) {
        return;
    }
    if path.exists() {
        return;
    }
    let dir = path.parent().unwrap_or(Path::new(""));
    let mut legacy = dir.join("clients.yaml");
    if !legacy.is_file() && dir.as_os_str().is_empty() {
        legacy = Path::new("clients.yaml").to_path_buf();
    }
    if !legacy.is_file() {
        return;
    }
    match fs::rename(&legacy, path) {
        Ok(()) => tracing::info!(
            "Renamed {} to {} (old client store name; new name tenants.yaml)",
            legacy.display(),
            path.display()
        ),
        Err(e) => tracing::warn!(
            "Could not rename {} to {}: {e}",
            legacy.display(),
            path.display()
        ),
    }
}

/// Read a YAML store; `None` when there is no file at all. When the YAML file
/// is missing but a `.json` sibling exists (stores were JSON before this
/// format change), the JSON is parsed, written back as YAML, and renamed to
/// `.json.bak`. Shared with the model-policy store.
pub(crate) fn read_store_or_migrate<T: DeserializeOwned + Serialize>(
    path: &Path,
) -> Result<Option<T>, String> {
    match fs::read_to_string(path) {
        Ok(text) => {
            return serde_yaml::from_str::<T>(&text)
                .map(Some)
                .map_err(|e| format!("cannot parse {}: {e}", path.display()));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    }
    let is_yaml = matches!(path.extension().and_then(|e| e.to_str()), Some("yaml") | Some("yml"));
    let json = path.with_extension("json");
    if !is_yaml || !json.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(&json).map_err(|e| format!("cannot read {}: {e}", json.display()))?;
    let value: T =
        serde_json::from_str(&text).map_err(|e| format!("cannot parse {}: {e}", json.display()))?;
    write_store_atomic(path, &value).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    let bak = json.with_extension("json.bak");
    fs::rename(&json, &bak).map_err(|e| format!("cannot rename {}: {e}", json.display()))?;
    tracing::info!("Migrated {} to {} (old file kept as {})", json.display(), path.display(), bak.display());
    Ok(Some(value))
}

/// Write `value` as YAML to `path`: a temporary file, synced, then renamed
/// over the old one, so a crash never leaves a half-written file. Owner-only,
/// since these stores hold credentials and policy.
pub(crate) fn write_store_atomic<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let body = serde_yaml::to_string(value).map_err(std::io::Error::other)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        // A leftover temp file is removed first so the mode applies (it is
        // only set on creation).
        let _ = fs::remove_file(&tmp);
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with(name: &str, key: &str) -> TenantStore {
        let mut s = TenantStore::in_memory();
        s.create_tenant(name, "").unwrap();
        s.add_key(name, Some(key), "", false).unwrap();
        s
    }

    #[test]
    fn resolve_finds_owner_and_records_use() {
        let mut s = store_with("alice", "alice-key-123");
        let r = s.resolve("alice-key-123").unwrap();
        assert_eq!(r.tenant, "alice");
        assert!(!r.disabled);
        assert!(s.list()[0].keys[0].last_used_ms > 0);
        assert_eq!(s.resolve("alice-key-12"), None);
        assert_eq!(s.resolve("nope"), None);
    }

    #[test]
    fn disabled_tenant_still_resolves_as_disabled() {
        let mut s = store_with("bob", "bob-key-0001");
        s.update_tenant(
            "bob",
            TenantPatch {
                disabled: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(s.resolve("bob-key-0001").unwrap().disabled);
    }

    fn autopin_store(name: &str) -> TenantStore {
        let mut s = TenantStore::in_memory();
        s.create_tenant(name, "").unwrap();
        s.set_label_autopin(true);
        s
    }

    #[test]
    fn autopin_off_by_default() {
        let mut s = TenantStore::in_memory();
        s.create_tenant("alice", "").unwrap();
        assert_eq!(s.resolve("alice:laptop"), None);
        assert_eq!(s.list()[0].keys.len(), 0);
    }

    #[test]
    fn autopin_enrolls_tenant_label_key() {
        let mut s = autopin_store("alice");
        let r = s.resolve("alice:laptop").unwrap();
        assert_eq!(r.tenant, "alice");
        assert!(!r.disabled);
        assert_eq!(r.key_label, "laptop");
        // Enrolled once; the second use resolves by exact match on the same id.
        let again = s.resolve("alice:laptop").unwrap();
        assert_eq!(again.key_id, r.key_id);
        assert_eq!(s.list()[0].keys.len(), 1);
        assert_eq!(s.list()[0].keys[0].key.key, "alice:laptop");
        assert!(s.list()[0].keys[0].last_used_ms > 0);
        // The tenant's own redact flag covers the new key like any other.
        s.update_tenant(
            "alice",
            TenantPatch {
                redact_log: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(s.resolve("alice:laptop").unwrap().redact_log);
    }

    #[test]
    fn autopin_exact_match_beats_prefix() {
        let mut s = autopin_store("alice");
        s.create_tenant("bob", "").unwrap();
        // bob owns a key that happens to read like alice's autopin shape.
        s.add_key("bob", Some("alice:hijack"), "", false).unwrap();
        assert_eq!(s.resolve("alice:hijack").unwrap().tenant, "bob");
        assert_eq!(s.list()[0].keys.len(), 0); // alice was not enrolled
    }

    #[test]
    fn autopin_unknown_or_empty_shape_resolves_unknown() {
        let mut s = autopin_store("alice");
        assert_eq!(s.resolve("mallory:laptop"), None); // unknown prefix
        assert_eq!(s.resolve("alice:"), None); // empty label
        assert_eq!(s.resolve("alice:   "), None); // blank label clips to empty
        assert_eq!(s.resolve("alice"), None); // no colon at all
        // A label may contain further colons; the rest is kept verbatim.
        assert_eq!(
            s.resolve("alice:work:laptop").unwrap().key_label,
            "work:laptop"
        );
    }

    #[test]
    fn autopin_skips_disabled_tenant() {
        let mut s = autopin_store("bob");
        s.set_disabled("bob", true).unwrap();
        assert_eq!(s.resolve("bob:phone"), None);
        assert_eq!(s.list()[0].keys.len(), 0);
    }

    #[test]
    fn autopin_rejects_invalid_key() {
        let mut s = autopin_store("alice");
        assert_eq!(s.resolve("a:b"), None); // under MIN_KEY_LEN
        assert_eq!(s.resolve("alice: has space"), None); // whitespace
        assert_eq!(s.list()[0].keys.len(), 0);
    }

    #[test]
    fn autopin_persists_new_key() {
        let dir = std::env::temp_dir().join(format!("omq-tenants-autopin-{}", random_hex(6)));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tenants.yaml");
        let mut s = TenantStore::load(&path).unwrap();
        s.create_tenant("alice", "").unwrap();
        s.set_label_autopin(true);
        assert!(s.resolve("alice:laptop").is_some());

        let mut again = TenantStore::load(&path).unwrap();
        let r = again.resolve("alice:laptop").unwrap();
        assert_eq!(r.tenant, "alice");
        assert_eq!(r.key_label, "laptop");
        // With autopin off the persisted key still resolves (exact match).
        again.set_label_autopin(false);
        assert_eq!(again.resolve("alice:laptop").unwrap().tenant, "alice");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A store that cannot be written enrols nothing: the request resolves as
    /// unknown rather than running on a secret no file holds.
    #[cfg(unix)]
    #[test]
    fn autopin_write_failure_enrols_nothing() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return; // a read-only directory does not stop root
        }
        let dir = std::env::temp_dir().join(format!("omq-tenants-io-{}", random_hex(6)));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tenants.yaml");
        let mut s = TenantStore::load(&path).unwrap();
        s.create_tenant("alice", "").unwrap();
        s.set_label_autopin(true);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let outcome = s.resolve("alice:laptop");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(outcome, None);
        assert_eq!(s.list()[0].keys.len(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_bad_names_and_keys() {
        let mut s = TenantStore::in_memory();
        assert!(matches!(
            s.create_tenant("", ""),
            Err(StoreError::Invalid(_))
        ));
        assert!(matches!(
            s.create_tenant("has space", ""),
            Err(StoreError::Invalid(_))
        ));
        assert!(matches!(
            s.create_tenant(&"x".repeat(65), ""),
            Err(StoreError::Invalid(_))
        ));
        s.create_tenant("ok.name_1-2", "").unwrap();
        assert!(matches!(
            s.add_key("ok.name_1-2", Some("short"), "", false),
            Err(StoreError::Invalid(_))
        ));
        assert!(matches!(
            s.add_key("ok.name_1-2", Some("has a space"), "", false),
            Err(StoreError::Invalid(_))
        ));
        assert!(matches!(
            s.add_key("missing", Some("long-enough-key"), "", false),
            Err(StoreError::NotFound(_))
        ));
    }

    #[test]
    fn keys_and_names_are_unique() {
        let mut s = store_with("alice", "shared-key-1");
        assert!(matches!(
            s.create_tenant("alice", ""),
            Err(StoreError::Conflict(_))
        ));
        s.create_tenant("bob", "").unwrap();
        assert!(matches!(
            s.add_key("bob", Some("shared-key-1"), "", false),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            s.update_tenant(
                "bob",
                TenantPatch {
                    name: Some("alice".into()),
                    ..Default::default()
                }
            ),
            Err(StoreError::Conflict(_))
        ));
    }

    #[test]
    fn generated_keys_are_valid_and_distinct() {
        let mut s = TenantStore::in_memory();
        s.create_tenant("c", "").unwrap();
        let a = s.add_key("c", None, "a", false).unwrap();
        let b = s.add_key("c", None, "b", false).unwrap();
        assert!(a.key.starts_with("omq-") && a.key.len() == 36);
        assert_ne!(a.key, b.key);
        assert_ne!(a.id, b.id);
        validate_key(&a.key).unwrap();
    }

    #[test]
    fn capture_switch_or_between_tenant_and_key() {
        let mut s = store_with("alice", "alice-key-123");
        let kid = s.list()[0].keys[0].key.id.clone();
        assert!(!s.resolve("alice-key-123").unwrap().redact_log);

        // A key can switch its own capture off.
        s.update_key(&kid, None, Some(true)).unwrap();
        assert!(s.resolve("alice-key-123").unwrap().redact_log);

        // The tenant switches it for every key it owns, and un-setting the key
        // does not re-enable it against the tenant.
        s.update_tenant(
            "alice",
            TenantPatch { redact_log: Some(true), ..Default::default() },
        )
        .unwrap();
        s.update_key(&kid, None, Some(false)).unwrap();
        assert!(s.resolve("alice-key-123").unwrap().redact_log);

        // Only the tenant back off: capture is on again.
        s.update_tenant(
            "alice",
            TenantPatch { redact_log: Some(false), ..Default::default() },
        )
        .unwrap();
        assert!(!s.resolve("alice-key-123").unwrap().redact_log);
        assert!(!serde_yaml::to_string(&s.list()[0].keys[0].key).unwrap().contains("redact_log"));
    }

    #[test]
    fn delete_key_and_keep_its_owner() {
        let mut s = store_with("alice", "moving-key-1");
        s.create_tenant("bob", "").unwrap();
        let id = s.list()[0].keys[0].key.id.clone();
        s.delete_key(&id).unwrap();
        assert_eq!(s.resolve("moving-key-1"), None);
        assert!(matches!(s.delete_key(&id), Err(StoreError::NotFound(_))));
    }

    #[test]
    fn rename_keeps_keys() {
        let mut s = store_with("old", "rename-key-1");
        s.update_tenant(
            "old",
            TenantPatch {
                name: Some("new".into()),
                note: Some("  hello ".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s.resolve("rename-key-1").unwrap().tenant, "new");
        assert_eq!(s.list()[0].note, "hello");
    }

    #[test]
    fn registration_and_disable() {
        let mut s = store_with("alice", "alice-key-123");
        s.create_tenant("bob", "").unwrap();
        assert!(s.is_registered("alice") && !s.is_registered("carol"));
        assert!(!s.is_disabled("alice") && !s.is_disabled("carol"));
        s.set_disabled("alice", true).unwrap();
        assert!(s.is_disabled("alice"));
        assert_eq!(s.disabled_names(), vec!["alice".to_string()]);
    }

    #[test]
    fn legacy_priority_flags_load_and_are_dropped() {
        let dir = std::env::temp_dir().join(format!("omq-tenants-{}", random_hex(6)));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tenants.yaml");
        fs::write(
            &path,
            "tenants:\n- name: alice\n  vip: true\n  boost: false\n  keys:\n  - legacy-key-1\n",
        )
        .unwrap();
        let mut s = TenantStore::load(&path).unwrap();
        assert_eq!(s.resolve("legacy-key-1").unwrap().tenant, "alice");
        // Saving again drops the stale flags from the file.
        s.set_disabled("alice", true).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("vip") && !saved.contains("boost"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn persists_round_trip_and_refuses_corrupt_file() {
        let dir = std::env::temp_dir().join(format!("omq-tenants-{}", random_hex(6)));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tenants.yaml");

        let mut s = TenantStore::load(&path).unwrap();
        assert_eq!(s.len(), 0);
        s.create_tenant("alice", "note").unwrap();
        s.add_key("alice", Some("persisted-key"), "laptop", false).unwrap();

        let mut again = TenantStore::load(&path).unwrap();
        assert_eq!(again.resolve("persisted-key").unwrap().tenant, "alice");
        assert_eq!(again.list()[0].keys[0].key.label, "laptop");
        assert!(!dir.join("tenants.yaml.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        fs::write(&path, "{ not yaml").unwrap();
        assert!(TenantStore::load(&path).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A hand-written file: bare key strings, no ids or timestamps.
    #[test]
    fn hand_written_yaml_gets_usable_ids() {
        let dir = std::env::temp_dir().join(format!("omq-tenants-hw-{}", random_hex(6)));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tenants.yaml");
        fs::write(
            &path,
            "tenants:\n  - name: dm\n    keys:\n      - omq-handwritten-key\n      - { key: omq-labeled-key, label: laptop }\n  - name: idle\n",
        )
        .unwrap();
        let mut s = TenantStore::load(&path).unwrap();
        assert_eq!(s.resolve("omq-handwritten-key").unwrap().tenant, "dm");
        assert_eq!(s.resolve("omq-labeled-key").unwrap().tenant, "dm");
        assert!(s.list()[0].keys.iter().all(|k| !k.key.id.is_empty()));
        // A change persists the store with full detail; the file still loads.
        s.add_key("idle", Some("idle-key-1234"), "", false).unwrap();
        assert!(TenantStore::load(&path).is_ok());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A `clients.yaml` sitting at the default store location is renamed to
    /// `tenants.yaml` on first load, keys and all, and the old top-level
    /// `clients:` key still parses.
    #[test]
    fn legacy_clients_yaml_is_renamed_on_load() {
        let dir = std::env::temp_dir().join(format!("omq-tenants-mig-{}", random_hex(6)));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("clients.yaml"),
            "clients:\n- name: alice\n  keys:\n  - legacy-store-key\n",
        )
        .unwrap();
        let path = dir.join("tenants.yaml");

        let mut s = TenantStore::load(&path).unwrap();
        assert_eq!(s.resolve("legacy-store-key").unwrap().tenant, "alice");
        assert!(path.is_file());
        assert!(!dir.join("clients.yaml").exists());

        // A second load reads the renamed file; nothing fires again.
        let again = TenantStore::load(&path).unwrap();
        assert_eq!(again.len(), 1);

        // An explicit non-default path never guesses at a rename.
        let other = dir.join("elsewhere.yaml");
        fs::write(dir.join("clients.yaml"), "tenants: []\n").unwrap();
        assert_eq!(TenantStore::load(&other).unwrap().len(), 0);
        assert!(dir.join("clients.yaml").is_file());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// An old `tenants.json` is converted on first load and kept as `.bak`.
    #[test]
    fn legacy_json_migrates_to_yaml() {
        let dir = std::env::temp_dir().join(format!("omq-tenants-mig-{}", random_hex(6)));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("tenants.json"),
            r#"{"tenants":[{"name":"old","note":"","disabled":false,"created_at_ms":1,"keys":[{"id":"k1","key":"legacy-key-1","label":"","created_at_ms":1}]}]}"#,
        )
        .unwrap();
        let mut s = TenantStore::load(dir.join("tenants.yaml")).unwrap();
        assert_eq!(s.resolve("legacy-key-1").unwrap().tenant, "old");
        assert!(dir.join("tenants.yaml").exists());
        assert!(dir.join("tenants.json.bak").exists());
        assert!(!dir.join("tenants.json").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
