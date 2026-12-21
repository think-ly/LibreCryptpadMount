//! Where the drive is mounted: always /media/<user>/CryptPad/CryptDrive,
//! where removable disks go (and VeraCrypt volumes), so it can never land on
//! (or in) the user's own folders. (Not /run/media: Ubuntu's AppArmor profile
//! for fusermount3 only allows FUSE mounts under /media, /mnt, /tmp, the home
//! folder and /run/user)
//!
//! /media/<user> belongs to root, so the first mount asks for the user's
//! password (pkexec, like VeraCrypt does) to create the `CryptPad` folder
//! there, owned by the user. The app then creates the `CryptDrive` mount
//! point on mount and removes it on unmount, like a removable disk's: file
//! managers showing it leave it, and nothing can be saved there by mistake.
//! (It can't be /media/<user>/CryptDrive itself: only root may remove that,
//! and making /media/<user> writable for the user would let them interfere
//! with udisks, which works there as root.) While unmounted, `CryptPad` is
//! locked too

use std::ffi::{CStr, CString};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

/// Mount point name, shown in the file manager's sidebar
pub const NAME: &str = "CryptDrive";
/// The user's own folder in /media/<user> that holds the mount point
const PARENT: &str = "CryptPad";
/// Where removable media are mounted for each user
const MEDIA_ROOT: &str = "/media";
/// Argument that runs the root helper (through pkexec only)
pub const HELPER_ARG: &str = "--make-mount-point";
/// Permissions of `PARENT` and the mount point: usable while mounted,
/// locked while not
const OPEN_MODE: u32 = 0o700;
const LOCKED_MODE: u32 = 0o500;
/// Mount points of earlier versions, removed by the helper when left empty
const OLD_MOUNT_POINTS: [&str; 2] = ["/media/{user}/CryptDrive", "/run/media/{user}/CryptDrive"];

/// A user's name and primary group, from the password database
struct User {
    name: String,
    gid: u32,
}

fn user(uid: u32) -> Result<User> {
    let mut buf = vec![0u8; 16 * 1024];
    // SAFETY: zeroed passwd is a valid out-parameter for getpwuid_r
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: buffers are valid for the given lengths; `found` points at
    // `pw` (or is null) afterwards, and `pw`'s strings live in `buf`
    let r = unsafe {
        libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut found)
    };
    if r != 0 || found.is_null() {
        bail!("user {uid} not found");
    }
    // SAFETY: getpwuid_r succeeded, so pw_name is a valid C string in `buf`
    let name = unsafe { CStr::from_ptr(pw.pw_name) }
        .to_str()
        .context("user name is not UTF-8")?
        .to_string();
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        bail!("unusable user name {name:?}");
    }
    Ok(User { name, gid: pw.pw_gid })
}

fn current_uid() -> u32 {
    // SAFETY: plain syscall with no arguments
    unsafe { libc::getuid() }
}

/// Developer switch: mount here instead (in a folder of yours), and leave
/// the installed app alone, to test against a local CryptPad server
pub const DEV_MOUNT_ENV: &str = "CRYPTPAD_MOUNT_DEV_MOUNT";

/// /media/<user>/CryptPad/CryptDrive for this user
pub fn mount_point() -> PathBuf {
    if let Some(p) = std::env::var_os(DEV_MOUNT_ENV) {
        return PathBuf::from(p);
    }
    let name = user(current_uid())
        .map(|u| u.name)
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".into());
    Path::new(MEDIA_ROOT).join(name).join(PARENT).join(NAME)
}

fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// A real folder (not a link) owned by this user
fn is_ours(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| m.is_dir() && m.uid() == current_uid())
}

/// The password prompt will be needed to prepare `path` (see `prepare`)
pub fn needs_password(path: &Path) -> bool {
    !path.parent().is_some_and(is_ours)
}

/// Make sure the mount point exists, is empty and can be mounted on, asking
/// for the password if its parent has to be created. Blocks until done
pub fn prepare(path: &Path) -> Result<()> {
    let parent = path.parent().context("mount point has no parent")?;
    if !is_ours(parent) {
        log::info!("asking for permission to create {}", parent.display());
        let exe = crate::own_file()?;
        let status = std::process::Command::new("pkexec")
            .arg(&exe)
            .arg(HELPER_ARG)
            .stdin(std::process::Stdio::null())
            .status()
            .context("couldn't run pkexec to create the mount point")?;
        match status.code() {
            Some(0) => {}
            // Dismissed, or the password was wrong
            Some(126 | 127) => bail!(
                "mounting needs your password once, to create {} (like a USB drive)",
                parent.display()
            ),
            _ => bail!("couldn't create {} ({status})", parent.display()),
        }
        if !is_ours(parent) {
            bail!("{} wasn't created", parent.display());
        }
    }
    set_mode(parent, OPEN_MODE).with_context(|| format!("couldn't unlock {}", parent.display()))?;
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(path)
                .with_context(|| format!("couldn't create {}", path.display()))?;
        }
        Err(e) => bail!("{}: {e}", path.display()),
        Ok(_) if !is_ours(path) => bail!("{} is not a folder of yours", path.display()),
        Ok(_) => set_mode(path, OPEN_MODE)?,
    }
    if std::fs::read_dir(path)?.next().is_some() {
        bail!("{} is not empty", path.display());
    }
    Ok(())
}

