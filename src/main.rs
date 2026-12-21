//! cryptpad-mount: mounts a CryptPad drive as a disk and lives in
//! the system tray
//!
//!   cryptpad-mount               ensure the tray daemon runs, show settings
//!   cryptpad-mount --background  tray daemon only (autostart)
//!   cryptpad-mount --setup       settings window only
//!   cryptpad-mount quit          stop every running copy (unmounts)

mod announce;
mod blob;
mod browser;
mod chainpad;
mod config;
mod contents;
mod crypto;
mod daemon;
mod diag;
mod drafts;
mod drive;
mod edit;
mod fs;
mod gui;
mod hash;
mod icon;
mod inhibit;
mod instance;
mod jsjson;
mod media;
mod memory;
mod netflux;
mod panel;
mod saver;
mod server;
#[cfg(test)]
mod stress;
mod sync;
mod thumbs;
mod traces;
mod upload;
mod viewer;
mod x11;

/// Application ID (reverse DNS of github.com/think-ly). Used for the window
/// class, launcher, icon, tray item, keyring entry and lock files
pub const APP_ID: &str = "io.github.think_ly.cryptpad_mount";
pub const REPO_URL: &str = "https://github.com/think-ly/LibreCryptpadMount";

/// This program's file, for starting more of it. In an AppImage that's the
/// AppImage itself: the folder it runs from is only there while it runs, is
/// different every time, and only this user can open it (root can't, for
/// pkexec)
pub fn own_file() -> std::io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    if let (Some(image), Some(dir)) = (std::env::var_os("APPIMAGE"), std::env::var_os("APPDIR"))
        && exe.starts_with(&dir)
        && std::path::Path::new(&image).is_file()
    {
        return Ok(image.into());
    }
    Ok(exe)
}

const USAGE: &str = "usage:
  cryptpad-mount                 start in the tray (if needed) and show the settings window
  cryptpad-mount --background    only run in the tray and mount the drive (used at login)
  cryptpad-mount --setup         open the sign-in / settings window
  cryptpad-mount quit            unmount the drive and stop every running copy
  cryptpad-mount sign-out        sign out and forget the account on this computer
  cryptpad-mount --list          print the drive contents without mounting
  cryptpad-mount --check <url>   test whether a server is compatible";

fn main() {
    memory::return_freed_memory();
    // Never let decrypted data or keys end up in a core dump.
    // SAFETY: plain syscall with constant arguments
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str);
    // Before any window or service starts: stop copies of another version
    // (screenshot runs leave the installed app alone)
    let long_running = matches!(mode, None | Some("--background" | "--setup"));
    if long_running || mode == Some("--watch-mount") {
        traces::keep_quiet();
    }
    let _record = if long_running {
        let testing = std::env::var_os("CRYPTPAD_MOUNT_SCREENSHOT").is_some()
            || std::env::var_os(media::DEV_MOUNT_ENV).is_some();
        // Recorded first, so copies starting at the same time see this one
        // as the same build rather than stopping it
        let record = instance::record();
        if !testing {
            instance::stop_other_builds();
        }
        Some(record)
    } else {
        None
    };
    let result = match mode {
        None => daemon::launch(),
        Some("--background") => daemon::run(),
        Some("--setup") => gui::run(),
        Some("quit" | "--quit") => {
            if instance::quit_all() == 0 {
                println!("CryptPad Mount wasn't running.");
            } else {
                println!("Stopped CryptPad Mount.");
            }
            Ok(())
        }
        Some("sign-out") => config::sign_out().map(|()| println!("Signed out.")),
        Some("--check") => match args.get(1) {
            Some(s) => diag::check(s),
            None => Err(anyhow::anyhow!("usage: cryptpad-mount --check <server>")),
        },
        Some("--list") => diag::list(),
        Some("--check-writable") => diag::check_writable(),
        Some(media::HELPER_ARG) => media::helper(),
        Some("--watch-mount") => match args.get(1) {
            Some(p) => fs::watch_mount(std::path::Path::new(p)),
            None => Err(anyhow::anyhow!(
                "usage: cryptpad-mount --watch-mount <path>"
            )),
        },
        Some("--help") | Some("-h") => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => {
            eprintln!("unknown argument: {other}\n{USAGE}");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}
