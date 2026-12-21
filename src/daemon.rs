//! The background process: tray icon, mount, and the sync loop

use std::path::{Path, PathBuf};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ksni::TrayMethods;
use tokio::signal::unix::SignalKind;
use tokio::sync::mpsc;

use crate::blob::BlobStore;
use crate::config::{self, Config};
use crate::drafts::Unsaved;
use crate::drive::{ItemCounts, Tree};
use crate::fs::{self, EditRequest, Shared};
use crate::icon;
use crate::netflux::{Client, Event};
use crate::server;
use crate::sync::{Commit, DriveSync};

/// How often the state is looked at
const TICK: Duration = Duration::from_secs(1);
/// How often to check for configuration changes
const FILE_CHECK_EVERY: Duration = Duration::from_millis(500);
/// Longest wait for the desktop to take a notification while quitting
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(2);
/// Longest a connection attempt may take, loading the drive included: the
/// server can take minutes to send a drive of 50,000 files or more (a dead
/// connection is noticed much sooner, see `netflux`)
const CONNECT_TIMEOUT: Duration = Duration::from_secs(900);
/// Longest wait for the desktop keyring (it may still be starting at login)
const KEYRING_TIMEOUT: Duration = Duration::from_secs(10);
/// Retries after a failed connection start this far apart and double up to
/// `RETRY_MAX` (short enough to remount soon after the network comes back)
const RETRY_MIN: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// Changes made within this time of the first are sent together
const GATHER: Duration = Duration::from_millis(10);
/// Preparing a patch for a very big drive takes a while: at most one part
/// in this many of the time is spent on it
const COMMIT_SHARE: u32 = 5;
/// A change the server refuses is tried this many times
const REFUSALS: u32 = 5;
/// Files being copied for longer than this keep the computer from shutting
/// down unnoticed
const INHIBIT_AFTER: Duration = Duration::from_secs(3);
/// How far back to look to tell how fast uploads go
const SPEED_OVER: Duration = Duration::from_secs(30);

/// The drive was unmounted from outside the app (eg the file manager's eject
/// button, which shows its own notification)
static EJECTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
pub enum Cmd {
    OpenFolder,
    OpenSettings,
    Refresh,
    /// The settings window closed: re-read config / keyring
    Reload,
    /// Unmount and quit, once every file is saved
    Quit,
    /// The same, from the tray menu: if files are still being copied, show
    /// the window that says so
    QuitMenu,
    /// Unmount, once every file is saved, and stay in the tray. From the tray
    /// menu or the settings window
    Unmount,
    UnmountMenu,
    /// Quit (or unmount) without waiting for files still being copied (the
    /// user was asked)
    Now,
    /// Don't quit or unmount after all
    Stay,
}

#[derive(Clone, PartialEq)]
enum Status {
    SignedOut,
    /// Signed in, but the user unmounted the drive
    Unmounted,
    Connecting,
    Online { items: ItemCounts },
    Offline(String),
    /// The system password prompt is up, to create the mount point
    WaitingForPassword,
}

impl Status {
    fn text(&self) -> String {
        match self {
            Status::SignedOut => "Not signed in".into(),
            Status::Unmounted => "Not mounted".into(),
            Status::Connecting => "Connecting…".into(),
            Status::Online { items } => format!("Mounted · {}", items_text(items.drive)),
            Status::Offline(e) => format!("Offline: {}", short(e)),
            Status::WaitingForPassword => "Waiting for your password…".into(),
        }
    }

    /// For the settings window (see `ServiceStatus`)
    fn service_status(&self, saving: &Saving) -> ServiceStatus {
        let items = match self {
            Status::Online { items } => Some(*items),
            _ => None,
        };
        let (state, detail) = match self {
            Status::SignedOut => (ServiceState::SignedOut, None),
            Status::Unmounted => (ServiceState::Unmounted, None),
            Status::Connecting => (ServiceState::Connecting, None),
            Status::Online { .. } => (ServiceState::Online, None),
            Status::Offline(e) => (ServiceState::Offline, Some(e.trim().to_string())),
            Status::WaitingForPassword => (ServiceState::WaitingForPassword, None),
        };
        ServiceStatus {
            pid: std::process::id(),
            state,
            detail,
            files: items.map(|i| i.drive),
            trash: items.map(|i| i.trash),
            saving: saving.clone(),
        }
    }
}

/// What the background service is doing, published in `$XDG_RUNTIME_DIR` for
/// the settings window (a separate process) to show
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ServiceStatus {
    pub pid: u32,
    pub state: ServiceState,
    /// The error, when offline
    pub detail: Option<String>,
    /// Items in the drive, when online
    #[serde(default)]
    pub files: Option<usize>,
    /// Items in its trash, when online
    #[serde(default)]
    pub trash: Option<usize>,
    #[serde(default)]
    pub saving: Saving,
}

/// Files still being copied to the server
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Saving {
    pub unsaved: Unsaved,
    /// Other changes (new folders, renames, …) the server doesn't have yet
    pub changes: usize,
    /// It has them all, but only just (see `DriveSync::settled_at`)
    #[serde(default)]
    pub settling: bool,
    /// About how long it'll take
    pub seconds_left: Option<u64>,
    /// Quitting as soon as they're done
    pub quitting: bool,
    /// Unmounting as soon as they're done
    #[serde(default)]
    pub unmounting: bool,
    /// The drive isn't mounted any more (it was ejected)
    pub ejected: bool,
    /// Waiting for another device that's uploading to the same account
    #[serde(default)]
    pub waiting: bool,
}

impl Saving {
    /// Nothing would be lost by quitting
    pub fn done(&self) -> bool {
        self.unsaved.files == 0 && self.changes == 0 && !self.settling
    }

    /// "Copying 12 files to CryptPad" and "1.1 MB of 8.2 MB (13%), about 2
    /// min left"
    pub fn parts(&self) -> Option<(String, String)> {
        let files = match self.unsaved.files {
            0 => return None,
            1 => self.unsaved.names.first().cloned().unwrap_or("1 file".into()),
            n => format!("{n} files"),
        };
        let (left, total) = (self.unsaved.bytes, self.unsaved.total);
        let mut left = match total > left && left > 0 {
            // (Rounded down: 100% is when it's done)
            true => format!("{} of {} ({}%)", size_text(total - left), size_text(total), (total - left) * 100 / total),
            false => format!("{} left", size_text(left)),
        };
        if self.waiting {
            left += ", waiting for another device's upload to finish";
        } else if let Some(s) = self.seconds_left {
            left += &match s {
                0..60 => ", less than a minute left".to_string(),
                60..5400 => format!(", about {} min left", s.div_ceil(60)),
                5400..172_800 => format!(", about {} h left", s.div_ceil(3600)),
                _ => format!(", about {} days left", s.div_ceil(86_400)),
            };
        }
        Some((format!("Copying {files} to CryptPad"), left))
    }

