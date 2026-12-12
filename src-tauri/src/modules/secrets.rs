//! Secret storage with platform-appropriate backends.
//!
//! - macOS: macOS Keychain (via `keyring` crate)
//! - Windows: Credential Manager (via `keyring` crate)
//! - Linux: a file in the app's local data dir, mode 0600. The default
//!   `keyring` backend on Linux is the Secret Service over D-Bus, which
//!   silently fails on systems without gnome-keyring/kwallet (and on the
//!   "login" collection not being created). For an open-source desktop
//!   app shipped via AppImage/deb/rpm, we cannot assume a keyring daemon
//!   exists. The file backend is the same approach Brave/Chromium fall
//!   back to in that scenario; user-only file permissions provide the
//!   isolation the secret-service collection would have otherwise.
//!
//! The frontend talks to `secrets_get`, `secrets_set`, `secrets_delete`,
//! and `secrets_get_all` — no platform branching in JS.
//!
//! All commands take `&AppHandle` so we can resolve the data directory
//! once via Tauri's path API.

use std::sync::Mutex;

use tauri::AppHandle;

#[cfg(target_os = "linux")]
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use tauri::Manager;

#[derive(Default)]
pub struct SecretsState {
    #[cfg(target_os = "linux")]
    cache: Mutex<Option<HashMap<String, String>>>,
    #[cfg(not(target_os = "linux"))]
    _phantom: Mutex<()>,
}

#[cfg(target_os = "linux")]
pub(crate) fn key(service: &str, account: &str) -> String {
    format!("{}::{}", service, account)
}

#[cfg(target_os = "linux")]
fn store_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("secrets.json"))
}

#[cfg(target_os = "linux")]
fn read_store(app: &AppHandle) -> Result<HashMap<String, String>, String> {
    read_store_at(&store_path(app)?)
}

#[cfg(target_os = "linux")]
pub(crate) fn read_store_at(path: &std::path::Path) -> Result<HashMap<String, String>, String> {
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    serde_json::from_slice::<HashMap<String, String>>(&bytes).map_err(|e| e.to_string())
}

#[cfg(target_os = "linux")]
fn write_store(app: &AppHandle, map: &HashMap<String, String>) -> Result<(), String> {
    write_store_at(&store_path(app)?, map)
}

#[cfg(target_os = "linux")]
pub(crate) fn write_store_at(
    path: &std::path::Path,
    map: &HashMap<String, String>,
) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(map).map_err(|e| e.to_string())?;

    // 0600: only the owning user can read or write the secrets file.
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    f.write_all(&bytes).map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn with_store<F, R>(app: &AppHandle, state: &SecretsState, f: F) -> Result<R, String>
where
    F: FnOnce(&mut HashMap<String, String>) -> R,
{
    let mut guard = state.cache.lock().map_err(|e| e.to_string())?;
    if guard.is_none() {
        *guard = Some(read_store(app)?);
    }
    let map = guard.as_mut().expect("cache initialized above");
    Ok(f(map))
}

#[cfg(not(target_os = "linux"))]
fn entry(service: &str, account: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(service, account).map_err(|e| e.to_string())
}

// Reserve the native MCP namespace at every generic secret boundary. Check
// both components (including case aliases on Windows) rather than trusting a
// caller-supplied service or only checking the normal account prefix.
fn general_secret_scope(service: &str, account: &str) -> Result<(), String> {
    if [service, account]
        .iter()
        .any(|value| value.contains('\0') || value.to_ascii_lowercase().contains("mcp:"))
    {
        return Err("secret-native-scope-required".into());
    }
    Ok(())
}

fn native_mcp_account(account: &str) -> Result<(), String> {
    let valid = account
        .strip_prefix("mcp:mcp-")
        .and_then(|value| value.split_once(':'))
        .is_some_and(|(id, destination)| {
            id.len() == 64
                && destination.len() == 24
                && id
                    .bytes()
                    .chain(destination.bytes())
                    .all(|b| b.is_ascii_hexdigit())
        });
    if !valid {
        return Err("secret-native-scope-required".into());
    }
    Ok(())
}

#[tauri::command]
pub async fn secrets_get(
    app: AppHandle,
    state: tauri::State<'_, SecretsState>,
    service: String,
    account: String,
) -> Result<Option<String>, String> {
    read_secret(&app, &state, &service, &account)
}

