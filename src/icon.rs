//! App and tray icons, rendered from the CryptPad logo (SVG) at runtime
//!
//! The tray uses a monochrome version of the logo: white for dark panels,
//! near-black for light panels. It is dimmed while connecting and greyed out
//! and faded while offline or signed out

use resvg::{tiny_skia, usvg};
use serde::{Deserialize, Serialize};

/// Full-colour logo (README, window and app-menu icon)
pub const LOGO_SVG: &str = include_str!("../assets/io.github.think_ly.cryptpad_mount.svg");

/// Monochrome logo: same paths as CryptPad's `CryptPad_logo_grey.svg`.
/// `{C}` = colour, `{O}` = overall opacity
const MONO_TEMPLATE: &str = r#"<svg version="1.1" viewBox="-9.1285 0 92.34 92.34" xmlns="http://www.w3.org/2000/svg">
 <g transform="translate(-125.38 -26.449)" opacity="{O}">
  <path d="m128.98 30.355 0.55499 39.644h33.141l4e-3 -39.644z" fill="{C}" fill-opacity=".4"/>
  <path d="m162.69 70 3e-3 43.946c12.825-5.8796 32.762-17.077 33.127-43.157l0.0108-0.78911z" fill="{C}" fill-opacity=".4"/>
  <path d="m128.98 30.355h44.386l22.414 20.826v24.899c0 26.166-21.414 32.228-33.117 38.409-12.815-5.8945-32.794-12.329-33.117-38.409z" fill="none" stroke="{C}" stroke-width="5.2922"/>
  <path d="m171.32 29.811v23.04h24.575" fill="none" stroke="{C}" stroke-width="5.292"/>
  <g transform="matrix(1.1107 0 0 1.1107 18.926 21.932)" fill="{C}">
   <path d="m137.23 42.719a8.1185 8.1185 0 0 1-8.1185 8.1185 8.1185 8.1185 0 0 1-8.1185-8.1185 8.1185 8.1185 0 0 1 8.1185-8.1185 8.1185 8.1185 0 0 1 8.1185 8.1185z"/>
   <path d="m127 42.651h4.2265l4.2333 22.354h-12.693z"/>
  </g>
 </g>
</svg>"#;

/// User preference for the tray icon colour
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IconStyle {
    /// Follow the desktop theme
    #[default]
    Auto,
    /// White icon, for dark panels
    Light,
    /// Dark icon, for light panels
    Dark,
}

impl IconStyle {
    pub const ALL: [IconStyle; 3] = [IconStyle::Auto, IconStyle::Light, IconStyle::Dark];
    pub fn label(self) -> &'static str {
        match self {
            IconStyle::Auto => "Auto",
            IconStyle::Light => "Light (dark panel)",
            IconStyle::Dark => "Dark (light panel)",
        }
    }
}

/// Colour of the panel the icon sits on
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Connected,
    Connecting,
    Offline,
}

fn mono_svg(panel: Panel, look: Look) -> String {
    let (color, opacity) = match (panel, look) {
        (Panel::Dark, Look::Connected) => ("#ffffff", 1.0),
        (Panel::Dark, Look::Connecting) => ("#ffffff", 0.6),
        (Panel::Dark, Look::Offline) => ("#9a9a9a", 0.45),
        (Panel::Light, Look::Connected) => ("#232323", 1.0),
        (Panel::Light, Look::Connecting) => ("#232323", 0.6),
        (Panel::Light, Look::Offline) => ("#7a7a7a", 0.45),
    };
    MONO_TEMPLATE
        .replace("{C}", color)
        .replace("{O}", &opacity.to_string())
}

/// Render an SVG centred in a `size`×`size` square. Returns straight
/// (non-premultiplied) RGBA
pub fn render_rgba(svg: &str, size: u32) -> Option<Vec<u8>> {
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).ok()?;
    let mut pixmap = tiny_skia::Pixmap::new(size, size)?;
    let s = tree.size();
    let scale = size as f32 / s.width().max(s.height());
    let (dx, dy) = (
        (size as f32 - s.width() * scale) / 2.0,
        (size as f32 - s.height() * scale) / 2.0,
    );
    resvg::render(
        &tree,
        tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, dx, dy),
        &mut pixmap.as_mut(),
    );
    Some(
        pixmap
            .pixels()
            .iter()
            .flat_map(|p| {
                let c = p.demultiply();
                [c.red(), c.green(), c.blue(), c.alpha()]
            })
            .collect(),
    )
}

/// Pixmaps for the StatusNotifierItem (ARGB32, network byte order) at the
/// sizes panels typically ask for
pub fn tray_pixmaps(panel: Panel, look: Look) -> Vec<ksni::Icon> {
    let svg = mono_svg(panel, look);
    [16u32, 22, 24, 32, 48, 64]
        .into_iter()
        .filter_map(|size| {
            let rgba = render_rgba(&svg, size)?;
            let data = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[3], p[0], p[1], p[2]])
                .collect();
            Some(ksni::Icon {
                width: size as i32,
                height: size as i32,
                data,
            })
        })
        .collect()
}