    pub fn text(&self) -> Option<String> {
        self.parts().map(|(what, left)| format!("{what} · {left}"))
    }
}

/// "8.2 MB"
pub fn size_text(bytes: u64) -> String {
    match bytes {
        0..1_000_000 => format!("{} kB", bytes.div_ceil(1000)),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

/// "1 item", "29 items"
pub fn items_text(n: usize) -> String {
    format!("{n} item{}", if n == 1 { "" } else { "s" })
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    SignedOut,
    Unmounted,
    Connecting,
    Online,
    Offline,
    WaitingForPassword,
}

fn status_path() -> PathBuf {
    runtime_dir().join(format!("{}.status", crate::APP_ID))
}

fn write_status(s: &Status, saving: &Saving) {
    let path = status_path();
    let tmp = path.with_extension("status.tmp");
    let written = serde_json::to_vec(&s.service_status(saving))
        .map_err(std::io::Error::other)
        .and_then(|json| std::fs::write(&tmp, json))
        .and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(e) = written {
        log::warn!("couldn't publish the status: {e}");
    }
}

/// The background service's status, if it is running
pub fn read_status() -> Option<ServiceStatus> {
    let s: ServiceStatus = serde_json::from_slice(&std::fs::read(status_path()).ok()?).ok()?;
    // Left behind by a service that has since died
    Path::new(&format!("/proc/{}", s.pid)).exists().then_some(s)
}

/// The tray menu's and the settings window's way out
pub fn quit_label(mounted: bool) -> &'static str {
    match mounted {
        true => "Unmount and quit",
        false => "Quit",
    }
}

struct TrayApp {
    status: Status,
    /// What `Saving::text` says
    saving: Option<String>,
    /// Colour of the panel we draw for (from the theme / user preference)
    panel: icon::Panel,
    mount: Option<PathBuf>,
    cmd: mpsc::UnboundedSender<Cmd>,
}

impl ksni::Tray for TrayApp {
    fn id(&self) -> String {
        crate::APP_ID.into()
    }
    fn title(&self) -> String {
        "CryptPad Mount".into()
    }
    /// At login the panel may not be ready yet (GNOME loads its tray
    /// extension after autostart apps start): keep waiting for it, and
    /// show up as soon as it appears (or comes back after a shell restart)
    fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
        log::info!("system tray not available yet, waiting for it ({reason:?})");
        true
    }
    fn watcher_online(&self) {
        log::info!("system tray available: icon shown");
    }
    fn icon_name(&self) -> String {
        // Empty so hosts use our pixmaps (the monochrome CryptPad logo)
        String::new()
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let look = match self.status {
            Status::Online { .. } => icon::Look::Connected,
            Status::Connecting | Status::WaitingForPassword => icon::Look::Connecting,
            Status::SignedOut | Status::Unmounted | Status::Offline(_) => icon::Look::Offline,
        };
        icon::tray_pixmaps(self.panel, look)
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "CryptPad Mount".into(),
            description: self.saving.clone().unwrap_or_else(|| self.status.text()),
            ..Default::default()
        }
    }
    fn activate(&mut self, _x: i32, _y: i32) {
        let c = if matches!(self.status, Status::Online { .. }) {
            Cmd::OpenFolder
        } else {
            Cmd::OpenSettings
        };
        let _ = self.cmd.send(c);
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        let online = matches!(self.status, Status::Online { .. });
        let mut items: Vec<ksni::MenuItem<Self>> = vec![
            StandardItem {
                label: self.status.text(),
                enabled: false,
                ..Default::default()
            }
            .into(),
        ];
        if let Some(s) = &self.saving {
            items.push(
                StandardItem {
                    label: s.clone(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }
        items.extend([
            ksni::MenuItem::Separator,
            StandardItem {
                label: "Open CryptDrive".into(),
                icon_name: "folder-open".into(),
                enabled: online && self.mount.is_some(),
                activate: Box::new(|t: &mut Self| {
                    let _ = t.cmd.send(Cmd::OpenFolder);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Refresh now".into(),
                icon_name: "view-refresh".into(),
                enabled: !matches!(self.status, Status::SignedOut | Status::Unmounted),
                activate: Box::new(|t: &mut Self| {
                    let _ = t.cmd.send(Cmd::Refresh);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Account & settings…".into(),
                icon_name: "preferences-system".into(),
                activate: Box::new(|t: &mut Self| {
                    let _ = t.cmd.send(Cmd::OpenSettings);
                }),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            match self.mount.is_some() {
                true => StandardItem {
                    label: "Unmount".into(),
                    icon_name: "media-eject".into(),
                    activate: Box::new(|t: &mut Self| {
                        let _ = t.cmd.send(Cmd::UnmountMenu);
                    }),
                    ..Default::default()
                },
                false => StandardItem {
                    label: "Mount".into(),
                    icon_name: "drive-harddisk".into(),
                    enabled: matches!(self.status, Status::Unmounted | Status::Offline(_)),
                    activate: Box::new(|t: &mut Self| {
                        let _ = t.cmd.send(Cmd::Refresh);
                    }),
                    ..Default::default()
                },
            }
            .into(),
            StandardItem {
                label: quit_label(self.mount.is_some()).into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|t: &mut Self| {
                    let _ = t.cmd.send(Cmd::QuitMenu);
                }),
                ..Default::default()
            }
            .into(),
        ]);
        items
    }
}

/// Single-instance lock. Returns the held file, or None if another daemon runs.
/// What the app-menu launcher does: make sure the tray daemon runs, then
/// show the settings window (or bring the open one to the front)
pub fn launch() -> Result<()> {
    if let Some(lock) = try_lock() {
        drop(lock);
        let exe = crate::own_file()?;
        std::process::Command::new(exe)
            .arg("--background")
            .stdin(std::process::Stdio::null())
            .spawn()
            .context("could not start the background service")?;
    }
    crate::gui::run()
}

fn runtime_dir() -> PathBuf {
    dirs::runtime_dir().unwrap_or_else(std::env::temp_dir)
}

pub fn try_lock() -> Option<std::fs::File> {
    lock_file(&format!("{}.lock", crate::APP_ID))
}

/// Take an exclusive, non-blocking lock on a file in $XDG_RUNTIME_DIR. The
/// lock is released when the returned file is dropped (or the process dies)
pub fn lock_file(name: &str) -> Option<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let dir = runtime_dir();
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(name))
        .ok()?;
    // SAFETY: valid fd owned by `f`
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    (r == 0).then_some(f)
}

fn xdg_open(target: &Path) {
    if let Err(e) = std::process::Command::new("xdg-open").arg(target).spawn() {
        log::warn!("xdg-open failed: {e}");
    }
}

/// Prepare the mount point: clear a stale mount, then make sure the folder
/// exists, belongs to this user and is empty (see `media`). May wait for the
/// user to type their password
async fn prepare_mount_point(p: &Path) -> Result<()> {
    if fs::is_dead_mount(p) {
        log::info!("cleaning up a stale mount at {}", p.display());
        fs::unmount_dead(p);
    }
    let p = p.to_path_buf();
    tokio::task::spawn_blocking(move || crate::media::prepare(&p)).await?
}

/// The mounted drive; dropping it unmounts, lets the helper go and locks
/// the (empty) mount point folder
struct Mounted {
    session: Option<fuser::BackgroundSession>,
    watcher: Option<fs::MountWatcher>,
    /// Notices the drive being unmounted from outside the app
    eject_watch: tokio::task::AbortHandle,
    /// Saves written files (see `saver`)
    saver: tokio::task::AbortHandle,
    /// Keeps thumbnails off the disk
    thumbnails: Option<crate::thumbs::Keeper>,
    shared: Arc<Shared>,
    path: PathBuf,
}

impl Mounted {
    /// Show a tree rebuilt after changes made elsewhere, and tell open file
    /// manager windows what changed
    fn show_remote_changes(&self, tree: Tree) {
        let new = Arc::new(tree);
        let old = self.shared.set_tree(new.clone());
        self.shared.announcer.send(crate::announce::diff(&old, &new));
    }

    /// Get the sizes of files that just became known, so listing them
    /// doesn't take a request each
    fn fetch_sizes(&self, client: &Client) {
        let urls = self.shared.tree().blobs().map(|b| b.url.clone()).collect();
        let (blobs, client) = (self.shared.blobs.clone(), client.clone());
        blobs.expect_sizes();
        tokio::spawn(async move { blobs.fetch_sizes(&client, urls).await });
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.eject_watch.abort();
        self.shared.announcer.stop();
        self.saver.abort();
        log::info!("unmounting {}", self.path.display());
        drop(self.session.take());
        drop(self.watcher.take());
        crate::media::lock(&self.path);
        drop(self.thumbnails.take());
    }
}

/// How the background service unlocks the drive
enum Login {
    /// The drive key, from the keyring
    Key(String),
    /// The session token from the keyring, turned into the key once connected
    /// (when the key isn't there, or is from another time)
    Token(String),
}

/// Run the tray daemon (`--background`). Exits quietly if one is running
pub fn run() -> Result<()> {
    let Some(_lock) = try_lock() else {
        log::info!("already running");
        return Ok(());
    };
    config::delete_token_file();
    // Left over from a crash, or an earlier version
    std::thread::spawn(|| crate::traces::clear(&crate::media::mount_point()));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let res = rt.block_on(main_loop());
    // (Without waiting for a keyring that doesn't answer, say)
    rt.shutdown_timeout(Duration::from_secs(2));
    res
}

async fn main_loop() -> Result<()> {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Cmd>();
    let tray = TrayApp {
        status: Status::SignedOut,
        saving: None,
        panel: icon::Panel::Dark,
        mount: None,
        cmd: cmd_tx.clone(),
    };
    // A developer test copy (see `media::DEV_MOUNT_ENV`) stays out of the tray
    let dev = std::env::var_os(crate::media::DEV_MOUNT_ENV).is_some();
    // Start at login from where the app is now (an AppImage may have moved)
    if !dev && config::autostart_enabled() {
        let _ = config::set_autostart(true);
    }
    let tray = match if dev { Err(anyhow::anyhow!("developer test copy")) } else { tray.assume_sni_available(true).spawn().await.map_err(Into::into) } {
        Ok(h) => Some(h),
        Err(e) => {
            log::warn!(
                "no system tray available ({e}). On GNOME install/enable the \
                 'AppIndicator and KStatusNotifierItem Support' extension."
            );
            None
        }
    };
    // Follow the desktop theme and the user's icon preference (the settings
    // window is a separate process, so just re-check every couple of seconds)
    //
    // Also notice sign-in / sign-out done from a settings window we did not
    // start ourselves (eg opened from the app menu), and changes to
    // "Parallel downloads" and "Disable thumbnail caching"
    crate::thumbs::disable(config::Prefs::load().disable_thumbnails);
    {
        let tx = cmd_tx.clone();
        tokio::spawn(async move {
            let config_path = config::config_dir().join("config.toml");
            let prefs_path = config::config_dir().join("prefs.toml");
            let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
            let mut last_config = modified(&config_path);
            // Starts unset so the setting is applied on the first pass
            let mut last_prefs = None;
            loop {
                let prefs = modified(&prefs_path);
                if last_prefs != Some(prefs) {
                    last_prefs = Some(prefs);
                    let prefs = config::Prefs::load();
                    if crate::thumbs::disable(prefs.disable_thumbnails) && prefs.disable_thumbnails {
                        // Those there are go right away
                        std::thread::spawn(|| crate::thumbs::clear(&crate::media::mount_point(), None));
                    }
                    let n = prefs.max_downloads;
                    crate::blob::set_max_downloads(n);
                    log::info!("downloading at most {n} files at once");
                }
                tokio::time::sleep(FILE_CHECK_EVERY).await;
                let config = modified(&config_path);
                if config != last_config {
                    last_config = config;
                    log::info!("configuration changed, reloading");
                    if tx.send(Cmd::Reload).is_err() {
                        break;
                    }
                }
            }
        });
    }
    if let Some(t) = tray.clone() {
        tokio::spawn(async move {
            let conn = zbus::Connection::session().await.ok();
            let mut last = None;
            loop {
                let style = config::Prefs::load().tray_icon;
                let panel = icon::detect_panel(style, conn.as_ref()).await;
                if last != Some(panel) {
                    last = Some(panel);
                    log::info!("tray icon: drawing for a {panel:?} panel (preference: {style:?})");
                    if t.update(|t| t.panel = panel).await.is_none() {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
    }
    // Signals → quit cleanly (unmount)
    {
        let tx = cmd_tx.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::signal;
            let listen = |kind| signal(kind).expect("signal handler");
            let mut term = listen(SignalKind::terminate());
            let mut int = listen(SignalKind::interrupt());
            let mut now = listen(NOW_SIGNAL);
            let mut stay = listen(STAY_SIGNAL);
            let mut unmount = listen(unmount_signal());
            let mut mount = listen(mount_signal());
            loop {
                let cmd = tokio::select! {
                    _ = term.recv() => Cmd::Quit,
                    _ = int.recv() => Cmd::Quit,
                    _ = now.recv() => Cmd::Now,
                    _ = stay.recv() => Cmd::Stay,
                    _ = unmount.recv() => Cmd::Unmount,
                    _ = mount.recv() => Cmd::Refresh,
                };
                if tx.send(cmd).is_err() {
                    break;
                }
            }
        });
    }

    let mut svc = Service {
        tray,
        status: Status::SignedOut,
        saving: Saving::default(),
        shown: None,
        mounted: None,
        config: None,
        changes: 0,
        settled_at: None,
        leaving: false,
        unmounting: false,
        stay_unmounted: false,
        reload_later: false,
        unsaved_since: None,
        inhibitor: None,
        speed: VecDeque::new(),
    };
    let http = server::http_client()?;
    // Changes made through the mounted drive (see `fs::EditRequest`)
    let (edit_tx, mut edit_rx) = mpsc::unbounded_channel::<EditRequest>();
    // The drive we follow, kept from one connection to the next: files being
    // saved refer to its inodes, and it holds changes not sent yet
    let mut sync: Option<DriveSync> = None;
    let mut whose: Option<(String, String)> = None;
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    'account: loop {
        // ---- unmounted by the user ----------------------------------------
        if std::mem::take(&mut svc.stay_unmounted) {
            svc.unmount().await;
            (sync, whose) = (None, None);
            (svc.changes, svc.settled_at, svc.unmounting) = (0, None, false);
            svc.show(Status::Unmounted).await;
            svc.tick().await;
            loop {
                match svc.command(cmd_rx.recv().await).await {
                    // Mount it again, or the account changed
                    Next::Connect | Next::Account => break,
                    Next::Exit => break 'account,
                    Next::Continue => {}
                }
            }
        }

        // ---- load account -------------------------------------------------
        let cfg = Config::load();
        svc.config = cfg.clone();
        svc.reload_later = false;
        let key = match &cfg {
            Some(c) => Some(load_key(c).await),
            None => None,
        };
        let login = match (&cfg, key) {
            (_, Some(Ok(key))) => Some(Login::Key(key)),
            (Some(c), Some(Err(e))) => {
                let token = load_token(c).await;
                if token.is_some() {
                    log::info!("{e}; using the saved session token");
                }
                token.map(Login::Token)
            }
            _ => None,
        };
        let (Some(cfg), Some(mut login)) = (cfg, login) else {
            svc.unmount().await;
            (sync, whose) = (None, None);
            (svc.changes, svc.settled_at) = (0, None);
            svc.show(Status::SignedOut).await;
            open_settings();
            loop {
                match svc.command(cmd_rx.recv().await).await {
                    Next::Account => continue 'account,
                    Next::Exit => break 'account,
                    Next::Connect | Next::Continue => {}
                }
            }
        };

        // ---- connect / follow loop -----------------------------------------
        let mut backoff = RETRY_MIN;
        'connect: loop {
            svc.show(Status::Connecting).await;
            // Commands are still handled while connecting (the network may be
            // slow or half up): Refresh starts over, Quit quits right away
            let res = {
                let attempt = tokio::time::timeout(CONNECT_TIMEOUT, async {
                    let origin = server::normalize_origin(&cfg.server)?;
                    let info = server::discover(&http, &origin).await?;
                    let user_hash = match &login {
                        Login::Key(key) => key.clone(),
                        Login::Token(token) => {
                            let t = server::parse_token(token)?;
                            server::resolve_user_hash(&http, &info, &t).await?
                        }
                    };
                    let who = (origin, user_hash.clone());
                    let same = sync.is_some() && whose.as_ref() == Some(&who);
                    match sync.as_mut().filter(|_| same) {
                        Some(s) => s.info = info,
                        None => {
                            sync = Some(DriveSync::new(info, &user_hash)?);
                            whose = Some(who);
                        }
                    }
                    let s = sync.as_mut().context("no drive")?;
                    let (client, events) = s.connect().await?;
                    Ok::<_, anyhow::Error>((client, events, user_hash, same))
                });
                tokio::pin!(attempt);
                loop {
                    tokio::select! {
                        r = &mut attempt => break r.unwrap_or_else(|_| Err(anyhow::anyhow!(
                            "the server took too long to answer"
                        ))),
                        Some(req) = edit_rx.recv() => offline(req),
                        _ = tick.tick() => if svc.tick().await { break 'account },
                        c = cmd_rx.recv() => match svc.command(c).await {
                            Next::Continue => {}
                            Next::Exit => break 'account,
                            Next::Account => continue 'account,
                            Next::Connect => {
                                log::info!("connecting again");
                                backoff = RETRY_MIN;
                                continue 'connect;
                            }
                        }
                    }
                }
            };

            let (client, mut events, same) = match res {
                Ok((client, events, user_hash, same)) => {
                    if matches!(login, Login::Token(_)) {
                        // Put the key back in the keyring for next time
                        // (unless the user signed out meanwhile)
                        if Config::load().as_ref() == Some(&cfg)
                            && let Err(e) = config::store_secret(&cfg, &user_hash) {
                            log::warn!("{e:#}");
                        }
                        login = Login::Key(user_hash);
                    }
                    (client, events, same)
                }
                Err(e) => {
                    log::warn!("connection failed: {e:#}");
                    // A key from another time: the saved token may be newer
                    if e.is::<crate::sync::WrongKey>()
                        && matches!(login, Login::Key(_))
                        && let Some(token) = load_token(&cfg).await
                    {
                        log::info!("trying the saved session token");
                        login = Login::Token(token);
                        continue 'connect;
                    }
                    svc.show(Status::Offline(e.to_string())).await;
                    // wait for backoff or a command
                    let wait = tokio::time::sleep(backoff);
                    tokio::pin!(wait);
                    loop { tokio::select! {
                        _ = &mut wait => break,
                        Some(req) = edit_rx.recv() => offline(req),
                        _ = tick.tick() => if svc.tick().await { break 'account },
                        c = cmd_rx.recv() => match svc.command(c).await {
                            Next::Continue => {}
                            Next::Exit => break 'account,
                            Next::Account => continue 'account,
                            Next::Connect => {
                                backoff = RETRY_MIN;
                                continue 'connect;
                            }
                        }
                    } }
                    backoff = (backoff * 2).min(RETRY_MAX);
                    continue;
                }
            };
            backoff = RETRY_MIN;
            let Some(sync) = sync.as_mut() else { continue };
            if !same {
                // Another account's drive
                svc.unmount().await;
            }

            // Publish the tree, mounting on first success
            let tree = sync.build_tree().unwrap_or_default();
            let items = tree.item_counts();
            if let Err(e) = publish(&mut svc.mounted, &crate::media::mount_point(), tree, &http, &cmd_tx, &edit_tx, &client, sync.info.max_upload).await {
                log::error!("{e:#}");
                svc.show(Status::Offline(e.to_string())).await;
                // A mount problem won't fix itself: wait for the user
                loop {
                    match svc.command(cmd_rx.recv().await).await {
                        Next::Account | Next::Connect => continue 'account,
                        Next::Exit => break 'account,
                        Next::Continue => {}
                    }
                }
            }
            svc.show(Status::Online { items }).await;
            log::info!(
                "drive loaded ({} shared folders)",
                sync.shared_folder_count()
            );
            let Some(shared) = svc.mounted.as_ref().map(|m| m.shared.clone()) else { continue };
            // Files written to the drive can be uploaded now
            let uploader = sync.account().map(|account| {
                Arc::new(crate::upload::Uploader {
                    http: http.clone(),
                    info: sync.info.clone(),
                    rpc: crate::upload::Rpc::new(client.clone(), account),
                    turn: shared.saver.turn.clone(),
                })
            });
            match &uploader {
                None => log::warn!("no account key in the drive: files can't be uploaded"),
                Some(up) => {
                    let (up, shared) = (up.clone(), shared.clone());
                    let (client, channel) = (client.clone(), up.sign_channel());
                    tokio::spawn(async move {
                        if let Err(e) = client.join(&channel).await {
                            log::info!("won't hear about uploads from other devices: {e:#}");
                        }
                    });
                    tokio::spawn(async move {
                        match up.rpc.storage().await {
                            Ok(s) => *shared.storage() = Some(s),
                            Err(e) => log::info!("the server didn't say how much storage is left: {e:#}"),
                        }
                    });
                }
            }
            svc.speed.clear();
            let signs = uploader.as_ref().map(|u| u.sign_channel()).unwrap_or_default();
            shared.saver.set_uploader(uploader);

            // Follow live changes, rebuilding now and then, and send ours
            let mut dirty = false;
            let mut rebuild_at = Instant::now();
            let mut recount = false;
            let mut commit: Option<Commit> = None;
            let mut commit_at = Instant::now();
            let mut refusals = 0;
            // The connection dropped (rather than Refresh being clicked)
            let mut lost = false;
            loop {
                svc.changes = sync.pending();
                svc.settled_at = sync.settled_at();
                if commit.is_none() && svc.changes > 0 && Instant::now() >= commit_at {
                    let t = Instant::now();
                    match tokio::task::block_in_place(|| sync.begin_commit(&client)) {
                        Ok(c) => {
                            commit = c;
                            commit_at = Instant::now() + t.elapsed() * (COMMIT_SHARE - 1);
                        }
                        Err(e) => {
                            log::warn!("couldn't send changes: {e:#}");
                            commit_at = Instant::now() + RETRY_MIN;
                        }
                    }
                    svc.changes = sync.pending();
                }
                let to_send = commit.is_none() && svc.changes > 0;
                let accepted = async {
                    match commit.as_mut() {
                        Some(c) => c.accepted.as_mut().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    ev = events.recv() => match ev {
                        Some(Event::Live { channel, .. }) if channel == signs => shared.saver.turn.heard(),
                        Some(Event::Live { channel, msg }) => dirty |= sync.on_live(&channel, &msg),
                        Some(Event::Disconnected) | None => {
                            log::warn!("disconnected from server");
                            lost = true;
                            break;
                        }
                    },
                    r = accepted => {
                        // Messages others sent before ours arrived ahead of
                        // the server's confirmation
                        while let Ok(ev) = events.try_recv() {
                            match ev {
                                Event::Live { channel, .. } if channel == signs => shared.saver.turn.heard(),
                                Event::Live { channel, msg } => dirty |= sync.on_live(&channel, &msg),
                                Event::Disconnected => lost = true,
                            }
                        }
                        let Some(c) = commit.take() else { continue };
                        match r {
                            Ok(()) => {
                                refusals = 0;
                                dirty |= sync.finish_commit(c);
                            }
                            Err(e) if lost => log::info!("changes will be sent again: {e:#}"),
                            Err(e) => {
                                refusals += 1;
                                log::warn!("couldn't send changes ({refusals}): {e:#}");
                                commit_at = Instant::now() + RETRY_MIN * refusals;
                                if refusals >= REFUSALS {
                                    refusals = 0;
                                    let n = sync.drop_pending(&format!("{e:#}"));
                                    dirty = true;
                                    notify(&format!("{n} change(s) couldn't be made to your CryptDrive"), &format!("{e:#}")).await;
                                }
                            }
                        }
                        if lost {
                            log::warn!("disconnected from server");
                            break;
                        }
                    }
                    _ = tokio::time::sleep_until(commit_at.into()), if to_send => {}
                    Some(req) = edit_rx.recv() => {
                        if !to_send && commit.is_none() {
                            commit_at = commit_at.max(Instant::now() + GATHER);
                        }
                        accept(sync, &shared, req);
                        while let Ok(req) = edit_rx.try_recv() {
                            accept(sync, &shared, req);
                        }
                        recount = true;
                    }
                    _ = tick.tick() => {
                        if dirty && Instant::now() >= rebuild_at {
                            dirty = false;
                            let t = Instant::now();
                            sync.sync_shared_folders(&client).await;
                            if let Some(tree) = tokio::task::block_in_place(|| sync.build_tree()) {
                                svc.status = Status::Online { items: tree.item_counts() };
                                recount = false;
                                // Changed remotely: open folders are told
                                if let Some(m) = &svc.mounted {
                                    m.show_remote_changes(tree);
                                    m.fetch_sizes(&client);
                                }
                            }
                            rebuild_at = Instant::now() + t.elapsed() * (COMMIT_SHARE - 1);
                        }
                        if std::mem::take(&mut recount) {
                            svc.status = Status::Online { items: shared.tree().item_counts() };
                        }
                        if svc.tick().await {
                            break 'account;
                        }
                        if svc.saving.done() && (svc.reload_later || svc.unmounting) {
                            svc.stay_unmounted = svc.unmounting;
                            continue 'account;
                        }
                    }
                    c = cmd_rx.recv() => match svc.command(c).await {
                        Next::Continue => {}
                        Next::Exit => break 'account,
                        Next::Account => continue 'account,
                        Next::Connect => break,
                    }
                }
            }
            // Offline: uploads wait for the next connection
            shared.saver.set_uploader(None);
            drop(shared);
            // "Remount after a disconnect" is off: unmount and wait for Refresh /
            // Connect and mount. Files still being saved need the connection
            // back, so then it reconnects anyway
            if lost && svc.saving_now().done() && !config::Prefs::load().remount_on_disconnect {
                svc.unmount().await;
                svc.show(Status::Offline("disconnected from the server".into())).await;
                loop {
                    tokio::select! {
                        Some(req) = edit_rx.recv() => offline(req),
                        c = cmd_rx.recv() => match svc.command(c).await {
                            Next::Exit => break 'account,
                            Next::Account => continue 'account,
                            Next::Connect => continue 'connect,
                            Next::Continue => {}
                        }
                    }
                }
            }
        }
    }

    svc.unmount().await;
    if let Some(i) = svc.inhibitor.take() {
        i.stop().await;
    }
    let _ = std::fs::remove_file(status_path());
    // Close the settings window too, whoever opened it
    crate::instance::request_quit_same_build();
    Ok(())
}

/// Not connected: changes are refused
fn offline(req: EditRequest) {
    for tx in [req.accepted, req.committed].into_iter().flatten() {
        let _ = tx.send(Err(crate::edit::Errno(libc::ENETDOWN).into()));
    }
}

/// Make a change: in our view of the drive and the mounted tree now, on the
/// server with the next commit
pub fn accept(sync: &mut DriveSync, shared: &Shared, req: EditRequest) {
    // Files being written can't be renamed or deleted while one is added
    let drafts = req.provided.as_ref().map(|_| shared.drafts());
    if let Some((at, drafts)) = req.provided.as_ref().zip(drafts.as_ref())
        && !at.holds(drafts)
    {
        for tx in [req.accepted, req.committed].into_iter().flatten() {
            let _ = tx.send(Err(crate::saver::Overtaken.into()));
        }
        return;
    }
    let res = sync.accept(&req.space, req.change, req.committed);
    if res.is_ok() {
        if let Some((key, name)) = &req.trash_name {
            sync.name_trashed(key, name);
        }
        shared.change_tree(|tree| sync.touch_tree(tree, &req.touches));
    }
    if let Some(tx) = req.accepted {
        let _ = tx.send(res);
    }
}

/// The settings window is single-instance: launching it again just brings
/// the open one to the front, centred
fn open_settings() {
    if std::env::var_os(crate::media::DEV_MOUNT_ENV).is_some() {
        log::info!("(settings window)");
        return;
    }
    let exe = crate::own_file().unwrap_or_else(|_| "cryptpad-mount".into());
    match std::process::Command::new(exe).arg("--setup").spawn() {
        Ok(mut child) => {
            // Reap it; account changes are picked up by the config watcher
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => log::error!("cannot open settings window: {e}"),
    }
}

/// What to do after a command
enum Next {
    Continue,
    /// Connect (again) now
    Connect,
    /// Read the account again
    Account,
    Exit,
}

/// The service's state, whether connected or not
struct Service {
    tray: Option<ksni::Handle<TrayApp>>,
    status: Status,
    saving: Saving,
    /// What was last shown in the tray and the settings window
    shown: Option<(Status, Saving, bool)>,
    mounted: Option<Mounted>,
    config: Option<Config>,
    /// Changes the server doesn't have yet (other than file contents)
    changes: usize,
    settled_at: Option<Instant>,
    /// Quit once everything is saved
    leaving: bool,
    /// Unmount once everything is saved
    unmounting: bool,
    /// Unmount now, and wait for the user to mount it again
    stay_unmounted: bool,
    /// Signed out (or in somewhere else): follow that once everything is
    /// saved
    reload_later: bool,
    unsaved_since: Option<Instant>,
    inhibitor: Option<crate::inhibit::Inhibitor>,
    /// Bytes uploaded so far, over the last while
    speed: VecDeque<(Instant, u64)>,
}

impl Service {
    fn saving_now(&self) -> Saving {
        let unsaved = self.mounted.as_ref().map(|m| m.shared.unsaved()).unwrap_or_default();
        let speed = self.speed.front().zip(self.speed.back()).and_then(|((t0, b0), (t1, b1))| {
            let secs = t1.duration_since(*t0).as_secs_f64();
            (secs > 2.0 && b1 > b0).then(|| (b1 - b0) as f64 / secs)
        });
        Saving {
            seconds_left: speed.filter(|_| unsaved.files > 0).map(|s| (unsaved.bytes as f64 / s).ceil() as u64),
            unsaved,
            changes: self.changes,
            settling: self.settled_at.is_some_and(|t| t > Instant::now()),
            quitting: self.leaving,
            unmounting: self.unmounting,
            ejected: EJECTED.load(Ordering::Relaxed),
            waiting: self.mounted.as_ref().is_some_and(|m| m.shared.saver.turn.waiting()),
        }
    }

    async fn show(&mut self, status: Status) {
        self.status = status;
        self.publish_status().await;
    }

    /// Show the state, where it changed
    async fn publish_status(&mut self) {
        self.saving = self.saving_now();
        let now = (self.status.clone(), self.saving.clone(), self.mounted.is_some());
        if self.shown.as_ref() == Some(&now) {
            return;
        }
        write_status(&self.status, &self.saving);
        let text = self.saving.text();
        if let Some(t) = &self.tray {
            let mount = self.mounted.as_ref().map(|m| m.path.clone());
            t.update(|t| {
                t.status = self.status.clone();
                t.saving = text;
                t.mount = mount;
            })
            .await;
        }
        self.shown = Some(now);
    }

    /// Once a second. True: everything is saved, and it's time to quit
    async fn tick(&mut self) -> bool {
        if let Some(up) = self.mounted.as_ref().and_then(|m| m.shared.saver.uploader()) {
            self.speed.push_back((Instant::now(), up.turn.sent.load(Ordering::Relaxed)));
            while self.speed.front().is_some_and(|(t, _)| t.elapsed() > SPEED_OVER) {
                self.speed.pop_front();
            }
        }
        self.publish_status().await;
        // Keep the computer on while files are being copied
        if self.saving.done() {
            self.unsaved_since = None;
            if let Some(i) = self.inhibitor.take() {
                i.stop().await;
            }
        } else if self.unsaved_since.get_or_insert_with(Instant::now).elapsed() > INHIBIT_AFTER
            && self.inhibitor.is_none()
            && std::env::var_os(crate::media::DEV_MOUNT_ENV).is_none()
        {
            self.inhibitor = crate::inhibit::start().await;
        }
        self.leaving && self.saving.done()
    }

    async fn command(&mut self, cmd: Option<Cmd>) -> Next {
        match cmd {
            Some(Cmd::OpenFolder) => {
                match &self.mounted {
                    Some(m) => xdg_open(&m.path),
                    None => open_settings(),
                }
                Next::Continue
            }
            Some(Cmd::OpenSettings) => {
                open_settings();
                Next::Continue
            }
            Some(Cmd::Refresh) => Next::Connect,
            Some(Cmd::Reload) => {
                let new = Config::load();
                let same_server = new.is_some() && new.as_ref().map(|c| &c.server) == self.config.as_ref().map(|c| &c.server);
                if matches!(self.status, Status::Online { .. }) && new == self.config {
                    return Next::Continue;
                }
                if !same_server && !self.saving_now().done() {
                    log::info!("the account changed; saving files first");
                    self.reload_later = true;
                    if let Some(m) = &self.mounted {
                        m.shared.saver.hurry();
                    }
                    return Next::Continue;
                }
                Next::Account
            }
            Some(c @ (Cmd::Quit | Cmd::QuitMenu)) => {
                let saving = self.saving_now();
                if saving.ejected
                    && let Some(m) = &self.mounted
                {
                    m.shared.announcer.stop();
                }
                if saving.done() {
                    return Next::Exit;
                }
                let first = !std::mem::replace(&mut self.leaving, true);
                self.unmounting = false;
                if let Some(m) = &self.mounted {
                    m.shared.saver.hurry();
                }
                self.publish_status().await;
                if first {
                    log::info!("saving {} file(s) and {} change(s) before quitting", saving.unsaved.files, saving.changes);
                    if saving.unsaved.files > 0 {
                        let body = "It quits by itself when they're done. Please leave the computer on.";
                        notify(&format!("{}…", saving.text().unwrap_or_default()), body).await;
                    }
                }
                if matches!(c, Cmd::QuitMenu) && saving.unsaved.files > 0 {
                    open_settings();
                }
                Next::Continue
            }
            Some(c @ (Cmd::Unmount | Cmd::UnmountMenu)) => {
                if self.mounted.is_none() || self.leaving {
                    return Next::Continue;
                }
                let saving = self.saving_now();
                if saving.done() {
                    self.stay_unmounted = true;
                    return Next::Account;
                }
                let first = !std::mem::replace(&mut self.unmounting, true);
                if let Some(m) = &self.mounted {
                    m.shared.saver.hurry();
                }
                self.publish_status().await;
                if first && saving.unsaved.files > 0 {
                    let body = "The drive is unmounted when they're done. Please leave the computer on.";
                    notify(&format!("{}…", saving.text().unwrap_or_default()), body).await;
                }
                if matches!(c, Cmd::UnmountMenu) && saving.unsaved.files > 0 {
                    open_settings();
                }
                Next::Continue
            }
            Some(Cmd::Now) if self.unmounting => {
                self.stay_unmounted = true;
                Next::Account
            }
            Some(Cmd::Now) | None => Next::Exit,
            Some(Cmd::Stay) => {
                // (After an eject there's nothing to stay for)
                if !EJECTED.load(Ordering::Relaxed) {
                    self.leaving = false;
                    self.unmounting = false;
                    if let Some(m) = &self.mounted {
                        m.shared.saver.no_hurry();
                    }
                    self.publish_status().await;
                }
                Next::Continue
            }
        }
    }

    /// Unmount the drive and say so, the way the desktop does when a disk is
    /// ejected
    async fn unmount(&mut self) {
        let Some(m) = self.mounted.take() else {
            return;
        };
        let unsaved = m.shared.unsaved();
        if unsaved.files > 0 {
            log::error!("unmounting with {} unsaved file(s)", unsaved.files);
            notify(
                &format!("{} file(s) weren't copied to your CryptDrive", unsaved.files),
                &unsaved.names.join(", "),
            )
            .await;
        }
        let name = m
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| m.path.display().to_string());
        let _ = tokio::task::spawn_blocking(move || drop(m)).await;
        if !EJECTED.load(Ordering::Relaxed) {
            notify(&format!("{name} unmounted"), "Filesystem has been disconnected.").await;
        }
    }
}

/// Signals from the settings window, beside SIGTERM (quit once everything
/// is saved): don't wait for that, and don't quit (or unmount) after all
const NOW_SIGNAL: SignalKind = SignalKind::user_defined1();
const STAY_SIGNAL: SignalKind = SignalKind::user_defined2();

/// Unmount (once everything is saved), and mount again
fn unmount_signal() -> SignalKind {
    SignalKind::from_raw(libc::SIGRTMIN() + 4)
}
fn mount_signal() -> SignalKind {
    SignalKind::from_raw(libc::SIGRTMIN() + 5)
}

/// What the settings window asks of the service
#[derive(Clone, Copy, Debug)]
pub enum Ask {
    Unmount,
    Mount,
    /// While files are copied before quitting or unmounting
    Now,
    Stay,
}

pub fn ask(what: Ask) {
    let Some(s) = read_status() else { return };
    let signal = match what {
        Ask::Unmount => unmount_signal(),
        Ask::Mount => mount_signal(),
        Ask::Now => NOW_SIGNAL,
        Ask::Stay => STAY_SIGNAL,
    };
    // SAFETY: plain syscall; the service wrote its pid, and it's still
    // running (and one of ours, or this fails)
    unsafe {
        libc::kill(s.pid as i32, signal.as_raw_value());
    }
}

/// The drive key from the desktop keyring, which may still be starting (or
/// stuck) at login: don't wait for it forever
async fn load_key(cfg: &Config) -> Result<String> {
    let cfg = cfg.clone();
    match tokio::time::timeout(
        KEYRING_TIMEOUT,
        tokio::task::spawn_blocking(move || config::load_secret(&cfg)),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err(anyhow::anyhow!("the desktop keyring didn't answer")),
    }
}

/// The session token from the desktop keyring, the same way
async fn load_token(cfg: &Config) -> Option<String> {
    let cfg = cfg.clone();
    let load = tokio::task::spawn_blocking(move || config::load_token(&cfg));
    tokio::time::timeout(KEYRING_TIMEOUT, load).await.ok()?.ok()?
}

/// Show a desktop notification (org.freedesktop.Notifications); best effort
pub async fn notify(summary: &str, body: &str) {
    // Developer test copies (see `media::DEV_MOUNT_ENV`) stay quiet
    if std::env::var_os(crate::media::DEV_MOUNT_ENV).is_some() {
        log::info!("(notification) {summary}: {body}");
        return;
    }
    use zbus::zvariant::Value;
    let send = async {
        let conn = zbus::Connection::session().await?;
        let hints: HashMap<&str, Value> = HashMap::from([
            ("desktop-entry", Value::from(crate::APP_ID)),
            ("transient", Value::from(true)),
        ]);
        conn.call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "CryptPad Mount",
                0u32,
                crate::APP_ID,
                summary,
                body,
                Vec::<&str>::new(),
                hints,
                -1i32,
            ),
        )
        .await?;
        Ok::<_, zbus::Error>(())
    };
    match tokio::time::timeout(NOTIFY_TIMEOUT, send).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => log::warn!("couldn't show a notification: {e}"),
        Err(_) => log::warn!("couldn't show a notification: timed out"),
    }
}

/// An error shortened for the tray menu
fn short(s: &str) -> String {
    let s = s.trim().to_string();
    if s.len() > 80 {
        format!(
            "{}…",
            &s[..s
                .char_indices()
                .take(79)
                .last()
                .map(|(i, _)| i)
                .unwrap_or(0)]
        )
    } else {
        s
    }
}

#[allow(clippy::too_many_arguments)]
async fn publish(
    mounted: &mut Option<Mounted>,
    mount_point: &Path,
    tree: Tree,
    http: &reqwest::Client,
    cmd: &mpsc::UnboundedSender<Cmd>,
    edits: &mpsc::UnboundedSender<EditRequest>,
    client: &Client,
    max_file: u64,
) -> Result<()> {
    if let Some(m) = mounted {
        // Reconnected: whatever changed meanwhile is shown
        m.show_remote_changes(tree);
        m.fetch_sizes(client);
        return Ok(());
    }
    if crate::media::needs_password(mount_point) {
        write_status(&Status::WaitingForPassword, &Saving::default());
    }
    prepare_mount_point(mount_point).await?;
    let shared = Arc::new_cyclic(|me| Shared {
        me: me.clone(),
        tree: RwLock::new(Arc::new(tree)),
        blobs: BlobStore::new(http.clone()),
        rt: tokio::runtime::Handle::current(),
        edits: edits.clone(),
        drafts: Default::default(),
        saver: Default::default(),
        storage: Default::default(),
        max_file: crate::upload::largest_file(max_file),
        announcer: Default::default(),
    });
    // Programs looking at the drive wait for the files' sizes from the start
    shared.blobs.expect_sizes();
    let watcher = fs::MountWatcher::start(mount_point);
    let session = match fs::mount(shared.clone(), mount_point, config::Prefs::load().mount_as) {
        Ok(s) => s,
        Err(e) => {
            drop(watcher);
            crate::media::lock(mount_point);
            return Err(e);
        }
    };
    log::info!("mounted at {}", mount_point.display());
    shared.announcer.start(mount_point);
    // Unmounting from the file manager (its eject button) or the command
    // line counts as "Unmount and quit"
    let eject_watch = {
        let (tx, path) = (cmd.clone(), mount_point.to_path_buf());
        tokio::spawn(async move {
            while fs::is_cryptpad_mount(&path) {
                tokio::time::sleep(FILE_CHECK_EVERY).await;
            }
            log::info!("{} was unmounted from outside the app; quitting", path.display());
            EJECTED.store(true, Ordering::Relaxed);
            let _ = tx.send(Cmd::Quit);
        })
        .abort_handle()
    };
    let saver = tokio::spawn(crate::saver::run(shared.clone())).abort_handle();
    let m = mounted.insert(Mounted {
        session: Some(session),
        watcher: Some(watcher),
        eject_watch,
        saver,
        thumbnails: {
            let shared = shared.clone();
            crate::thumbs::keep_in_memory(mount_point, Box::new(move || shared.tree()))
        },
        shared,
        path: mount_point.to_path_buf(),
    });
    m.fetch_sizes(client);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tray menu's items, greyed out ones in brackets
    fn menu(status: Status, mounted: bool) -> Vec<String> {
        let tray = TrayApp {
            status,
            saving: None,
            panel: icon::Panel::Dark,
            mount: mounted.then(|| "/media/u/CryptPad/CryptDrive".into()),
            cmd: mpsc::unbounded_channel().0,
        };
        let items = ksni::Tray::menu(&tray).into_iter().filter_map(|i| match i {
            ksni::MenuItem::Standard(i) => Some(if i.enabled { i.label } else { format!("[{}]", i.label) }),
            _ => None,
        });
        items.skip(4).collect()
    }

    #[test]
    fn tray_menu_offers_what_makes_sense() {
        let online = Status::Online { items: ItemCounts { drive: 1, trash: 0 } };
        assert_eq!(menu(online, true), ["Unmount", "Unmount and quit"]);
        assert_eq!(menu(Status::Offline("no network".into()), true), ["Unmount", "Unmount and quit"]);
        assert_eq!(menu(Status::Offline("no network".into()), false), ["Mount", "Quit"]);
        assert_eq!(menu(Status::Unmounted, false), ["Mount", "Quit"]);
        assert_eq!(menu(Status::Connecting, false), ["[Mount]", "Quit"]);
        assert_eq!(menu(Status::SignedOut, false), ["[Mount]", "Quit"]);
    }
}
