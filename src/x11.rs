//! X11 helpers for the settings window. The window always runs on X11
//! (XWayland on Wayland sessions) so that "keep on top", raising and
//! placing it in the tray's corner behave the same on GNOME and KDE
//!
//! Keep on top uses `_NET_WM_STATE_ABOVE`, the same state as the desktop's
//! "Always on Top" menu item, so the two stay in sync

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, Window,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::panel::Corner;

/// Gap between the window and the screen corner it opens in (points)
pub const CORNER_GAP: f32 = 8.0;

/// A rectangle in X pixels (a monitor, or the usable part of one)
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Monitor {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Monitor {
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x
            && y >= self.y
            && x < self.x + self.width as i32
            && y < self.y + self.height as i32
    }
}

/// Where a window of `w`×`h` pixels (frame included) goes in `corner` of
/// `area`, `gap` pixels in from its edges
pub fn corner_position(area: Monitor, w: f32, h: f32, gap: f32, corner: Corner) -> (f32, f32) {
    let x = if corner.is_left() {
        area.x as f32 + gap
    } else {
        area.x as f32 + area.width as f32 - w - gap
    };
    let y = if corner.is_top() {
        area.y as f32 + gap
    } else {
        area.y as f32 + area.height as f32 - h - gap
    };
    (x.max(area.x as f32), y.max(area.y as f32))
}

fn intersect(a: Monitor, b: Monitor) -> Monitor {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = (a.x + a.width as i32).min(b.x + b.width as i32);
    let bottom = (a.y + a.height as i32).min(b.y + b.height as i32);
    if right <= x || bottom <= y {
        return a;
    }
    Monitor {
        x,
        y,
        width: (right - x) as u32,
        height: (bottom - y) as u32,
    }
}

/// Window class set through egui's `app_id` (matches `StartupWMClass`)
pub const WM_CLASS: &str = crate::APP_ID;

pub fn available() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty())
}

/// A Wayland session, where X11 (XWayland) only knows where the mouse is
/// while it's over an X11 window: so not when the tray menu was just used
pub fn on_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|d| !d.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland")
}

/// Which monitor the window goes to: the one the mouse is on, as that's
/// where the tray icon (or app menu) was just clicked. On Wayland, where
/// that's not known (see `on_wayland`), the one with the tray: the primary
/// monitor, where GNOME's top bar is
pub fn its_monitor(x: &X11) -> Option<Monitor> {
    match on_wayland() {
        true => x.primary_monitor(),
        false => x.pointer_monitor(),
    }
}

struct Atoms {
    net_wm_state: Atom,
    net_wm_state_above: Atom,
    net_client_list: Atom,
    net_active_window: Atom,
    net_moveresize_window: Atom,
    net_frame_extents: Atom,
}

pub struct X11 {
    conn: RustConnection,
    root: Window,
    atoms: Atoms,
}

impl X11 {
    pub fn connect() -> Result<X11> {
        let (conn, screen) = x11rb::connect(None).context("cannot connect to the X server")?;
        let root = conn.setup().roots[screen].root;
        let atom = |name: &str| -> Result<Atom> {
            Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
        };
        let atoms = Atoms {
            net_wm_state: atom("_NET_WM_STATE")?,
            net_wm_state_above: atom("_NET_WM_STATE_ABOVE")?,
            net_client_list: atom("_NET_CLIENT_LIST")?,
            net_active_window: atom("_NET_ACTIVE_WINDOW")?,
            net_moveresize_window: atom("_NET_MOVERESIZE_WINDOW")?,
            net_frame_extents: atom("_NET_FRAME_EXTENTS")?,
        };
        Ok(X11 { conn, root, atoms })
    }

    fn atom(&self, name: &str) -> Option<Atom> {
        Some(
            self.conn
                .intern_atom(false, name.as_bytes())
                .ok()?
                .reply()
                .ok()?
                .atom,
        )
    }

    fn atom_list(&self, win: Window, prop: Atom) -> Vec<u32> {
        self.conn
            .get_property(false, win, prop, AtomEnum::ANY, 0, 1024)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    /// Whether the window manager currently keeps `win` above others. This is
    /// what GNOME's / KDE's window menu "Always on Top" toggles
    pub fn is_above(&self, win: Window) -> bool {
        self.atom_list(win, self.atoms.net_wm_state)
            .contains(&self.atoms.net_wm_state_above)
    }

    /// Ask the window manager to keep `win` above others (or not), exactly
    /// like the window menu's "Always on Top" does
    pub fn set_above(&self, win: Window, above: bool) -> Result<()> {
        // action: 1 = add, 0 = remove; source 1 = application
        let action = if above { 1 } else { 0 };
        self.send_root_message(
            win,
            self.atoms.net_wm_state,
            [action, self.atoms.net_wm_state_above, 0, 1, 0],
        )?;
        self.conn.flush()?;
        Ok(())
    }

    /// Find our settings window among the managed windows
    pub fn find_settings_window(&self) -> Option<Window> {
        self.atom_list(self.root, self.atoms.net_client_list)
            .into_iter()
            .find(|&w| {
                self.conn
                    .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| {
                        r.value
                            .split(|b| *b == 0)
                            .any(|part| part == WM_CLASS.as_bytes())
                    })
                    .unwrap_or(false)
            })
    }

