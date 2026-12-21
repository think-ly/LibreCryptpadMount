//! Non-secret settings live in ~/.config/cryptpad-mount/config.toml; the
//! drive key and, if the user wants, the session token live in the desktop
//! keyring (GNOME Keyring / KWallet via the Secret Service API), which keeps
//! them encrypted. They're never stored anywhere else

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use zbus::zvariant::OwnedObjectPath;

/// What our keyring entries are filed under. Developer test copies have
/// their own, so signing out of one leaves the real account alone
fn keyring_service() -> String {
    match std::env::var_os(crate::media::DEV_MOUNT_ENV).is_some() || cfg!(test) {
        true => format!("{}.dev", crate::APP_ID),
        false => crate::APP_ID.to_string(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Config {
    /// eg https://cryptpad.fr
    pub server: String,
    /// Account name, only used to label the keyring entry and the UI
    #[serde(default)]
    pub label: String,
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("cryptpad-mount")
}

fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

impl Config {
    pub fn load() -> Option<Config> {
        let s = std::fs::read_to_string(config_path()).ok()?;
        toml::from_str(&s).ok()
    }

    pub fn save(&self) -> Result<()> {
        std::fs::create_dir_all(config_dir())?;
        let tmp = config_path().with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, config_path())?;
        Ok(())
    }

    pub fn delete() {
        let _ = std::fs::remove_file(config_path());
    }
}

/// The keyring crate drives its own async runtime internally, so always call
/// it from a plain thread (never from inside tokio)
fn on_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::spawn(f)
        .join()
        .expect("keyring thread panicked")
}

/// What's kept in the keyring for an account
#[derive(Clone, Copy)]
enum Secret {
    DriveKey,
    /// Only with "Save token to secure keyring"
    Token,
}

fn entry(cfg: &Config, what: Secret) -> keyring::Result<keyring::Entry> {
    let user = match what {
        Secret::DriveKey => cfg.server.clone(),
        Secret::Token => format!("{} (session token)", cfg.server),
    };
    keyring::Entry::new(&keyring_service(), &user)
}

fn store(cfg: &Config, what: Secret, secret: &str) -> Result<()> {
    let (cfg, secret) = (cfg.clone(), secret.to_string());
    on_thread(move || {
        entry(&cfg, what)?
            .set_password(&secret)
            .context("could not save to the desktop keyring (is GNOME Keyring / KWallet running?)")
    })
}

fn load(cfg: &Config, what: Secret) -> Result<String> {
    let cfg = cfg.clone();
    on_thread(move || {
        entry(&cfg, what)?.get_password().map_err(|e| match e {
            keyring::Error::NoEntry => anyhow!("not signed in"),
            e => anyhow!("could not read the desktop keyring: {e}"),
        })
    })
}

pub fn store_secret(cfg: &Config, secret: &str) -> Result<()> {
    store(cfg, Secret::DriveKey, secret)
}

pub fn load_secret(cfg: &Config) -> Result<String> {
    load(cfg, Secret::DriveKey)
}

pub fn store_token(cfg: &Config, token: &str) -> Result<()> {
    store(cfg, Secret::Token, token.trim())
}

/// The session token saved with "Save token to secure keyring", if any
pub fn load_token(cfg: &Config) -> Option<String> {
    load(cfg, Secret::Token).ok().filter(|t| !t.is_empty())
}

pub fn delete_token(cfg: &Config) -> Result<()> {
    let cfg = cfg.clone();
    on_thread(move || match entry(&cfg, Secret::Token)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(anyhow!("could not remove the token from the desktop keyring: {e}")),
    })
}

/// Earlier versions could keep the token in a file
pub fn delete_token_file() {
    let _ = std::fs::remove_file(config_dir().join("token"));
}

// --- signing out -----------------------------------------------------------

/// How long the user may take to unlock the keyring
const PROMPT_TIMEOUT: Duration = Duration::from_secs(120);

