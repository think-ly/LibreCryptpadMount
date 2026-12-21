//! The user's file browser, and where it has its setting for thumbnails
//!
//! The labels and the rules are from the file browsers' own source, as of
//! December 2026 (GNOME Files 50, Dolphin 25.12, Thunar 4.20, Nemo 6.4, and
//! the latest of the others).

use std::sync::OnceLock;

pub struct Browser {
    pub name: &'static str,
    /// Where to turn off thumbnails for network disks; or, if it takes the
    /// drive for a local disk either way, thumbnails altogether
    pub steps: &'static str,
    /// It tells network disks (see `fs::subtype`) from local ones. Those that
    /// don't only look at whether there's a path to the file
    pub knows_network_disks: bool,
}

/// By what's in the name of its launcher (the first that matches) and the
/// desktop it belongs to
const BROWSERS: [(&str, &str, Browser); 8] = [
    ("nautilus", "gnome", Browser {
        name: "GNOME Files",
        steps: "Menu > Preferences > Show Thumbnails > On This Device Only",
        knows_network_disks: true,
    }),
    ("dolphin", "kde", Browser {
        name: "Dolphin",
        steps: "Menu > Configure > Configure Dolphin > Interface > Previews > Remote storage > Show previews for: no file",
        knows_network_disks: true,
    }),
    ("thunar", "xfce", Browser {
        name: "Thunar",
        steps: "Edit > Preferences > Display > Show thumbnails > Local Files Only",
        knows_network_disks: true,
    }),
    ("pcmanfm-qt", "lxqt", Browser {
        name: "PCManFM-Qt",
        steps: "Edit > Preferences > Thumbnail > tick \"Only show thumbnails for local files\"",
        knows_network_disks: true,
    }),
    ("nemo", "x-cinnamon", Browser {
        name: "Nemo",
        steps: "Edit > Preferences > Preview > Show thumbnails > Never",
        knows_network_disks: false,
    }),
    ("caja", "mate", Browser {
        name: "Caja",
        steps: "Edit > Preferences > Preview > Show thumbnails > Never",
        knows_network_disks: false,
    }),
    ("pcmanfm", "lxde", Browser {
        name: "PCManFM",
        steps: "Edit > Preferences > Display > untick \"Show thumbnails of files\"",
        knows_network_disks: false,
    }),
    ("io.elementary.files", "pantheon", Browser {
        name: "Files",
        steps: "Menu > untick \"Local Thumbnails\"",
        knows_network_disks: false,
    }),
];

static DEFAULT: OnceLock<Option<&'static Browser>> = OnceLock::new();

/// Find out which one it is, in the background
pub fn look() {
    std::thread::spawn(|| {
        DEFAULT.get_or_init(|| {
            let mut ask = std::process::Command::new("xdg-mime");
            let answer = ask.args(["query", "default", "inode/directory"]).output();
            let launcher = answer.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
            find(&launcher, &std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default())
        });
    });
}

/// None: not known (yet)
pub fn default() -> Option<&'static Browser> {
    DEFAULT.get().copied().flatten()
}

/// Folders may be set to open in something else that isn't a file browser
/// (some editors do that): then it's the desktop's own
fn find(launcher: &str, desktop: &str) -> Option<&'static Browser> {
    let (launcher, desktop) = (launcher.to_lowercase(), desktop.to_lowercase());
    let known = BROWSERS.iter().find(|b| launcher.contains(b.0));
    // Another file browser, whose settings aren't known
    if known.is_none() && launcher.contains("file") {
        return None;
    }
    known.or_else(|| BROWSERS.iter().find(|b| desktop.split(':').any(|d| d == b.1))).map(|b| &b.2)
}

/// What to say when "Disable thumbnail caching" is turned on, with `**` around
/// what stands out
pub fn advice(browser: Option<&Browser>, local_disk: bool) -> Vec<String> {
    let mut out = Vec::new();
    if local_disk && browser.is_none_or(|b| b.knows_network_disks) {
        out.push(
            "It's **safest to switch to using Network disk**, since most file browsers only cache thumbnails of local disks."
                .into(),
        );
    }
    match browser {
        Some(b) => {
            let disks = if b.knows_network_disks { "network disks" } else { "all disks" };
            out.push(format!("**On {}, please also disable thumbnails on {disks}:**\n{}", b.name, b.steps));
        }
        None => out.push("**In your file browser's preferences, please also disable thumbnails on network disks.**".into()),
    }
    if crate::viewer::stores_thumbnails() {
        out.push(crate::viewer::ADVICE.into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_right_browser_is_found() {
        let name = |launcher, desktop| find(launcher, desktop).map(|b| b.name);
        assert_eq!(name("org.gnome.Nautilus.desktop\n", "ubuntu:GNOME"), Some("GNOME Files"));
        assert_eq!(name("org.kde.dolphin.desktop", "ubuntu:GNOME"), Some("Dolphin"));
        assert_eq!(name("pcmanfm-qt.desktop", "LXQt"), Some("PCManFM-Qt"));
        assert_eq!(name("pcmanfm.desktop", "LXDE"), Some("PCManFM"));
        assert_eq!(name("caja-folder-handler.desktop", "MATE"), Some("Caja"));
        assert_eq!(name("io.elementary.files.desktop", "Pantheon"), Some("Files"));
        // An editor, or nothing set
        assert_eq!(name("code.desktop", "KDE"), Some("Dolphin"));
        assert_eq!(name("", "X-Cinnamon"), Some("Nemo"));
        // Not known
        assert_eq!(name("com.system76.CosmicFiles.desktop", "COSMIC"), None);
        assert_eq!(name("some-file-manager.desktop", "GNOME"), None);
        assert_eq!(name("", "sway"), None);
    }
}