pub(super) fn read_secret(
    app: &AppHandle,
    state: &SecretsState,
    service: &str,
    account: &str,
) -> Result<Option<String>, String> {
    general_secret_scope(service, account)?;
    read_secret_backend(app, state, service, account)
}

pub(super) fn read_mcp_secret(
    app: &AppHandle,
    state: &SecretsState,
    account: &str,
) -> Result<Option<String>, String> {
    native_mcp_account(account)?;
    read_secret_backend(app, state, "terax-ai", account)
}

fn read_secret_backend(
    app: &AppHandle,
    state: &SecretsState,
    service: &str,
    account: &str,
) -> Result<Option<String>, String> {
    #[cfg(target_os = "linux")]
    {
        let _ = state; // capture
        let key = key(service, account);
        with_store(app, state, |m| m.get(&key).cloned())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (app, state);
        let e = entry(service, account)?;
        match e.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }
}

#[tauri::command]
pub async fn secrets_set(
    app: AppHandle,
    state: tauri::State<'_, SecretsState>,
    service: String,
    account: String,
    password: String,
) -> Result<(), String> {
    general_secret_scope(&service, &account)?;
    let _probe_change = ProbeCredentialChange::new(&app, &service, &account);
    write_secret_backend(&app, &state, &service, &account, Some(password))
}

#[tauri::command]
pub async fn secrets_delete(
    app: AppHandle,
    state: tauri::State<'_, SecretsState>,
    service: String,
    account: String,
) -> Result<(), String> {
    general_secret_scope(&service, &account)?;
    let _probe_change = ProbeCredentialChange::new(&app, &service, &account);
    write_secret_backend(&app, &state, &service, &account, None)
}

// Internal only: MCP's native consent and registry lock authorize this call.
pub(super) fn write_mcp_secret(
    app: &AppHandle,
    state: &SecretsState,
    account: &str,
    password: Option<String>,
) -> Result<(), String> {
    native_mcp_account(account)?;
    write_secret_backend(app, state, "terax-ai", account, password)
}

#[cfg(target_os = "linux")]
fn commit_store(
    current: &mut HashMap<String, String>,
    key: String,
    password: Option<String>,
    persist: impl FnOnce(&HashMap<String, String>) -> Result<(), String>,
) -> Result<(), String> {
    let mut next = current.clone();
    if let Some(password) = password {
        next.insert(key, password);
    } else {
        next.remove(&key);
    }
    persist(&next)?;
    *current = next;
    Ok(())
}

fn write_secret_backend(
    app: &AppHandle,
    state: &SecretsState,
    service: &str,
    account: &str,
    password: Option<String>,
) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        // Keep the existing backend lock through durable publication. A
        // concurrent generic provider write cannot restore a stale MCP secret,
        // and a failed disk write cannot become the visible in-memory value.
        with_store(app, state, |m| {
            commit_store(m, key(service, account), password, |next| {
                write_store(app, next)
            })
        })?
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (app, state);
        let e = entry(service, account)?;
        match password {
            Some(password) => e.set_password(&password).map_err(|e| e.to_string()),
            None => match e.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(err) => Err(err.to_string()),
            },
        }
    }
}

struct ProbeCredentialChange {
    app: AppHandle,
    service: String,
    account: String,
}
impl ProbeCredentialChange {
    fn new(app: &AppHandle, service: &str, account: &str) -> Self {
        super::inference_probe::credential_changed(app, service, account);
        Self {
            app: app.clone(),
            service: service.into(),
            account: account.into(),
        }
    }
}
impl Drop for ProbeCredentialChange {
    fn drop(&mut self) {
        super::inference_probe::credential_changed(&self.app, &self.service, &self.account);
    }
}

#[cfg(test)]
mod native_scope_tests {
    use super::*;