    fn send_root_message(&self, win: Window, kind: Atom, data: [u32; 5]) -> Result<()> {
        let ev = ClientMessageEvent::new(32, win, kind, data);
        self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ev,
        )?;
        Ok(())
    }

    /// The monitor under the mouse pointer (else the primary one)
    pub fn pointer_monitor(&self) -> Option<Monitor> {
        let p = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        let (px, py) = (p.root_x as i32, p.root_y as i32);
        let all = self.monitors();
        all.iter()
            .find(|(m, _)| m.contains(px, py))
            .or_else(|| all.iter().find(|(_, primary)| *primary))
            .or(all.first())
            .map(|(m, _)| *m)
    }

    /// The part of `mon` not covered by panels or docks; uses the
    /// per-monitor work areas Mutter publishes (`_GTK_WORKAREAS_D0`), then
    /// the desktop-wide `_NET_WORKAREA` (KWin, others), then the monitor
    pub fn work_area(&self, mon: Monitor) -> Monitor {
        let to_rect = |c: &[u32]| Monitor {
            x: c[0] as i32,
            y: c[1] as i32,
            width: c[2],
            height: c[3],
        };
        let inside =
            |r: &Monitor| mon.contains(r.x + r.width as i32 / 2, r.y + r.height as i32 / 2);
        let cardinals = |name: &str| self.atom(name).map(|a| self.atom_list(self.root, a));
        if let Some(areas) = cardinals("_GTK_WORKAREAS_D0")
            && let Some(r) = areas
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| to_rect(c))
                .find(inside)
        {
            return r;
        }
        if let Some(c) = cardinals("_NET_WORKAREA").filter(|c| c.len() >= 4) {
            return intersect(mon, to_rect(&c[..4]));
        }
        mon
    }

    /// The display scale apps get from X11 (`Xft.dpi` / 96), which is what
    /// the settings window's points are measured in
    pub fn scale(&self) -> f32 {
        self.conn
            .get_property(
                false,
                self.root,
                AtomEnum::RESOURCE_MANAGER,
                AtomEnum::STRING,
                0,
                65536,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .unwrap_or_default()
            .lines()
            .find_map(|l| l.strip_prefix("Xft.dpi:"))
            .and_then(|v| v.trim().parse::<f32>().ok())
            .map_or(1.0, |dpi| dpi / 96.0)
    }

    /// `win`'s frame (left, right, top, bottom) in pixels
    fn frame_extents(&self, win: Window) -> Option<(u32, u32, u32, u32)> {
        match self.atom_list(win, self.atoms.net_frame_extents).as_slice() {
            [l, r, t, b] => Some((*l, *r, *t, *b)),
            _ => None,
        }
    }

    /// The frame (left, right, top, bottom, in pixels) the window manager
    /// gives normal windows, found by asking about a temporary window that's
    /// never shown
    pub fn typical_frame_extents(&self) -> Option<(u32, u32, u32, u32)> {
        let window = self.conn.generate_id().ok()?;
        self.conn
            .create_window(
                0,
                window,
                self.root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .ok()?;
        if let Some(request) = self.atom("_NET_REQUEST_FRAME_EXTENTS") {
            let _ = self.send_root_message(window, request, [0; 5]);
            let _ = self.conn.flush();
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut extents = None;
        while Instant::now() < deadline {
            extents = self.frame_extents(window);
            if extents.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = self.conn.destroy_window(window);
        let _ = self.conn.flush();
        extents
    }

    /// The primary monitor (else the first)
    pub fn primary_monitor(&self) -> Option<Monitor> {
        let all = self.monitors();
        all.iter().find(|(_, primary)| *primary).or(all.first()).map(|(m, _)| *m)
    }

    fn monitors(&self) -> Vec<(Monitor, bool)> {
        let Some(reply) = self.conn.randr_get_monitors(self.root, true).ok().and_then(|c| c.reply().ok()) else {
            return Vec::new();
        };
        let monitor = |m: &x11rb::protocol::randr::MonitorInfo| Monitor {
            x: m.x as i32,
            y: m.y as i32,
            width: m.width as u32,
            height: m.height as u32,
        };
        reply.monitors.iter().map(|m| (monitor(m), m.primary)).collect()
    }

    /// Move `win` (frame included) into the tray's corner of the usable
    /// area of its monitor (see `its_monitor`)
    pub fn move_to_corner(&self, win: Window) -> Result<()> {
        let mon = its_monitor(self).ok_or_else(|| anyhow!("no monitor found"))?;
        let area = self.work_area(mon);
        let g = self.conn.get_geometry(win)?.reply()?;
        let (l, r, t, b) = self.frame_extents(win).unwrap_or((0, 0, 0, 0));
        let w = (g.width as u32 + l + r) as f32;
        let h = (g.height as u32 + t + b) as f32;
        let gap = CORNER_GAP * self.scale();
        let (x, y) = corner_position(area, w, h, gap, crate::panel::tray_corner());
        // NorthWest gravity | x | y | source = pager
        let flags = 1 | (1 << 8) | (1 << 9) | (2 << 12);
        self.send_root_message(
            win,
            self.atoms.net_moveresize_window,
            [flags, x as i32 as u32, y as i32 as u32, 0, 0],
        )?;
        self.conn.flush()?;
        Ok(())
    }

    /// Give `win` focus and bring it to the front
    pub fn activate(&self, win: Window) -> Result<()> {
        // source = pager (2) so focus-stealing prevention lets it through
        self.send_root_message(
            win,
            self.atoms.net_active_window,
            [2, x11rb::CURRENT_TIME, 0, 0, 0],
        )?;
        self.conn.flush()?;
        Ok(())
    }
}

/// Where a new window of `size` points (contents only) should open: the
/// tray's corner of its monitor (see `its_monitor`); in points, frame
/// included. Worked out before the window exists, so that it appears there
/// straight away
pub fn initial_position(size: [f32; 2]) -> Option<[f32; 2]> {
    let x = X11::connect().ok()?;
    let area = x.work_area(its_monitor(&x)?);
    let scale = x.scale();
    let (l, r, t, b) = x.typical_frame_extents().unwrap_or((0, 0, 0, 0));
    let w = size[0] * scale + (l + r) as f32;
    let h = size[1] * scale + (t + b) as f32;
    let corner = crate::panel::tray_corner();
    let (px, py) = corner_position(area, w, h, CORNER_GAP * scale, corner);
    Some([px / scale, py / scale])
}

/// Bring an already-open settings window to the front, in the tray's corner
/// of its monitor. Retries for a moment in case it is still being mapped
pub fn raise_existing_settings_window() -> Result<()> {
    let x = X11::connect()?;
    for _ in 0..30 {
        if let Some(w) = x.find_settings_window() {
            if let Err(e) = x.move_to_corner(w) {
                log::warn!("couldn't move the settings window: {e:#}");
            }
            return x.activate(w);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(anyhow!(
        "the settings window is already open but could not be found"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners() {
        let area = Monitor {
            x: 100,
            y: 50,
            width: 1000,
            height: 800,
        };
        assert_eq!(
            corner_position(area, 300.0, 200.0, 10.0, Corner::TopRight),
            (790.0, 60.0)
        );
        assert_eq!(
            corner_position(area, 300.0, 200.0, 10.0, Corner::BottomLeft),
            (110.0, 640.0)
        );
        // Bigger than the area: pinned to its top-left rather than off-screen
        assert_eq!(
            corner_position(area, 2000.0, 900.0, 10.0, Corner::BottomRight),
            (100.0, 50.0)
        );
    }

    /// Manual helper for testing against a running settings window:
    /// `CPM_X11_ACTION=toggle-above|corner cargo test x11_action -- --ignored`
    /// sends the same EWMH requests a window menu or pager would
    #[test]
    #[ignore]
    fn x11_action() {
        let x = X11::connect().unwrap();
        let w = x.find_settings_window().expect("settings window not open");
        match std::env::var("CPM_X11_ACTION").unwrap().as_str() {
            // _NET_WM_STATE toggle (2) ABOVE, source = pager
            "toggle-above" => x
                .send_root_message(
                    w,
                    x.atoms.net_wm_state,
                    [2, x.atoms.net_wm_state_above, 0, 2, 0],
                )
                .unwrap(),
            "remove-above" => x
                .send_root_message(
                    w,
                    x.atoms.net_wm_state,
                    [0, x.atoms.net_wm_state_above, 0, 2, 0],
                )
                .unwrap(),
            "add-above" => x
                .send_root_message(
                    w,
                    x.atoms.net_wm_state,
                    [1, x.atoms.net_wm_state_above, 0, 2, 0],
                )
                .unwrap(),
            "corner" => x
                .send_root_message(
                    w,
                    x.atoms.net_moveresize_window,
                    [1 | (1 << 8) | (1 << 9) | (2 << 12), 40, 60, 0, 0],
                )
                .unwrap(),
            a => panic!("unknown action {a}"),
        }
        x.conn.flush().unwrap();
    }
}
