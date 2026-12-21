<p align="center">
  <img src="assets/io.github.think_ly.cryptpad_mount.svg" alt="CryptPad Mount" width="112">
</p>

<h1 align="center">CryptPad Mount</h1>

<p align="center">
  <b>Your CryptDrive as a disk on your Linux desktop.</b><br>
  End-to-end encrypted · works like a USB drive · GNOME &amp; KDE · lives in the system tray
</p>

<p align="center">
  <img src="assets/screenshot.png" alt="Settings window" width="560">
</p>

CryptPad Mount puts your CryptPad drive in your file manager, like a USB stick.
Open, add, edit, rename and delete your files from any program. Your files stay
end-to-end encrypted: they're only decrypted on your computer, and only in
memory.

> CryptPad Mount is an independent app, not made or endorsed by the CryptPad
> team. The CryptPad logo (AGPL-3.0, © XWiki CryptPad Team and contributors)
> is used to identify the service it connects to.

## Install

**AppImage:** download the AppImage from
[Releases](https://github.com/think-ly/LibreCryptpadMount/releases), make it
executable (right-click → Properties, or `chmod +x`) and open it. It works on
most distros from 2020 on (x86-64).

**From source** (needs [Rust](https://rustup.rs)):

```sh
git clone https://github.com/think-ly/LibreCryptpadMount
cd LibreCryptpadMount
./install.sh          # adds CryptPad Mount to your app menu
./install.sh --pin    # same, and pins it to the GNOME dock
```

You'll also need:

- **FUSE 3**, included in most distros.
- **A keyring**: GNOME Keyring or KWallet, as most desktops have.
- **On GNOME, a tray**: the *AppIndicator and KStatusNotifierItem Support*
  extension (Ubuntu has it on already). KDE needs nothing extra.

## Getting started

1. Open **CryptPad Mount**. The settings window appears.
2. Type your CryptPad server's address, click **Open in browser** and sign in
   there.
3. On the CryptPad tab, press **F12**, open the **Console**, and run the line
   the app shows (**Copy snippet** copies it).
4. Paste the result into **Session token** and click **Connect and mount**.

Your drive appears in your file manager, next to your other drives. From then
on it mounts by itself whenever you log in. Your password never goes through
the app.

## Using your drive

- **Files** work as on any disk. New files and changes are uploaded to
  CryptPad and show up in your browser straight away, and changes made in the
  browser show up on the disk within a second or so.
- **CryptPad documents** (rich text, sheets, code, kanban…) appear as `.html`
  files. Opening one opens the document in your browser.
- **Deleting** moves things to CryptPad's trash, as in the browser. Your file
  manager's Trash shows it, and **Restore** works. Shared folders have no
  trash, so deleting there is final, as in the browser.
- **Copying large files** works like copying to a slow USB disk: when the file
  manager says it's done, the file is on the server. How fast depends mostly on
  how far away the server is, as CryptPad takes one upload at a time.
- **Unmount** (in the tray menu or the window) takes the drive away and keeps
  you signed in. **Mount** brings it back.
- **Quit** stops the app. If files are still being copied, it waits for them
  first, and asks your computer not to shut down until they're done.

The tray icon shows how things are:

<p align="center"><img src="assets/tray-icons.png" alt="Tray icon states" width="256"></p>

Left to right: **connected**, **connecting**, **offline or signed out**.

## Privacy

- Your files are decrypted on your computer only, and only kept in memory.
  Nothing from your drive is written to your disk.
- Your sign-in is stored in your desktop's encrypted keyring and nowhere
  else.
- There's no log.
- When the drive is unmounted, the app removes thumbnails of your files and
  your drive's files from your desktop's list of recent files.
- **Sign out** (in the settings window, or `cryptpad-mount sign-out`) removes
  everything on this computer that says which account or server you used.
  Remember to sign out of CryptPad in your browser too.
- Other programs you open files with may keep their own history.

## Settings

| Setting | What it does |
|---|---|
| **Mount method** | **Local disk** (default), or **Network disk**: most file managers then don't make thumbnails of your files. Can be changed while unmounted. |
| **Save token to secure keyring** | Remembers your session token, so you don't need to copy it again. |
| **Disable thumbnail caching** | Stops programs from making thumbnails of your drive's files, and tells you which setting to change in your file manager. |
| **Clear system thumbnails on unmount** | Removes thumbnails of your files when you unmount (on by default). |
| **Parallel downloads** | How many files may download at the same time (3 by default). |
| **Remount after a disconnect** | If the connection drops, reconnect by itself and keep the drive mounted. |
| **Keep window on top**, **Auto-hide**, **Start at login**, **Tray icon** | How the window and tray icon behave. |

## Uninstall

Sign out first, so nothing about your account stays behind. Then:

- **AppImage:** delete the file.
- **From source:** run `./install.sh --uninstall` (this also signs you out).

## Limitations

- Documents open in the browser: their contents aren't files you can edit
  locally.
- Team drives aren't shown yet.
- Shared folders with a password only open if the password is saved in your
  drive, as CryptPad normally does.
- Linux only, x86-64 for the AppImage.

## Building

`cargo build --release` builds the app, and `cargo test` runs the tests.
`./packaging/appimage.sh` builds the AppImage (needs `zig` and
`cargo-zigbuild`).

## License

[AGPL-3.0-or-later](LICENSE)