/// Forget the account: afterwards nothing on this computer says which
/// account or server it was. Fails, with everything still in place, if the
/// keys can't be removed from the keyring
pub fn sign_out() -> Result<()> {
    delete_token_file();
    forget_secrets()?;
    Config::delete();
    Draft::delete();
    let _ = set_autostart(false);
    // Back to the defaults that suit someone signing in
    let mut prefs = Prefs::load();
    if prefs.auto_hide {
        prefs.auto_hide = false;
        let _ = prefs.save();
    }
    let mount_point = crate::media::mount_point();
    // (If it's mounted, that's done when it's unmounted)
    if !crate::fs::is_cryptpad_mount(&mount_point) {
        crate::traces::clear(&mount_point);
    }
    Ok(())
}

/// Remove everything of ours from the keyring, whichever server it's for,
/// and make sure that it's gone
pub fn forget_secrets() -> Result<()> {
    on_thread(|| {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        rt.block_on(forget_all()).context("could not remove your key from the desktop keyring")
    })
}

async fn forget_all() -> Result<()> {
    const SERVICE: &str = "org.freedesktop.Secret.Service";
    let conn = zbus::Connection::session().await?;
    let keyring = zbus::Proxy::new(&conn, SECRETS, "/org/freedesktop/secrets", SERVICE).await?;
    let service = keyring_service();
    let ours = HashMap::from([("service", service.as_str())]);
    let (mut items, locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) = keyring.call("SearchItems", &(&ours,)).await?;
    if !locked.is_empty() {
        let (_, question): (Vec<OwnedObjectPath>, OwnedObjectPath) = keyring.call("Unlock", &(&locked,)).await?;
        answer(&conn, question).await?;
        items.extend(locked);
    }
    for item in items {
        let item = zbus::Proxy::new(&conn, SECRETS, item, "org.freedesktop.Secret.Item").await?;
        let question: OwnedObjectPath = item.call("Delete", &()).await?;
        answer(&conn, question).await?;
    }
    let (left, locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) = keyring.call("SearchItems", &(&ours,)).await?;
    match left.len() + locked.len() {
        0 => Ok(()),
        _ => Err(anyhow!("it's still there")),
    }
}

const SECRETS: &str = "org.freedesktop.secrets";

/// The keyring may want to ask the user something (for the password, if it's
/// locked): wait for the answer
async fn answer(conn: &zbus::Connection, question: OwnedObjectPath) -> Result<()> {
    if question.as_str() == "/" {
        return Ok(());
    }
    let prompt = zbus::Proxy::new(conn, SECRETS, question, "org.freedesktop.Secret.Prompt").await?;
    let mut answers = prompt.receive_signal("Completed").await?;
    prompt.call::<_, _, ()>("Prompt", &("",)).await?;
    let answer = tokio::time::timeout(PROMPT_TIMEOUT, answers.next()).await;
    let answer = answer.context("the keyring is locked")?.context("the keyring went away")?;
    let body = answer.body();
    let (dismissed, _): (bool, zbus::zvariant::Value) = body.deserialize()?;
    match dismissed {
        true => Err(anyhow!("the keyring is locked")),
        false => Ok(()),
    }
}

/// Replace `path` with `contents`, readable only by this user (the file is
/// created that way, never loosened later)
pub fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("could not write {}", tmp.display()))?;
    f.write_all(contents)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

// --- what was typed in the settings window ----------------------------------

/// The server as last typed in the settings window, so closing the window (eg
/// auto-hide while copying the token from the browser) doesn't lose it. (Not
/// the token: that's kept in the keyring or not at all.) In memory only:
/// `$XDG_RUNTIME_DIR` is a RAM filesystem private to the user and wiped at
/// logout (without one, nothing is kept). Cleared once connected, and when
/// signing out
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Draft {
    #[serde(default)]
    pub server: String,
}

fn draft_path() -> Option<PathBuf> {
    Some(dirs::runtime_dir()?.join(format!("{}.draft", crate::APP_ID)))
}

impl Draft {
    pub fn load() -> Option<Draft> {
        let s = std::fs::read_to_string(draft_path()?).ok()?;
        toml::from_str(&s).ok()
    }

