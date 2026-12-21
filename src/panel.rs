//! Works out which screen corner the tray icon is most likely in, from the
//! desktop's own settings, so the window can open next to it
//!
//! - GNOME: the top bar, on the side the AppIndicator extension puts tray
//!   icons (`tray-pos`); or wherever Dash to Panel has moved the panel
//! - KDE Plasma: the edge of the panel that holds the system tray, read from
//!   `plasma-org.kde.plasma.desktop-appletsrc`

use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    pub fn is_top(self) -> bool {
        matches!(self, Corner::TopLeft | Corner::TopRight)
    }
    pub fn is_left(self) -> bool {
        matches!(self, Corner::TopLeft | Corner::BottomLeft)
    }
}

pub fn tray_corner() -> Corner {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if desktop.contains("kde") {
        kde().unwrap_or(Corner::BottomRight)
    } else if desktop.contains("gnome") {
        gnome().unwrap_or(Corner::TopRight)
    } else {
        // Most other desktops keep a bottom panel with the tray at its end
        Corner::BottomRight
    }
}

fn gsettings(args: &[&str]) -> Option<String> {
    let out = Command::new("gsettings").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn gnome() -> Option<Corner> {
    let enabled = gsettings(&["get", "org.gnome.shell", "enabled-extensions"]).unwrap_or_default();
    if enabled.contains("dash-to-panel@jderose9.github.com") {
        // Dash to Panel replaces the top bar; its schema may live inside the
        // extension's folder
        let schema = "org.gnome.shell.extensions.dash-to-panel";
        let dir = dirs::data_dir()
            .map(|d| d.join("gnome-shell/extensions/dash-to-panel@jderose9.github.com/schemas"))
            .unwrap_or_default();
        let dir = dir.to_string_lossy();
        let read = |key: &str| {
            gsettings(&["get", schema, key])
                .or_else(|| gsettings(&["--schemadir", &dir, "get", schema, key]))
        };
        let pos = read("panel-positions").or_else(|| read("panel-position"));
        if let Some(edge) = pos.as_deref().and_then(first_edge) {
            return Some(edge_corner(edge));
        }
    }
    // The standard top bar: tray icons on the side the AppIndicator
    // extension is set to (right unless changed)
    let side = gsettings(&["get", "org.gnome.shell.extensions.appindicator", "tray-pos"])
        .unwrap_or_default();
    Some(if side.contains("left") {
        Corner::TopLeft
    } else {
        Corner::TopRight
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

/// The first TOP/BOTTOM/LEFT/RIGHT in a Dash to Panel setting value
fn first_edge(value: &str) -> Option<Edge> {
    let v = value.to_ascii_uppercase();
    [
        ("TOP", Edge::Top),
        ("BOTTOM", Edge::Bottom),
        ("LEFT", Edge::Left),
        ("RIGHT", Edge::Right),
    ]
    .into_iter()
    .filter_map(|(name, edge)| v.find(name).map(|i| (i, edge)))
    .min_by_key(|(i, _)| *i)
    .map(|(_, edge)| edge)
}

/// Where the tray sits on a panel along `edge`: at the right end of a
/// horizontal panel, at the bottom of a vertical one
fn edge_corner(edge: Edge) -> Corner {
    match edge {
        Edge::Top => Corner::TopRight,
        Edge::Bottom => Corner::BottomRight,
        Edge::Left => Corner::BottomLeft,
        Edge::Right => Corner::BottomRight,
    }
}

fn kde() -> Option<Corner> {
    let path = dirs::config_dir()?.join("plasma-org.kde.plasma.desktop-appletsrc");
    kde_corner(&std::fs::read_to_string(path).ok()?)
}

/// Find the panel containing the system tray in a Plasma applets config,
/// and map its edge (`location`: 3 top, 4 bottom, 5 left, 6 right)
fn kde_corner(config: &str) -> Option<Corner> {
    // Collect each [Containments][N] group's keys, and which containments
    // hold a system tray applet ([Containments][N][Applets][M])
    let mut panels: Vec<(String, Option<u32>)> = Vec::new(); // (id, location)
    let mut tray_in: Option<String> = None;
    let mut group: Vec<String> = Vec::new();
    let mut plugin_of_group: Option<String> = None;
    let mut location_of_group: Option<u32> = None;

    let mut finish = |group: &[String], plugin: Option<String>, location: Option<u32>| match (
        group,
        plugin.as_deref(),
    ) {
        ([c, id], Some("org.kde.panel")) if c == "Containments" => {
            panels.push((id.clone(), location));
        }
        ([c, id, a, _], Some("org.kde.plasma.systemtray"))
            if c == "Containments" && a == "Applets" =>
        {
            tray_in.get_or_insert(id.clone());
        }
        _ => {}
    };
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            finish(&group, plugin_of_group.take(), location_of_group.take());
            group = line
                .split(']')
                .filter_map(|p| p.strip_prefix('['))
                .map(String::from)
                .collect();
        } else if let Some(v) = line.strip_prefix("plugin=") {
            plugin_of_group = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("location=") {
            location_of_group = v.parse().ok();
        }
    }
    finish(&group, plugin_of_group, location_of_group);

    let panel = tray_in
        .and_then(|id| panels.iter().find(|(p, _)| *p == id))
        .or(panels.first())?;
    let edge = match panel.1? {
        3 => Edge::Top,
        5 => Edge::Left,
        6 => Edge::Right,
        _ => Edge::Bottom,
    };
    Some(edge_corner(edge))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dash_to_panel_values() {
        assert_eq!(
            first_edge("'{\"0\":\"BOTTOM\",\"1\":\"TOP\"}'"),
            Some(Edge::Bottom)
        );
        assert_eq!(first_edge("'LEFT'"), Some(Edge::Left));
        assert_eq!(first_edge("''"), None);
    }

    const PLASMA: &str = "\
[Containments][1]
plugin=org.kde.plasma.folder

[Containments][2]
location=3
plugin=org.kde.panel

[Containments][2][Applets][5]
plugin=org.kde.plasma.kickoff

[Containments][7]
location=5
plugin=org.kde.panel

[Containments][7][Applets][9]
plugin=org.kde.plasma.systemtray
";

    #[test]
    fn kde_uses_the_panel_with_the_tray() {
        // Panel 2 is at the top, but the tray is on panel 7 (left edge)
        assert_eq!(kde_corner(PLASMA), Some(Corner::BottomLeft));
    }

    #[test]
    fn kde_default_bottom_panel() {
        let cfg = "[Containments][2]\nlocation=4\nplugin=org.kde.panel\n\n\
                   [Containments][2][Applets][8]\nplugin=org.kde.plasma.systemtray\n";
        assert_eq!(kde_corner(cfg), Some(Corner::BottomRight));
    }
}
