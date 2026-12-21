//! The setup window: explains how to copy the login token from a browser
//! tab where the user is signed in, checks it and stores it

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use eframe::egui::{self, Color32, RichText, Ui, vec2};

use crate::config::{self, Config, MountAs};
use crate::icon::{self, IconStyle};
use crate::server;
use crate::sync::DriveSync;
use crate::x11::X11;

/// Size of the window's contents (points)
const WINDOW_SIZE: [f32; 2] = [720.0, 612.0];
/// Gap between the window edges and its contents (points)
const MARGIN: i8 = 18;
/// Width of the server and session token fields
const INPUT_WIDTH: f32 = 240.0;
/// Room kept below the scrolling part for the bottom bar
const BOTTOM_BAR_HEIGHT: f32 = 88.0;
/// Gap between the stacked checkboxes in the bottom bar
const CHECKBOX_GAP: f32 = 2.0;
const CHECKBOX_COLUMN_GAP: f32 = 12.0;
/// Focus must stay elsewhere this long before the window auto-hides
const AUTO_HIDE_AFTER: Duration = Duration::from_millis(150);
/// How often to check whether the desktop's "Always on Top" was toggled
const X11_CHECK_EVERY: Duration = Duration::from_millis(250);
/// Window managers ignore "keep on top" until the window is on screen, so
/// the saved setting is applied (and the window placed in the tray's corner
/// once its frame is known) this long after the window appears
const APPLY_LEVEL_AFTER: Duration = Duration::from_millis(300);
/// How long the window manager's state is ignored while it catches up with
/// a change made here (at startup, or from the checkbox)
const WM_SETTLE: Duration = Duration::from_millis(2000);
const WM_SETTLE_AFTER_CLICK: Duration = Duration::from_millis(1500);
/// How often to look whether the drive has been unmounted after signing out
const UNMOUNT_CHECK_EVERY: Duration = Duration::from_millis(250);
/// Share of the account section's width for the details beside the status
const DETAILS_SHARE: f32 = 0.57;
/// How long the background service may take to pick up a new sign-in
const SERVICE_CATCH_UP: Duration = Duration::from_secs(3);
/// After this long, stop waiting for the background service to unmount
const UNMOUNT_WAIT: Duration = Duration::from_secs(10);
/// Frames drawn before the developer screenshot is taken
const SCREENSHOT_AFTER_FRAMES: u32 = 10;

const OK_GREEN: Color32 = Color32::from_rgb(40, 160, 70);
const WARN_ORANGE: Color32 = Color32::from_rgb(200, 120, 0);
const ERROR_RED: Color32 = Color32::from_rgb(210, 60, 60);

#[derive(Clone)]
enum Phase {
    Idle,
    Working(String),
    Done,
    Failed(String),
    /// Signed out: nothing is stored any more
    SignedOut,
}

/// "Sign out" was clicked; the background service then unmounts the drive
struct SignedOut {
    at: Instant,
    /// The drive was mounted at the time
    was_mounted: bool,
    mount_point: PathBuf,
}

struct SetupApp {
    server: String,
    token: String,
    /// The token was typed here, and isn't stored anywhere yet
    token_typed: bool,
    /// The saved token, once the keyring has answered
    saved_token: Arc<Mutex<Option<String>>>,
    autostart: bool,
    /// The account this device is signed in to, if any
    existing: Option<Config>,
    /// Progress of "Connect and mount", updated from a worker thread
    phase: Arc<Mutex<Phase>>,
    signed_out: Option<SignedOut>,
    /// The account was re-read after the last successful "Connect and mount"
    account_reloaded: bool,
    /// When the last "Connect and mount" succeeded
    connected_at: Option<Instant>,
    prefs: config::Prefs,
    logo: Option<egui::TextureHandle>,
    /// Frames drawn so far (for the developer screenshot switch)
    frames: u32,
    x11: Option<X11>,
    own_window: Option<u32>,
    /// Ignore the window manager's state until then (it is catching up with us)
    ignore_wm_until: Option<Instant>,
    /// When to apply the saved keep-on-top setting once the window is up
    apply_level_at: Option<Instant>,
    /// The window has had focus at least once (auto-hide waits for that)
    auto_hide_armed: bool,
    unfocused_since: Option<Instant>,
    /// Quitting once everything is copied is what the user wants
    waiting_is_fine: bool,
    /// "Quit now…" was clicked once
    lose_files: bool,
    /// "Disable thumbnail caching" was just turned on: what else to do
    thumbnails_advice: Option<Vec<String>>,
}