    pub fn save(&self) -> Result<()> {
        match draft_path() {
            Some(p) => write_private(&p, toml::to_string_pretty(self)?.as_bytes()),
            None => Ok(()),
        }
    }

    pub fn delete() {
        if let Some(p) = draft_path() {
            let _ = std::fs::remove_file(p);
        }
    }
}

// --- autostart (XDG, works on GNOME and KDE) -------------------------------

fn autostart_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("autostart")
}

fn autostart_path() -> PathBuf {
    autostart_dir().join(format!("{}.desktop", crate::APP_ID))
}

pub fn autostart_enabled() -> bool {
    autostart_path().exists()
}

pub fn set_autostart(on: bool) -> Result<()> {
    let p = autostart_path();
    // Entries written by earlier versions under other names
    for old in ["cryptpad-mount", "io.github.think-ly.cryptpad-mount"] {
        let _ = std::fs::remove_file(autostart_dir().join(format!("{old}.desktop")));
    }
    if !on {
        let _ = std::fs::remove_file(&p);
        return Ok(());
    }
    let exe = crate::own_file()?;
    std::fs::create_dir_all(p.parent().unwrap())?;
    std::fs::write(
        &p,
        format!(
            "[Desktop Entry]\nType=Application\nName=CryptPad Mount\n\
             Comment=Mount your CryptDrive as a disk\nExec=\"{}\" --background\nIcon={}\n\
             StartupWMClass={}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
            exe.display(),
            crate::APP_ID,
            crate::APP_ID
        ),
    )?;
    Ok(())
}

// --- preferences (usable before signing in) --------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default)]
    pub tray_icon: crate::icon::IconStyle,
    /// Keep the settings window above other windows (synced with the window
    /// manager's own "Always on Top" menu item)
    #[serde(default = "yes")]
    pub always_on_top: bool,
    /// Close the settings window when something else is clicked
    #[serde(default)]
    pub auto_hide: bool,
    /// When the connection to the server drops, keep the drive mounted and
    /// reconnect by itself (else unmount and wait for "Connect and mount")
    #[serde(default = "yes")]
    pub remount_on_disconnect: bool,
    /// How many file downloads may run at once
    #[serde(default = "default_downloads")]
    pub max_downloads: usize,
    /// Keep the session token in the keyring so it needn't be pasted again
    #[serde(default = "yes")]
    pub save_token: bool,
    /// Remove the thumbnails of the drive's files whenever it's unmounted
    /// (else they're kept, in memory, until the user logs out)
    #[serde(default = "yes")]
    pub clear_thumbnails: bool,
    /// Don't let programs make thumbnails of the drive's files
    #[serde(default)]
    pub disable_thumbnails: bool,
    /// What the drive looks like to other programs, from the next mount on
    #[serde(default)]
    pub mount_as: MountAs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MountAs {
    /// A disk in this computer
    #[default]
    Local,
    /// A disk on the network: desktops go easy on those, and by default
    /// don't make thumbnails of what's there
    Network,
}

/// Parallel downloads unless changed: gentle on the server
pub const DEFAULT_DOWNLOADS: usize = 3;
/// Range offered for "Parallel downloads"
pub const DOWNLOADS_RANGE: std::ops::RangeInclusive<usize> = 1..=8;

fn yes() -> bool {
    true
}

fn default_downloads() -> usize {
    DEFAULT_DOWNLOADS
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            tray_icon: Default::default(),
            always_on_top: true,
            auto_hide: false,
            remount_on_disconnect: true,
            max_downloads: DEFAULT_DOWNLOADS,
            save_token: true,
            clear_thumbnails: true,
            disable_thumbnails: false,
            mount_as: MountAs::Local,
        }
    }
}

fn prefs_path() -> PathBuf {
    config_dir().join("prefs.toml")
}

impl Prefs {
    pub fn load() -> Prefs {
        std::fs::read_to_string(prefs_path())
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        std::fs::create_dir_all(config_dir())?;
        let tmp = prefs_path().with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, prefs_path())?;
        Ok(())
    }
}
