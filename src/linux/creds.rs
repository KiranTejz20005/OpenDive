//! API keys in the Secret Service keyring, with a private file as fallback.
//!
//! Keys go to the desktop keyring (GNOME Keyring, KWallet, KeePassXC…)
//! through `secret-tool` from libsecret, under the attributes
//! `service=OpenDive vendor=<vendor>`. Where that is missing or no keyring
//! answers (a bare X session, SSH), they go to `keys.json` in the data
//! folder, readable by the owner only (mode 0600). `OPENDIVE_KEYRING=file`
//! always uses the file. Keys are never written to the config file or logs.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::audio::on_path;
use crate::config::data_dir;

const SERVICE: &str = "OpenDive";
const TOOL: &str = "secret-tool";
/// A keyring that takes longer than this is treated as absent.
const KEYRING_TIMEOUT: Duration = Duration::from_secs(5);

/// Set once the keyring timed out, so later reads go straight to the file.
static KEYRING_BROKEN: AtomicBool = AtomicBool::new(false);
/// Recent lookups: the config asks for keys often, and each keyring lookup
/// starts a process. Found keys are kept a minute, misses a few seconds so a
/// key set from another terminal shows up soon.
static CACHE: Mutex<Option<HashMap<String, Cached>>> = Mutex::new(None);
type Cached = (Option<String>, Instant);
const HIT_TTL: Duration = Duration::from_secs(60);
const MISS_TTL: Duration = Duration::from_secs(5);

pub fn keys_file() -> PathBuf {
    data_dir().join("keys.json")
}

fn keyring_usable() -> bool {
    std::env::var("OPENDIVE_KEYRING").as_deref() != Ok("file")
        && !KEYRING_BROKEN.load(Ordering::SeqCst)
        && on_path(TOOL)
}

/// Run secret-tool with `args`, feeding `input`; its stdout on success.
fn secret_tool(args: &[&str], input: Option<&str>) -> Option<String> {
    let mut child = Command::new(TOOL)
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(text) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(text.as_bytes());
    }
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + KEYRING_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => break None,
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        KEYRING_BROKEN.store(true, Ordering::SeqCst);
        return None;
    };
    let out = reader.join().unwrap_or_default();
    status.success().then_some(out)
}