    #[test]
    fn generic_secret_scope_cannot_address_native_mcp_credentials() {
        let account = format!("mcp:mcp-{}:{}", "a".repeat(64), "b".repeat(24));
        assert!(native_mcp_account(&account).is_ok());
        assert!(general_secret_scope("terax-ai", &account).is_err());
        assert!(general_secret_scope("TERAX-AI", &account.to_ascii_uppercase()).is_err());
        assert!(general_secret_scope(&format!("other:{account}"), "other").is_err());
        assert!(general_secret_scope("terax-ai", "account\0alias").is_err());
        assert!(native_mcp_account("mcp:other").is_err());
        assert!(native_mcp_account(&format!("{account}:extra")).is_err());
        assert!(general_secret_scope("terax-ai", "openai-compatible-api-key").is_ok());
        assert!(general_secret_scope("clack-ai", "compat-ordinary-api-key").is_ok());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use tempfile::TempDir;

    #[test]
    fn failed_secret_persistence_does_not_publish_candidate_or_restore_old_snapshot() {
        let mut current = HashMap::from([("native".into(), "old".into())]);
        assert!(
            commit_store(&mut current, "native".into(), Some("new".into()), |_| {
                Err("injected persistence failure".into())
            })
            .is_err()
        );
        assert_eq!(current.get("native").map(String::as_str), Some("old"));
        commit_store(
            &mut current,
            "native".into(),
            Some("new".into()),
            |_| Ok(()),
        )
        .unwrap();
        commit_store(
            &mut current,
            "provider".into(),
            Some("key".into()),
            |next| {
                assert_eq!(next.get("native").map(String::as_str), Some("new"));
                Ok(())
            },
        )
        .unwrap();
        assert!(commit_store(&mut current, "native".into(), None, |_| Err(
            "failure".into()
        ))
        .is_err());
        assert_eq!(current.get("native").map(String::as_str), Some("new"));
    }

    #[test]
    fn key_format_is_service_double_colon_account() {
        assert_eq!(key("openai", "alice"), "openai::alice");
        assert_eq!(key("", ""), "::");
    }

    #[test]
    fn read_store_at_missing_path_is_empty() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("nope.json");
        let map = read_store_at(&p).unwrap();
        assert!(map.is_empty());
    }

    #[test]
    fn write_then_read_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("secrets.json");
        let mut m = HashMap::new();
        m.insert(key("svc", "alice"), "p1".into());
        m.insert(key("svc", "bob"), "p2".into());

        write_store_at(&p, &m).unwrap();
        let loaded = read_store_at(&p).unwrap();
        assert_eq!(loaded, m);
    }

    #[test]
    fn write_uses_mode_0600() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("secrets.json");
        write_store_at(&p, &HashMap::new()).unwrap();

        let mode = fs::metadata(&p).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600, "secrets file must be user-only readable");
    }

    #[test]
    fn write_does_not_leave_tmp_file_on_success() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("secrets.json");
        write_store_at(&p, &HashMap::new()).unwrap();

        let tmp_path = p.with_extension("json.tmp");
        assert!(
            !tmp_path.exists(),
            "tmp file must be renamed away on success"
        );
    }

    #[test]
    fn write_overwrites_existing_atomically() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("secrets.json");

        let mut first = HashMap::new();
        first.insert("a".into(), "1".into());
        write_store_at(&p, &first).unwrap();

        let mut second = HashMap::new();
        second.insert("b".into(), "2".into());
        write_store_at(&p, &second).unwrap();

        let loaded = read_store_at(&p).unwrap();
        assert_eq!(loaded, second);
        assert!(!loaded.contains_key("a"));
    }

    #[test]
    fn read_store_at_garbage_file_errors() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("secrets.json");
        fs::write(&p, b"not json").unwrap();
        assert!(read_store_at(&p).is_err());
    }
}

/// Batch read — single IPC roundtrip for the cold-boot fan-out.
#[tauri::command]
pub async fn secrets_get_all(
    app: AppHandle,
    state: tauri::State<'_, SecretsState>,
    service: String,
    accounts: Vec<String>,
) -> Result<Vec<Option<String>>, String> {
    general_secret_scope(&service, "")?;
    for account in &accounts {
        general_secret_scope(&service, account)?;
    }
    #[cfg(target_os = "linux")]
    {
        with_store(&app, &state, |m| {
            accounts
                .iter()
                .map(|a| m.get(&key(&service, a)).cloned())
                .collect()
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (app, state);
        Ok(accounts
            .into_iter()
            .map(|a| {
                keyring::Entry::new(&service, &a)
                    .ok()
                    .and_then(|e| e.get_password().ok())
            })
            .collect())
    }
}