/// Open the setup window, or bring the open one to the front
pub fn run() -> Result<()> {
    // Only one settings window; screenshot runs skip this
    let screenshot_run = std::env::var_os("CRYPTPAD_MOUNT_SCREENSHOT").is_some();
    let lock = crate::daemon::lock_file(&format!("{}.settings.lock", crate::APP_ID));
    if !screenshot_run && lock.is_none() {
        if crate::x11::available() {
            match crate::x11::raise_existing_settings_window() {
                Ok(()) => log::info!("settings window already open: brought it to the front"),
                Err(e) => log::warn!("{e:#}"),
            }
        } else {
            log::info!("the settings window is already open");
        }
        return Ok(());
    }
    let _lock = lock;

    let app = SetupApp::new();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("CryptPad Mount")
        .with_app_id(crate::APP_ID)
        .with_inner_size(WINDOW_SIZE)
        // Everything fits at this size and not below
        .with_min_inner_size(WINDOW_SIZE)
        .with_window_level(window_level(app.prefs.always_on_top));
    if let Some(i) = icon::window_icon() {
        viewport = viewport.with_icon(Arc::new(i));
    }
    // Open next to the tray icon (see `x11::its_monitor`)
    let position = crate::x11::available()
        .then(|| crate::x11::initial_position(WINDOW_SIZE))
        .flatten();
    if let Some(p) = position {
        viewport = viewport.with_position(p);
    }
    let mut options = eframe::NativeOptions {
        viewport,
        centered: position.is_none(),
        ..Default::default()
    };
    // Use X11 (XWayland): Wayland doesn't let apps stay on top, raise or
    // position their own windows, and this way GNOME and KDE behave the same
    if crate::x11::available() {
        options.event_loop_builder = Some(Box::new(|b| {
            use winit::platform::x11::EventLoopBuilderExtX11;
            b.with_x11();
        }));
    }
    eframe::run_native(
        "CryptPad Mount",
        options,
        Box::new(|cc| {
            setup_style(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow!("couldn't open the window: {e}"))
}

/// Follows the desktop's light or dark mode; text boxes have the same
/// colour as the window background and are told apart by their outline
fn setup_style(ctx: &egui::Context) {
    ctx.set_visuals_of(
        egui::Theme::Dark,
        visuals(egui::Visuals::dark(), 40, 75, 175),
    );
    ctx.set_visuals_of(
        egui::Theme::Light,
        visuals(egui::Visuals::light(), 242, 190, 60),
    );

    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = vec2(8.0, 8.0);
        s.spacing.interact_size.y = 22.0;
        s.spacing.button_padding = vec2(8.0, 3.0);
    });
}

/// `background` for the window and text boxes, `outline` around text boxes
/// and buttons, `text` for labels (all grey levels)
fn visuals(mut v: egui::Visuals, background: u8, outline: u8, text: u8) -> egui::Visuals {
    let background = Color32::from_gray(background);
    v.panel_fill = background;
    v.window_fill = background;
    v.text_edit_bg_color = Some(background);
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, Color32::from_gray(outline));
    v.widgets.noninteractive.fg_stroke.color = Color32::from_gray(text);
    v
}

fn window_level(on_top: bool) -> egui::WindowLevel {
    if on_top {
        egui::WindowLevel::AlwaysOnTop
    } else {
        egui::WindowLevel::Normal
    }
}

/// A line of status as tall as a row of the account grid beside it, so the
/// two line up
fn row<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) {
    let height = ui.spacing().interact_size.y;
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_height(height);
            add(ui);
        },
    );
}

/// Text with `**` around the parts that stand out, a little larger than usual
fn emphasised(ui: &mut Ui, text: &str) {
    let mut font = egui::TextStyle::Body.resolve(ui.style());
    font.size += 3.0;
    let (plain, strong) = (ui.visuals().text_color(), ui.visuals().strong_text_color());
    let mut job = egui::text::LayoutJob::default();
    for (i, part) in text.split("**").enumerate() {
        let colour = if i % 2 == 1 { strong } else { plain };
        job.append(part, 0.0, egui::TextFormat::simple(font.clone(), colour));
    }
    ui.label(job);
}

/// "Clear system thumbnails on unmount", greyed out on systems without the
/// usual folder for them. Its tooltip shows at once, and says where that is
fn thumbnails_option(ui: &mut Ui, clear: &mut bool) {
    let folder = crate::thumbs::system_folder();
    let found = folder.as_ref().is_some_and(|f| f.is_dir());
    let path = folder.map_or("~/.cache/thumbnails".into(), |f| {
        let home = dirs::home_dir().and_then(|h| Some(format!("~/{}", f.strip_prefix(h).ok()?.display())));
        home.unwrap_or_else(|| f.display().to_string())
    });
    let option = ui.add_enabled(found, egui::Checkbox::new(clear, "Clear system thumbnails on unmount"));
    if option.contains_pointer() {
        option.show_tooltip_text(match found {
            true => format!(
                "Removes the thumbnails of your drive's files from {path} whenever the drive is \
                 unmounted. Thumbnails of other files are never touched.\n\nWhen off, they're kept \
                 in memory (never on the disk) until you log out of your computer or sign out here.\n\n\
                 Worth keeping on with \"Disable thumbnail caching\" too: it also removes any left from before."
            ),
            false => format!("This system has no thumbnails folder ({path}), so there's nothing to clear."),
        });
    }
}

fn section(ui: &mut Ui, title: &str) {
    ui.add_space(6.0);
    ui.label(RichText::new(title).strong().size(15.0));
    ui.separator();
}

impl SetupApp {
    fn new() -> Self {
        let existing = Config::load();
        let mut app = Self {
            server: existing
                .as_ref()
                .map(|c| c.server.clone())
                .unwrap_or_default(),
            token: String::new(),
            token_typed: false,
            saved_token: Default::default(),
            autostart: existing.is_none() || config::autostart_enabled(),
            existing,
            phase: Arc::new(Mutex::new(Phase::Idle)),
            signed_out: None,
            account_reloaded: false,
            connected_at: None,
            prefs: config::Prefs::load(),
            logo: None,
            frames: 0,
            x11: None,
            own_window: None,
            ignore_wm_until: None,
            apply_level_at: None,
            auto_hide_armed: false,
            unfocused_since: None,
            waiting_is_fine: false,
            lose_files: false,
            thumbnails_advice: None,
        };
        crate::browser::look();
        if let Some(d) = config::Draft::load()
            && !d.server.trim().is_empty()
        {
            app.server = d.server;
        }
        config::delete_token_file();
        // (The keyring may ask for a password first: don't wait for it)
        if let Some(cfg) = app.existing.clone().filter(|_| app.prefs.save_token) {
            let saved = app.saved_token.clone();
            std::thread::spawn(move || {
                let token = config::load_token(&cfg);
                *saved.lock().unwrap() = token;
            });
        }
        app
    }

    /// Remember the server as typed, in memory only (see `config::Draft`)
    fn save_draft(&self) {
        let draft = config::Draft {
            server: self.server.clone(),
        };
        if let Err(e) = draft.save() {
            log::warn!("couldn't remember the typed settings: {e:#}");
        }
    }