fn keyring_read(vendor: &str) -> Option<String> {
    secret_tool(&["lookup", "service", SERVICE, "vendor", vendor], None)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn keyring_write(vendor: &str, secret: &str) -> bool {
    let label = format!("--label=OpenDive {vendor} API key");
    secret_tool(
        &["store", &label, "service", SERVICE, "vendor", vendor],
        Some(secret),
    )
    .is_some()
        && keyring_read(vendor).as_deref() == Some(secret)
}

fn keyring_delete(vendor: &str) -> bool {
    let had = keyring_read(vendor).is_some();
    had && secret_tool(&["clear", "service", SERVICE, "vendor", vendor], None).is_some()
}

// ---- The private file ----

fn file_load(path: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Replace the file in one step, created owner-only before any key is in it.
fn file_save(path: &Path, keys: &BTreeMap<String, String>) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    if keys.is_empty() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        };
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("json.tmp{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let body = serde_json::to_string_pretty(keys).map_err(|e| e.to_string())?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("could not save the key: {e}"))?;
    f.write_all(body.as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("could not save the key: {e}"))?;
    drop(f);
    std::fs::rename(&tmp, path).map_err(|e| format!("could not save the key: {e}"))
}

pub fn file_read(path: &Path, vendor: &str) -> Option<String> {
    file_load(path)
        .get(vendor)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn file_write(path: &Path, vendor: &str, secret: &str) -> Result<(), String> {
    let mut keys = file_load(path);
    keys.insert(vendor.to_string(), secret.to_string());
    file_save(path, &keys)
}

pub fn file_delete(path: &Path, vendor: &str) -> bool {
    let mut keys = file_load(path);
    keys.remove(vendor).is_some() && file_save(path, &keys).is_ok()
}

// ---- The key store ----

fn forget(vendor: &str) {
    if let Ok(mut c) = CACHE.lock()
        && let Some(m) = c.as_mut()
    {
        m.remove(vendor);
    }
}

/// Where a saved key went, for the message after `opendive key set`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Saved {
    Keyring,
    File(PathBuf),
}

/// Save a key: in the keyring when one answers, else in the private file.
pub fn write(vendor: &str, secret: &str) -> Result<Saved, String> {
    forget(vendor);
    let secret = secret.trim();
    if secret.is_empty() {
        return Err("no key given".into());
    }
    let file = keys_file();
    if keyring_usable() && keyring_write(vendor, secret) {
        // One place per key: drop an older copy in the file.
        file_delete(&file, vendor);
        return Ok(Saved::Keyring);
    }
    file_write(&file, vendor, secret)?;
    Ok(Saved::File(file))
}

/// The saved key for `vendor`: the keyring first, then the file.
pub fn read(vendor: &str) -> Option<String> {
    if let Ok(c) = CACHE.lock()
        && let Some((k, at)) = c.as_ref().and_then(|m| m.get(vendor))
        && at.elapsed() < if k.is_some() { HIT_TTL } else { MISS_TTL }
    {
        return k.clone();
    }
    let k = keyring_usable()
        .then(|| keyring_read(vendor))
        .flatten()
        .or_else(|| file_read(&keys_file(), vendor));
    if let Ok(mut c) = CACHE.lock() {
        c.get_or_insert_with(HashMap::new)
            .insert(vendor.to_string(), (k.clone(), Instant::now()));
    }
    k
}

/// Delete a saved key from both places. False if none was stored.
pub fn delete(vendor: &str) -> bool {
    forget(vendor);
    let a = keyring_usable() && keyring_delete(vendor);
    let b = file_delete(&keys_file(), vendor);
    a || b
}

/// Where keys are kept now, for `opendive doctor`.
pub fn store_name() -> String {
    if keyring_usable() {
        "the Secret Service keyring (secret-tool), falling back to keys.json".into()
    } else {
        format!("{} (owner-only)", keys_file().display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("opendive-creds-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join("sub").join("keys.json")
    }

    #[test]
    fn file_fallback_round_trip_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let p = temp("round");
        assert_eq!(file_read(&p, "openai"), None);
        file_write(&p, "openai", "sk-test-0123456789").unwrap();
        file_write(&p, "anthropic", "sk-ant-abcdef").unwrap();
        assert_eq!(
            file_read(&p, "openai").as_deref(),
            Some("sk-test-0123456789")
        );
        assert_eq!(file_read(&p, "anthropic").as_deref(), Some("sk-ant-abcdef"));
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // Overwrite keeps one entry per vendor.
        file_write(&p, "openai", "sk-new").unwrap();
        assert_eq!(file_read(&p, "openai").as_deref(), Some("sk-new"));
        assert!(file_delete(&p, "openai"));
        assert!(!file_delete(&p, "openai"));
        assert_eq!(file_read(&p, "openai"), None);
        assert_eq!(file_read(&p, "anthropic").as_deref(), Some("sk-ant-abcdef"));
        // The last key gone, the file goes too.
        assert!(file_delete(&p, "anthropic"));
        assert!(!p.exists());
        let _ = std::fs::remove_dir_all(p.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn a_broken_file_reads_as_empty() {
        let p = temp("broken");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "not json").unwrap();
        assert_eq!(file_read(&p, "openai"), None);
        // Saving replaces it with a good one.
        file_write(&p, "openai", "sk-x").unwrap();
        assert_eq!(file_read(&p, "openai").as_deref(), Some("sk-x"));
        let _ = std::fs::remove_dir_all(p.parent().unwrap().parent().unwrap());
    }
}