/// Write straight RGBA as a PNG (screenshots, icon previews)
pub fn write_png(
    path: &std::path::Path,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> anyhow::Result<()> {
    let mut enc = png::Encoder::new(
        std::io::BufWriter::new(std::fs::File::create(path)?),
        width,
        height,
    );
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()?.write_image_data(rgba)?;
    Ok(())
}

/// Window icon for egui
pub fn window_icon() -> Option<eframe::egui::IconData> {
    let size = 128;
    Some(eframe::egui::IconData {
        rgba: render_rgba(LOGO_SVG, size)?,
        width: size,
        height: size,
    })
}

// ---------------------------------------------------------------------------
// Theme detection
// ---------------------------------------------------------------------------

/// `org.freedesktop.appearance color-scheme`: 0 = no preference, 1 = dark, 2 = light
async fn portal_color_scheme(conn: &zbus::Connection) -> Option<u32> {
    let proxy = zbus::Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )
    .await
    .ok()?;
    let args = ("org.freedesktop.appearance", "color-scheme");
    let v: zbus::zvariant::OwnedValue = match proxy.call("ReadOne", &args).await {
        Ok(v) => v,
        // Older portals only have `Read`, which wraps the value once more
        Err(_) => proxy.call("Read", &args).await.ok()?,
    };
    unwrap_u32(&v)
}

fn unwrap_u32(v: &zbus::zvariant::Value<'_>) -> Option<u32> {
    match v {
        zbus::zvariant::Value::U32(n) => Some(*n),
        zbus::zvariant::Value::Value(inner) => unwrap_u32(inner),
        _ => None,
    }
}

fn is_gnome() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .map(|d| d.split(':').any(|p| p.eq_ignore_ascii_case("gnome")))
        .unwrap_or(false)
}

/// Decide which panel colour to draw for
pub async fn detect_panel(style: IconStyle, conn: Option<&zbus::Connection>) -> Panel {
    match style {
        IconStyle::Light => Panel::Dark,
        IconStyle::Dark => Panel::Light,
        IconStyle::Auto => {
            // GNOME Shell's top bar (also Ubuntu's) is dark in both light and dark mode
            if is_gnome() {
                return Panel::Dark;
            }
            // KDE and others: the panel follows the global colour scheme
            match conn {
                Some(c) => match portal_color_scheme(c).await {
                    Some(2) => Panel::Light,
                    Some(0) => Panel::Light, // "no preference" = default light themes
                    _ => Panel::Dark,
                },
                None => Panel::Dark,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_render() {
        for panel in [Panel::Light, Panel::Dark] {
            for look in [Look::Connected, Look::Connecting, Look::Offline] {
                let icons = tray_pixmaps(panel, look);
                assert_eq!(icons.len(), 6);
                let i = &icons[3];
                assert_eq!(i.data.len(), (i.width * i.height * 4) as usize);
                // something is drawn
                assert!(i.data.chunks(4).any(|p| p[0] > 0));
            }
        }
        // offline is visibly fainter than connected
        let alpha = |l| {
            tray_pixmaps(Panel::Dark, l)[5]
                .data
                .chunks(4)
                .map(|p| p[0] as u64)
                .sum::<u64>()
        };
        assert!(alpha(Look::Offline) * 2 < alpha(Look::Connected));
        assert!(window_icon().is_some());
    }

    /// `CPM_ICON_DUMP=/some/dir cargo test dump_icons -- --ignored`
    /// Both SVGs must be square so desktops never stretch them
    #[test]
    fn assets_are_square() {
        for svg in [LOGO_SVG.to_string(), mono_svg(Panel::Dark, Look::Connected)] {
            let t = usvg::Tree::from_str(&svg, &usvg::Options::default()).unwrap();
            assert_eq!(t.size().width(), t.size().height());
        }
    }

    #[test]
    #[ignore]
    fn dump_icons() {
        let dir = std::path::PathBuf::from(std::env::var("CPM_ICON_DUMP").unwrap());
        write_png(
            &dir.join("logo.png"),
            256,
            256,
            &render_rgba(LOGO_SVG, 256).unwrap(),
        )
        .unwrap();
        for (pn, panel) in [("light-panel", Panel::Light), ("dark-panel", Panel::Dark)] {
            for (ln, look) in [
                ("connected", Look::Connected),
                ("connecting", Look::Connecting),
                ("offline", Look::Offline),
            ] {
                let svg = mono_svg(panel, look);
                let rgba = render_rgba(&svg, 64).unwrap();
                write_png(&dir.join(format!("{pn}-{ln}.png")), 64, 64, &rgba).unwrap();
            }
        }
    }
}