    /// Check the token, unlock and load the drive, then save everything; runs
    /// on its own thread and reports through `phase`
    fn start(&mut self, ctx: &egui::Context) {
        self.signed_out = None;
        self.account_reloaded = false;
        let server_in = self.server.clone();
        // Left in the field, so a failed attempt can be retried
        let save_token = self.prefs.save_token;
        let token = self.token.clone();
        let autostart = self.autostart;
        let phase = self.phase.clone();
        let ctx = ctx.clone();
        *phase.lock().unwrap() = Phase::Working("Contacting server…".into());
        std::thread::spawn(move || {
            let set = |p: Phase| {
                *phase.lock().unwrap() = p;
                ctx.request_repaint();
            };
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => return set(Phase::Failed(e.to_string())),
            };
            let res: Result<()> = rt.block_on(async {
                let t = server::parse_token(&token)?;
                let origin = match (&t.origin, server_in.trim()) {
                    (Some(o), s) if !s.is_empty() => {
                        let (a, b) = (server::normalize_origin(o)?, server::normalize_origin(s)?);
                        if a != b {
                            return Err(anyhow!(
                                "the token was copied from {a} but the server field says {b}"
                            ));
                        }
                        a
                    }
                    (Some(o), _) => server::normalize_origin(o)?,
                    (None, s) => server::normalize_origin(s)?,
                };
                let http = server::http_client()?;
                let info = server::discover(&http, &origin).await?;
                set(Phase::Working("Unlocking your drive…".into()));
                let user_hash = server::resolve_user_hash(&http, &info, &t).await?;
                set(Phase::Working("Loading your drive…".into()));
                let mut sync = DriveSync::new(info, &user_hash)?;
                let _conn = sync.connect().await?;
                let cfg = Config {
                    server: origin.clone(),
                    label: String::new(),
                };
                // Signing in to another account replaces the old one
                if let Some(old) = Config::load()
                    && config::load_secret(&old).ok().as_deref() != Some(&user_hash)
                {
                    crate::thumbs::clear_all(&crate::media::mount_point());
                    if old.server != cfg.server {
                        config::forget_secrets()?;
                    }
                }
                config::store_secret(&cfg, &user_hash)?;
                match save_token {
                    true => config::store_token(&cfg, &token)?,
                    false => config::delete_token(&cfg)?,
                }
                cfg.save()?;
                config::Draft::delete();
                config::set_autostart(autostart)?;
                Ok(())
            });
            match res {
                Ok(()) => {
                    // Setup was started by hand, with no background service yet
                    if let Some(lock) = crate::daemon::try_lock() {
                        drop(lock);
                        if let Ok(exe) = crate::own_file() {
                            let _ = std::process::Command::new(exe).arg("--background").spawn();
                        }
                    }
                    set(Phase::Done)
                }
                Err(e) => set(Phase::Failed(format!("{e:#}"))),
            }
        });
    }

    /// "Save token to secure keyring" was clicked: do that for the account
    /// that's signed in
    fn save_token_setting(&self) {
        let Some(cfg) = self.existing.clone() else { return };
        let token = self.prefs.save_token.then(|| self.token.trim().to_string());
        // (One just typed is saved once it has been checked)
        if token.as_ref().is_some_and(|t| t.is_empty()) || (token.is_some() && self.token_typed) {
            return;
        }
        std::thread::spawn(move || {
            let res = match token {
                Some(t) => config::store_token(&cfg, &t),
                None => config::delete_token(&cfg),
            };
            if let Err(e) = res {
                log::warn!("{e:#}");
            }
        });
    }

    fn save_prefs(&self) {
        if let Err(e) = self.prefs.save() {
            log::warn!("couldn't save preferences: {e:#}");
        }
    }

    /// Follow the window manager's "Always on Top" state (eg toggled from
    /// the GNOME or KDE window menu) and remember it
    fn sync_keep_on_top(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if self.own_window.is_none() {
            self.own_window = frame.window_handle().ok().and_then(|h| match h.as_raw() {
                RawWindowHandle::Xlib(x) => Some(x.window as u32),
                RawWindowHandle::Xcb(x) => Some(x.window.get()),
                _ => None,
            });
            if self.own_window.is_some() {
                self.x11 = X11::connect().ok();
                let now = Instant::now();
                self.apply_level_at = Some(now + APPLY_LEVEL_AFTER);
                self.ignore_wm_until = Some(now + WM_SETTLE);
            }
        }
        let (Some(x), Some(w)) = (&self.x11, self.own_window) else {
            return;
        };
        ctx.request_repaint_after(X11_CHECK_EVERY);
        if self.apply_level_at.is_some_and(|t| Instant::now() >= t) {
            self.apply_level_at = None;
            if let Err(e) = x.set_above(w, self.prefs.always_on_top) {
                log::warn!("couldn't change keep on top: {e:#}");
            }
            // It normally already is there, as it was created there
            if let Err(e) = x.move_to_corner(w) {
                log::warn!("couldn't move the window to the tray's corner: {e:#}");
            }
        }
        if self.ignore_wm_until.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let above = x.is_above(w);
        if above != self.prefs.always_on_top {
            self.prefs.always_on_top = above;
            self.save_prefs();
        }
    }

    /// The checkbox was clicked: tell the window manager, which then shows
    /// the same state in its own window menu
    fn set_keep_on_top(&mut self, ctx: &egui::Context, on_top: bool) {
        self.prefs.always_on_top = on_top;
        self.save_prefs();
        match (&self.x11, self.own_window) {
            (Some(x), Some(w)) => {
                if let Err(e) = x.set_above(w, on_top) {
                    log::warn!("couldn't change keep on top: {e:#}");
                }
            }
            _ => ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(window_level(on_top))),
        }
        self.ignore_wm_until = Some(Instant::now() + WM_SETTLE_AFTER_CLICK);
    }

    /// For development: with `CRYPTPAD_MOUNT_SCREENSHOT=/path/file.png`, save
    /// a picture of the window once it has settled, then exit
    fn developer_screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = std::env::var_os("CRYPTPAD_MOUNT_SCREENSHOT") else {
            return;
        };
        self.frames += 1;
        if self.frames == SCREENSHOT_AFTER_FRAMES {
            let ctx2 = ctx.clone();
            let cb = egui::ScreenshotCallback::new(move |img| {
                let [w, h] = img.resolution();
                let rgba: Vec<u8> = img
                    .pixels()
                    .iter()
                    .flat_map(|c| c.to_srgba_unmultiplied())
                    .collect();
                let path = std::path::Path::new(&path);
                if let Err(e) = icon::write_png(path, w as u32, h as u32, &rgba) {
                    log::error!("couldn't save screenshot: {e:#}");
                }
                ctx2.send_viewport_cmd(egui::ViewportCommand::Close);
                ctx2.request_repaint();
            });
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(cb));
        }
        ctx.request_repaint();
    }

    fn load_logo(&mut self, ctx: &egui::Context) {
        if self.logo.is_some() {
            return;
        }
        if let Some(i) = icon::window_icon() {
            let size = [i.width as usize, i.height as usize];
            let img = egui::ColorImage::from_rgba_unmultiplied(size, &i.rgba);
            self.logo = Some(ctx.load_texture("logo", img, Default::default()));
        }
    }

    /// Logo, title and what the app does
    fn header(&self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if let Some(t) = &self.logo {
                ui.add(egui::Image::new((t.id(), vec2(40.0, 40.0))));
            }
            ui.vertical(|ui| {
                ui.label(RichText::new("Mount your CryptDrive").size(22.0).strong());
                ui.label(RichText::new("End-to-end encrypted").weak());
            });
        });
    }

    /// The account this device is signed in to (with a way to sign out) on
    /// the left; on the right, always the mount status and how connecting is
    /// going
    fn account(&mut self, ui: &mut Ui, phase: &Phase) {
        section(ui, "Account");
        // Details (with the long mount point path) get more room than status
        let width = ui.available_width();
        let gap = ui.spacing().item_spacing.x * 2.0;
        let details_width = (width * DETAILS_SHARE).floor();
        let top_down = egui::Layout::top_down(egui::Align::Min);
        let sign_out = ui
            .horizontal_top(|ui| {
                let clicked = ui
                    .allocate_ui_with_layout(vec2(details_width, 0.0), top_down, |ui| {
                        ui.set_width(details_width);
                        self.account_details(ui)
                    })
                    .inner;
                ui.add_space(gap);
                let connect = ui
                    .allocate_ui_with_layout(vec2(ui.available_width(), 0.0), top_down, |ui| {
                        let busy = self.status(ui, phase);
                        let connect = self.connect_button(ui, busy);
                        self.mount_method(ui, busy);
                        connect
                    })
                    .inner;
                (clicked, connect)
            })
            .inner;
        let (sign_out, connect) = sign_out;
        if connect {
            match self.can_remount() {
                true => {
                    *self.phase.lock().unwrap() = Phase::Idle;
                    crate::daemon::ask(crate::daemon::Ask::Mount);
                }
                false => self.start(&ui.ctx().clone()),
            }
        }
        if sign_out {
            self.start_sign_out(&ui.ctx().clone());
        }
    }

    /// Forget the account (the keyring may ask for a password first, so in
    /// the background)
    fn start_sign_out(&mut self, ctx: &egui::Context) {
        *self.phase.lock().unwrap() = Phase::Working("Signing out…".into());
        let (phase, ctx) = (self.phase.clone(), ctx.clone());
        std::thread::spawn(move || {
            let done = match config::sign_out() {
                Ok(()) => Phase::SignedOut,
                Err(e) => Phase::Failed(format!("You're still signed in: {e:#}. Unlock it and try again.")),
            };
            *phase.lock().unwrap() = done;
            ctx.request_repaint();
        });
    }

    /// Signed out: the background service unmounts the drive by itself
    fn signed_out(&mut self) {
        self.existing = None;
        self.signed_out = Some(SignedOut {
            at: Instant::now(),
            was_mounted: crate::fs::is_cryptpad_mount(&crate::media::mount_point()),
            mount_point: crate::media::mount_point(),
        });
        self.server.clear();
        self.token.clear();
        self.token_typed = false;
        *self.saved_token.lock().unwrap() = None;
        *self.phase.lock().unwrap() = Phase::Idle;
        // (`config::sign_out` turned off auto-hide)
        self.prefs.auto_hide = false;
    }

    /// Server and mount point; returns whether "Sign out" was clicked
    fn account_details(&self, ui: &mut Ui) -> bool {
        let Some(cfg) = &self.existing else {
            row(ui, |ui| ui.label(RichText::new("Not signed in on this computer.").weak()));
            return false;
        };
        egui::Grid::new("account")
            .num_columns(2)
            .spacing(vec2(10.0, 6.0))
            .show(ui, |ui| {
                ui.label(RichText::new("Server").weak());
                ui.label(&cfg.server);
                ui.end_row();
                ui.label(RichText::new("Mount point").weak());
                ui.label(crate::media::mount_point().display().to_string());
                ui.end_row();
            });
        ui.add_space(2.0);
        let copying = crate::daemon::read_status().is_some_and(|s| !s.saving.done());
        let busy = matches!(*self.phase.lock().unwrap(), Phase::Working(_));
        ui.add_enabled(!copying && !busy, egui::Button::new("Sign out and forget this device"))
            .on_hover_text(
                "Unmount the drive, and remove your keys, the server and everything else about the \
                 account from this computer",
            )
            .on_disabled_hover_text(match copying {
                true => "Files are still being copied to your CryptDrive",
                false => "One moment…",
            })
            .clicked()
    }

    /// Mount status, then the outcome of "Connect and mount"; kept live.
    /// Returns whether something is under way (a spinner is showing)
    fn status(&self, ui: &mut Ui, phase: &Phase) -> bool {
        ui.ctx().request_repaint_after(UNMOUNT_CHECK_EVERY);
        let spinning = |ui: &mut Ui, text: &str| {
            row(ui, |ui| {
                ui.spinner();
                ui.label(text);
            });
        };
        if let Phase::Working(m) = phase {
            spinning(ui, m);
            return true;
        }
        let mut busy = false;
        if let Some(s) = &self.signed_out {
            let mounted = crate::fs::is_cryptpad_mount(&s.mount_point);
            if !s.was_mounted {
                row(ui, |ui| ui.colored_label(WARN_ORANGE, "Signed out."));
            } else if !mounted {
                row(ui, |ui| ui.colored_label(WARN_ORANGE, "Signed out. The drive has been unmounted."));
            } else if s.at.elapsed() < UNMOUNT_WAIT {
                spinning(ui, "Signed out. Unmounting…");
                busy = true;
            } else {
                ui.colored_label(
                    ERROR_RED,
                    "Signed out, but the drive is still mounted. Use \"Unmount and quit\" to \
                     unmount it.",
                );
            }
        } else if self.existing.is_some() {
            busy = self.mount_status(ui, phase);
        } else {
            row(ui, |ui| ui.label(RichText::new("○ Not mounted").weak()));
        }
        if let Phase::Failed(m) = phase {
            ui.colored_label(ERROR_RED, format!("✖ {m}"));
        }
        busy
    }

    /// Signed in: what the background service reports. "All set" only once
    /// the drive is really mounted. Returns whether a spinner is showing
    fn mount_status(&self, ui: &mut Ui, phase: &Phase) -> bool {
        use crate::daemon::ServiceState;
        let mounted = crate::fs::is_cryptpad_mount(&crate::media::mount_point());
        let mut service = crate::daemon::read_status();
        // Just connected: the service hasn't picked up the new account yet,
        // so an error it reported before doesn't count
        let just_connected = self.connected_at.is_some_and(|t| t.elapsed() < SERVICE_CATCH_UP);
        let before = [ServiceState::Offline, ServiceState::Unmounted];
        if just_connected && service.as_ref().is_some_and(|s| before.contains(&s.state)) {
            service = None;
        }
        let state = service.as_ref().map(|s| s.state);
        let files = service.as_ref().and_then(|s| s.files);
        let trash = service.as_ref().and_then(|s| s.trash);
        let saving = service.as_ref().map(|s| s.saving.clone()).unwrap_or_default();
        let detail = service.and_then(|s| s.detail).unwrap_or_default();
        let done = matches!(phase, Phase::Done);
        if mounted {
            row(ui, |ui| {
                ui.colored_label(OK_GREEN, "● Mounted");
                if ui.button("Open ↗").on_hover_text("Open the drive in your file manager").clicked() {
                    let _ = std::process::Command::new("xdg-open")
                        .arg(crate::media::mount_point())
                        .spawn();
                }
            });
            if state == Some(ServiceState::Offline) {
                ui.colored_label(WARN_ORANGE, format!("Offline, reconnecting: {detail}"));
            }
            match saving.parts() {
                Some((what, left)) => {
                    row(ui, |ui| {
                        ui.spinner();
                        ui.add(egui::Label::new(what).truncate());
                    });
                    ui.label(left);
                    let note = match (saving.quitting, saving.unmounting) {
                        (true, _) => "Quits by itself when they're done.",
                        (_, true) => "Unmounts by itself when they're done.",
                        _ => "You can use them already.",
                    };
                    ui.label(RichText::new(note).weak());
                }
                None => {
                    ui.colored_label(OK_GREEN, "✔ All set!");
                }
            }
            if let Some(files) = files {
                ui.label(format!("{} in your drive.", crate::daemon::items_text(files)));
            }
            if let Some(trash) = trash {
                ui.label(RichText::new(format!("{} from your drive in the trash.", crate::daemon::items_text(trash))).weak());
            }
            return false;
        }
        let spinning = |ui: &mut Ui, text: &str| {
            row(ui, |ui| {
                ui.spinner();
                ui.label(text);
            });
            true
        };
        if let Some((what, left)) = saving.parts() {
            // Ejected from the file manager, but not done yet
            row(ui, |ui| {
                ui.spinner();
                ui.add(egui::Label::new(what).truncate());
            });
            ui.label(left);
            ui.label(RichText::new("The drive isn't mounted any more. Quits by itself when they're done.").weak());
            return true;
        }
        match state {
            Some(ServiceState::Offline) => {
                row(ui, |ui| ui.colored_label(ERROR_RED, "✖ Not mounted"));
                ui.colored_label(ERROR_RED, detail);
                false
            }
            Some(ServiceState::WaitingForPassword) => spinning(ui, "Waiting for your password…"),
            Some(ServiceState::Connecting | ServiceState::Online) => {
                spinning(ui, if done { "Mounting…" } else { "Connecting…" })
            }
            // (Unmounted by the user)
            Some(ServiceState::Unmounted) => {
                row(ui, |ui| ui.label("○ Not mounted"));
                false
            }
            _ if done || just_connected => spinning(ui, "Starting…"),
            _ => {
                row(ui, |ui| ui.label(RichText::new("○ Not mounted").weak()));
                false
            }
        }
    }

    /// "Connect and mount", under the status while the drive isn't
    /// mounted; greyed out while connecting (`busy`). Returns whether it was
    /// clicked
    /// "Unmount and quit" while files are still being copied: the service
    /// waits for them by itself; this says so, and offers the alternatives
    fn still_copying(&mut self, ctx: &egui::Context) {
        use crate::daemon::{Ask, ask};
        let saving = crate::daemon::read_status().map(|s| s.saving).unwrap_or_default();
        let quitting = saving.quitting;
        if !quitting && !saving.unmounting {
            self.waiting_is_fine = false;
            self.lose_files = false;
            return;
        }
        let files = saving.unsaved.files;
        if self.waiting_is_fine || files == 0 {
            return;
        }
        ctx.request_repaint_after(UNMOUNT_CHECK_EVERY);
        let them = if files == 1 { "it" } else { "them" };
        egui::Modal::new(egui::Id::unique("still_copying")).show(ctx, |ui| {
            ui.set_width(430.0);
            ui.heading("Files are still being copied");
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                ui.label(saving.text().unwrap_or_default());
            });
            let mut names = saving.unsaved.names.join(", ");
            if files > saving.unsaved.names.len() {
                names += ", …";
            }
            ui.label(RichText::new(names).weak());
            ui.add_space(6.0);
            ui.label(format!(
                "If you {} now, you lose {them}: until {} on the server, {} only in this computer's memory.",
                if quitting { "quit" } else { "unmount" },
                if files == 1 { "it's" } else { "they're" },
                if files == 1 { "it's" } else { "they're" },
            ));
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .button(RichText::new(if quitting { "Wait, then quit" } else { "Wait, then unmount" }).strong())
                    .on_hover_text(match quitting {
                        true => "Unmounts and quits by itself when everything is copied",
                        false => "Unmounts by itself when everything is copied",
                    })
                    .clicked()
                {
                    self.waiting_is_fine = true;
                }
                if !saving.ejected && ui.button(if quitting { "Don't quit" } else { "Don't unmount" }).clicked() {
                    ask(Ask::Stay);
                    // (The service takes a moment to say so)
                    self.waiting_is_fine = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = match (self.lose_files, files) {
                        (false, _) if quitting => "Quit now…".to_string(),
                        (false, _) => "Unmount now…".to_string(),
                        (true, 1) => "Really lose 1 file".to_string(),
                        (true, n) => format!("Really lose {n} files"),
                    };
                    if ui.button(RichText::new(label).color(ERROR_RED)).clicked() {
                        match self.lose_files {
                            true => ask(Ask::Now),
                            false => self.lose_files = true,
                        }
                    }
                });
            });
        });
    }

    /// "Disable thumbnail caching" was turned on: what else to do. Stays until
    /// it's answered
    fn advise_on_thumbnails(&mut self, ctx: &egui::Context) {
        let Some(advice) = &self.thumbnails_advice else { return };
        let popup = egui::Modal::new(egui::Id::unique("thumbnails_advice")).show(ctx, |ui| {
            ui.set_width(580.0);
            ui.heading("Warning about thumbnails");
            ui.add_space(6.0);
            for paragraph in advice {
                emphasised(ui, paragraph);
                ui.add_space(4.0);
            }
            ui.add_space(4.0);
            ui.button("I understand my file browser might try to make thumbnails and reveal filepaths").clicked()
        });
        if popup.inner {
            self.thumbnails_advice = None;
        }
    }

    /// What the drive looks like to other programs; fixed while it's mounted
    fn mount_method(&mut self, ui: &mut Ui, busy: bool) {
        let mounted = crate::fs::is_cryptpad_mount(&crate::media::mount_point());
        let before = self.prefs.mount_as;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(RichText::new("Mount method:").weak());
            ui.add_enabled_ui(!mounted && !busy, |ui| {
                for (what, label, tip) in [
                    (MountAs::Local, "Local disk", "Mount as if it were a physical file storage"),
                    (MountAs::Network, "Network disk", "Typically reduces thumbnail creation, more private"),
                ] {
                    let option = egui::Button::selectable(self.prefs.mount_as == what, label).frame_when_inactive(true);
                    let option = ui.add(option).on_hover_text(tip).on_disabled_hover_text(match mounted {
                        true => format!("{tip}.\n\nUnmount the drive to change this."),
                        false => "One moment…".into(),
                    });
                    if option.clicked() {
                        self.prefs.mount_as = what;
                    }
                }
            });
        });
        if self.prefs.mount_as != before {
            self.save_prefs();
        }
    }

    /// Signed in, with the drive unmounted: the background service has the key,
    /// so mounting takes no token (unless another account was typed in)
    fn can_remount(&self) -> bool {
        use crate::daemon::ServiceState;
        let same = self.existing.as_ref().is_some_and(|c| {
            server::normalize_origin(&self.server).is_ok_and(|s| s == c.server) && !self.token_typed
        });
        let ready = [ServiceState::Unmounted, ServiceState::Offline];
        same && crate::daemon::read_status().is_some_and(|s| ready.contains(&s.state))
    }

    fn connect_button(&self, ui: &mut Ui, busy: bool) -> bool {
        if crate::fs::is_cryptpad_mount(&crate::media::mount_point()) {
            return false;
        }
        let ready = !self.token.trim().is_empty() || self.can_remount();
        ui.add_space(4.0);
        ui.add_enabled(!busy && ready, egui::Button::new("Connect and mount"))
            .on_disabled_hover_text(if busy { "Connecting…" } else { "Paste your session token first" })
            .clicked()
    }

    /// The server and session token, then how to get the token
    fn steps(&mut self, ui: &mut Ui) {
        section(ui, "CryptPad Remote Drive");
        let mut save = false;
        egui::Grid::new("sign-in")
            .num_columns(2)
            .spacing(vec2(10.0, 6.0))
            .show(ui, |ui| {
                ui.label(RichText::new("Server:").weak());
                ui.horizontal(|ui| {
                    let server = ui.add(
                        egui::TextEdit::singleline(&mut self.server)
                            .hint_text("https://cryptpad.fr")
                            .desired_width(INPUT_WIDTH),
                    );
                    if server.changed() {
                        self.save_draft();
                    }
                    if ui.button("Open in browser").clicked()
                        && let Ok(o) = server::normalize_origin(&self.server)
                    {
                        let _ = std::process::Command::new("xdg-open")
                            .arg(format!("{o}/drive/"))
                            .spawn();
                    }
                });
                ui.end_row();
                ui.label(RichText::new("Session token:").weak());
                ui.horizontal(|ui| {
                    let token = ui.add(
                        egui::TextEdit::singleline(&mut self.token)
                            .password(true)
                            .hint_text("your session token")
                            .desired_width(INPUT_WIDTH),
                    );
                    if token.changed() {
                        self.token_typed = !self.token.trim().is_empty();
                    }
                    save = ui
                        .checkbox(&mut self.prefs.save_token, "Save token to secure keyring")
                        .on_hover_text(
                            "Keep the token in your desktop's encrypted keyring, so you don't \
                             have to copy it again. (The drive key made from it is always kept \
                             there while you're signed in, and nowhere else.)",
                        )
                        .changed();
                });
                ui.end_row();
            });
        if save {
            self.save_token_setting();
            self.save_prefs();
        }

        section(ui, "How to get session token");
        // The button at the far right, so the instruction keeps to one line
        egui::Sides::new().show(
            ui,
            |ui| ui.label("On the CryptPad site, sign in and press F12 > open the Console tab and run:"),
            |ui| {
                if ui.button("Copy snippet").clicked() {
                    ui.ctx().copy_text(server::CONSOLE_SNIPPET.to_string());
                }
            },
        );
        ui.add(
            egui::TextEdit::multiline(&mut server::CONSOLE_SNIPPET.to_string())
                .code_editor()
                .desired_rows(2)
                .desired_width(f32::INFINITY),
        );
    }

    /// Disable thumbnail caching, parallel downloads and the tray icon style on the left; window
    /// options, then the version above "Unmount and quit" on the right
    fn bottom_bar(&mut self, ui: &mut Ui) {
        ui.separator();
        let mut prefs = self.prefs;
        let mut autostart = self.autostart;
        let (mut quit, mut unmount) = (false, false);
        let mounted = crate::fs::is_cryptpad_mount(&crate::media::mount_point());
        egui::Sides::new().show(
            ui,
            |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = CHECKBOX_GAP;
                    ui.checkbox(&mut prefs.disable_thumbnails, "Disable thumbnail caching").on_hover_text(
                        "Keep programs from making thumbnails of your drive's files, wherever \
                         possible. They aren't downloaded for that any more, either. Other disks \
                         aren't affected.",
                    );
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Parallel downloads:").weak());
                        ui.add(
                            egui::DragValue::new(&mut prefs.max_downloads)
                                .range(config::DOWNLOADS_RANGE)
                                .speed(0.05),
                        )
                        .on_hover_text(
                            "How many files may download from the server at the same time. \
                             Keep it low to go easy on the server. (Uploads always go one \
                             after another: CryptPad takes one at a time.)",
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Tray icon:").weak());
                        egui::ComboBox::from_id_salt("tray_icon")
                            .selected_text(prefs.tray_icon.label())
                            .show_ui(ui, |ui| {
                                for s in IconStyle::ALL {
                                    ui.selectable_value(&mut prefs.tray_icon, s, s.label());
                                }
                            })
                            .response
                            .on_hover_text("Auto follows your desktop theme");
                    });
                });
            },
            |ui| {
                // Right side is laid out right-to-left, so listed in reverse
                // Fixed widths: a plain `vertical` would take all the free space
                let font = egui::TextStyle::Body.resolve(ui.style());
                let painter = ui.painter().clone();
                let text_w = |t: &str| {
                    painter
                        .layout_no_wrap(t.to_string(), font.clone(), Color32::WHITE)
                        .size()
                        .x
                };
                let sp = ui.spacing();
                // In the bottom-right corner: the version, "Unmount", and
                // "Unmount and quit" (or just "Quit", as wide)
                let quit_w = (text_w(crate::daemon::quit_label(true)) + 2.0 * sp.button_padding.x).ceil() + 2.0;
                let button = vec2(quit_w, sp.interact_size.y);
                let column_h = 3.0 * sp.interact_size.y + 2.0 * CHECKBOX_GAP;
                ui.allocate_ui_with_layout(
                    vec2(quit_w, column_h),
                    egui::Layout::top_down(egui::Align::Max),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = CHECKBOX_GAP;
                        // As tall as a checkbox row, so the version lines up
                        // with the first row's labels
                        let row = vec2(quit_w, ui.spacing().interact_size.y);
                        ui.allocate_ui_with_layout(
                            row,
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.label(
                                    RichText::new(concat!("v", env!("CARGO_PKG_VERSION"))).weak(),
                                );
                            },
                        );
                        ui.add_enabled_ui(mounted, |ui| {
                            unmount = ui
                                .add_sized(button, egui::Button::new("Unmount"))
                                .on_hover_text("Unmount your CryptDrive and stay signed in, to mount it again later")
                                .on_disabled_hover_text("Nothing is mounted")
                                .clicked();
                        });
                        quit = ui
                            .add_sized(button, egui::Button::new(crate::daemon::quit_label(mounted)))
                            .on_hover_text(match mounted {
                                true => "Unmount your CryptDrive, remove the tray icon and close",
                                false => "Remove the tray icon and close",
                            })
                            .clicked();
                    },
                );
                ui.add_space(12.0);
                let sp = ui.spacing();
                let box_w = sp.icon_width + sp.icon_spacing;
                // Two columns of two: Keep window on top / Remount after a disconnect,
                // Auto-hide / Start at login. Below, across both: thumbnails
                let col1 = box_w + text_w("Keep window on top").max(text_w("Remount after a disconnect"));
                let col2 = box_w + text_w("Auto-hide").max(text_w("Start at login"));
                let width = (col1 + CHECKBOX_COLUMN_GAP + col2).ceil() + 2.0;
                let height = 3.0 * sp.interact_size.y + 2.0 * CHECKBOX_GAP;
                ui.allocate_ui_with_layout(
                    vec2(width, height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = CHECKBOX_GAP;
                        egui::Grid::new("window_options")
                            .num_columns(2)
                            .spacing(vec2(CHECKBOX_COLUMN_GAP, CHECKBOX_GAP))
                            .show(ui, |ui| {
                                ui.checkbox(&mut prefs.always_on_top, "Keep window on top")
                                    .on_hover_text(
                                        "Keep this window above others. Same as the window \
                                         menu's \"Always on Top\".",
                                    );
                                ui.checkbox(&mut prefs.auto_hide, "Auto-hide")
                                    .on_hover_text(
                                        "Close this window when you click on something else",
                                    );
                                ui.end_row();
                                ui.checkbox(
                                    &mut prefs.remount_on_disconnect,
                                    "Remount after a disconnect",
                                )
                                .on_hover_text(
                                    "If the connection to the server drops, keep the drive \
                                     mounted and reconnect by itself. When off, the drive is \
                                     unmounted until you click Connect and mount.",
                                );
                                ui.checkbox(&mut autostart, "Start at login")
                                    .on_hover_text("Start CryptPad Mount when you log in");
                                ui.end_row();
                            });
                        thumbnails_option(ui, &mut prefs.clear_thumbnails);
                    },
                );
            },
        );
        let on_top_changed = prefs.always_on_top != self.prefs.always_on_top;
        if prefs != self.prefs {
            let clear = prefs.clear_thumbnails && !self.prefs.clear_thumbnails;
            if prefs.disable_thumbnails && !self.prefs.disable_thumbnails {
                let local = prefs.mount_as == MountAs::Local;
                self.thumbnails_advice = Some(crate::browser::advice(crate::browser::default(), local));
            }
            self.prefs = prefs;
            self.save_prefs();
            // Those kept from before go now, unless they're in use
            let mount_point = crate::media::mount_point();
            if clear && !crate::fs::is_cryptpad_mount(&mount_point) {
                std::thread::spawn(move || crate::thumbs::clear(&mount_point, None));
            }
        }
        if on_top_changed {
            self.set_keep_on_top(&ui.ctx().clone(), prefs.always_on_top);
        }
        if autostart != self.autostart {
            self.autostart = autostart;
            // Before signing in this is saved along with the account
            if self.existing.is_some()
                && self.signed_out.is_none()
                && let Err(e) = config::set_autostart(autostart)
            {
                log::warn!("couldn't change the startup setting: {e:#}");
            }
        }
        if unmount {
            // (Once everything is copied, too)
            self.waiting_is_fine = false;
            crate::daemon::ask(crate::daemon::Ask::Unmount);
        }
        if quit {
            // The background service unmounts the drive as it quits, once
            // everything is copied (until then, see `still_copying`)
            crate::instance::request_quit_same_build();
            self.waiting_is_fine = false;
            if crate::daemon::read_status().is_none_or(|s| s.saving.done()) {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    /// Auto-hide: close when focus moves elsewhere (once the window has had
    /// focus, ignoring momentary flickers, and never while connecting)
    fn auto_hide(&mut self, ctx: &egui::Context, phase: &Phase) {
        match ctx.input(|i| i.viewport().focused) {
            Some(true) => {
                self.unfocused_since = None;
                self.auto_hide_armed = true;
            }
            Some(false) => {
                let enabled = self.prefs.auto_hide
                    && self.auto_hide_armed
                    // (A token that was just pasted would be lost)
                    && !self.token_typed
                    && !matches!(phase, Phase::Working(_))
                    && std::env::var_os("CRYPTPAD_MOUNT_SCREENSHOT").is_none();
                if enabled {
                    let since = *self.unfocused_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= AUTO_HIDE_AFTER {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    } else {
                        ctx.request_repaint_after(AUTO_HIDE_AFTER);
                    }
                }
            }
            None => {}
        }
    }
}

impl eframe::App for SetupApp {
    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let phase = self.phase.lock().unwrap().clone();
        self.developer_screenshot(&ctx);
        self.sync_keep_on_top(&ctx, frame);
        self.load_logo(&ctx);
        self.auto_hide(&ctx, &phase);
        if matches!(phase, Phase::Done) && !self.account_reloaded {
            self.account_reloaded = true;
            self.connected_at = Some(Instant::now());
            self.existing = Config::load();
            self.token_typed = false;
            // Signed in: from now on the window gets out of the way
            self.prefs.auto_hide = true;
            self.save_prefs();
        }
        if matches!(phase, Phase::SignedOut) {
            self.signed_out();
        }
        if self.token.is_empty()
            && let Some(saved) = self.saved_token.lock().unwrap().take()
        {
            self.token = saved;
        }

        let frame = egui::Frame::central_panel(ui.style()).inner_margin(egui::Margin::same(MARGIN));
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            let content_height = (ui.available_height() - BOTTOM_BAR_HEIGHT).max(120.0);
            egui::ScrollArea::vertical()
                .max_height(content_height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    self.header(ui);
                    self.account(ui, &phase);
                    self.steps(ui);
                    ui.add_space(8.0);
                });
            self.bottom_bar(ui);
        });
        self.still_copying(&ctx);
        self.advise_on_thumbnails(&ctx);
    }
}