/// After unmounting: remove the (empty) mount point, the way a removable
/// disk's folder goes away, and lock its parent. Never removes anything
/// with contents
pub fn lock(path: &Path) {
    if crate::fs::is_cryptpad_mount(path) {
        return;
    }
    match std::fs::remove_dir(path) {
        Ok(()) => log::info!("removed {}", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("couldn't remove {}: {e}", path.display()),
    }
    if let Some(parent) = path.parent().filter(|p| is_ours(p))
        && let Err(e) = set_mode(parent, LOCKED_MODE)
    {
        log::warn!("couldn't lock {}: {e}", parent.display());
    }
}

// --- root helper ------------------------------------------------------------

fn cstr(path: &Path) -> Result<CString> {
    use std::os::unix::ffi::OsStrExt;
    Ok(CString::new(path.as_os_str().as_bytes())?)
}

/// lstat: never follows symlinks
fn lstat(path: &Path) -> Result<Option<libc::stat>> {
    let c = cstr(path)?;
    // SAFETY: zeroed stat is a valid out-parameter
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid C string and `st` a valid out-parameter
    if unsafe { libc::lstat(c.as_ptr(), &mut st) } == 0 {
        return Ok(Some(st));
    }
    let e = std::io::Error::last_os_error();
    if e.kind() == std::io::ErrorKind::NotFound {
        Ok(None)
    } else {
        Err(anyhow!("{}: {e}", path.display()))
    }
}

fn is_dir(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// mkdir, then set owner and mode on the folder itself (no path lookups in
/// between that could be redirected)
fn make_dir(path: &Path, mode: u32, uid: u32, gid: u32) -> Result<()> {
    let c = cstr(path)?;
    // SAFETY: valid C string
    if unsafe { libc::mkdir(c.as_ptr(), 0o700) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            bail!("couldn't create {}: {e}", path.display());
        }
    }
    own_dir(path, mode, uid, gid)
}

fn own_dir(path: &Path, mode: u32, uid: u32, gid: u32) -> Result<()> {
    let c = cstr(path)?;
    // SAFETY: valid C string; the fd is closed below
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        bail!("couldn't open {}: {}", path.display(), std::io::Error::last_os_error());
    }
    // SAFETY: fd is a valid open directory
    let ok = unsafe { libc::fchown(fd, uid, gid) == 0 && libc::fchmod(fd, mode) == 0 };
    let e = std::io::Error::last_os_error();
    // SAFETY: closing the fd opened above
    unsafe { libc::close(fd) };
    if !ok {
        bail!("couldn't set up {}: {e}", path.display());
    }
    Ok(())
}

/// `pkexec cryptpad-mount --make-mount-point`: create /media/<user>/CryptPad
/// owned by the user who ran pkexec (and remove the empty mount points of
/// earlier versions). Takes no paths or names from the caller and touches
/// nothing else
pub fn helper() -> Result<()> {
    // SAFETY: plain syscall with no arguments
    if unsafe { libc::geteuid() } != 0 {
        bail!("{HELPER_ARG} is only run through pkexec");
    }
    let uid: u32 = std::env::var("PKEXEC_UID")
        .context("not started by pkexec")?
        .parse()
        .context("bad PKEXEC_UID")?;
    if uid == 0 {
        bail!("not for root");
    }
    let u = user(uid)?;
    let media = Path::new(MEDIA_ROOT);
    let user_media = media.join(&u.name);
    let parent = user_media.join(PARENT);

    // /media and /media/<user> belong to root (as udisks makes them);
    // the user may look inside their own
    match lstat(media)? {
        None => make_dir(media, 0o755, 0, 0)?,
        Some(st) if !is_dir(&st) || st.st_uid != 0 => bail!("{} is not root's folder", media.display()),
        Some(_) => {}
    }
    match lstat(&user_media)? {
        None => make_dir(&user_media, 0o750, 0, u.gid)?,
        Some(st) if !is_dir(&st) || st.st_uid != 0 => {
            bail!("{} is not root's folder", user_media.display())
        }
        Some(_) => {}
    }
    match lstat(&parent)? {
        None => make_dir(&parent, OPEN_MODE, uid, u.gid)?,
        Some(st) if !is_dir(&st) => bail!("{} is not a folder", parent.display()),
        Some(st) if st.st_uid == uid => {}
        // Left behind by another user's session, or similar: take it over
        // only if empty
        Some(_) => {
            if std::fs::read_dir(&parent)?.next().is_some() {
                bail!("{} is in use", parent.display());
            }
            own_dir(&parent, OPEN_MODE, uid, u.gid)?;
        }
    }
    // Empty mount points of earlier versions
    for old in OLD_MOUNT_POINTS {
        let old = PathBuf::from(old.replace("{user}", &u.name));
        if let Ok(Some(st)) = lstat(&old)
            && is_dir(&st)
            && st.st_uid == uid
            && !crate::fs::is_cryptpad_mount(&old)
        {
            // Only removes it if empty
            let _ = std::fs::remove_dir(&old);
        }
    }
    Ok(())
}
