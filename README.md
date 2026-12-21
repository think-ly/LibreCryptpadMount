<p align="center">
  <img src="assets/io.github.think_ly.cryptpad_mount.svg" alt="CryptPad Mount" width="112">
</p>

<h1 align="center">CryptPad Mount</h1>

<p align="center">
  <b>Your CryptDrive as a disk on your Linux desktop.</b><br>
  End-to-end encrypted · works like a USB drive · GNOME &amp; KDE · lives in the system tray
</p>

<p align="center">
  <img src="assets/screenshot.png" alt="Setup window" width="520">
</p>

A small tray app for Linux (GNOME and KDE) that mounts your whole CryptPad
**CryptDrive** as a disk, so you can browse, open, add, change and delete your
files from any program, as if a USB drive were plugged in.

Everything stays end-to-end encrypted. The app downloads the same encrypted
data the CryptPad web page downloads and decrypts it on your machine with the
same algorithms (a Rust port of `chainpad-crypto`, ChainPad history replay and
CryptPad's file-chunk format).

> CryptPad Mount is an independent client and is not made or endorsed by the
> CryptPad team. The CryptPad logo (AGPL-3.0, © XWiki CryptPad Team and
> contributors) is used to identify the service it connects to.

## Install

**AppImage:** download `CryptPad_Mount-<version>-x86_64.AppImage` from the
[releases](https://github.com/think-ly/cryptpad-mount/releases), make it
executable and run it. It runs on any x86-64 distro from about 2020 on (glibc
2.31). **Start at login** follows the AppImage if you move it, the next time
you start it. `./packaging/appimage.sh` builds one (needs `zig` and
`cargo-zigbuild`).

**From source:**

```sh
git clone https://github.com/think-ly/cryptpad-mount
cd cryptpad-mount
./install.sh          # builds, installs to ~/.local/bin, adds the app-menu launcher + icon
./install.sh --pin    # same, and pins it to the GNOME dock (GNOME then hides it from Show Apps)
./install.sh --uninstall
```

The app ID is `io.github.think_ly.cryptpad_mount`. It names the launcher,
icon, AppStream metainfo, window class, tray item and keyring entry. Packaging
files are in `packaging/`.

Requirements: Rust (to build), FUSE (`/dev/fuse` and `fusermount3`, which Ubuntu
and most distros ship), and a Secret Service keyring (GNOME Keyring or KWallet).
The tray icon uses StatusNotifierItem: it works natively on KDE. On GNOME you
need the *AppIndicator and KStatusNotifierItem Support* extension (Ubuntu
enables it by default).

## Signing in

On first start a setup window walks you through it:

1. Sign in to your CryptPad instance in your browser.
2. Open the browser console on that tab (F12) and run the snippet the app
   shows. It copies three values CryptPad keeps in that tab's `localStorage`:
   `User_hash` / `Block_hash` (the keys to your drive) and `Session_JWT` (only
   needed if your account has two-factor authentication).
3. Paste the result into **Session token** and click **Connect and mount**
   (beside the mount status; it goes away once the drive is mounted).

Your password never passes through the app. The app turns the token into your
drive key (it decrypts your login block if needed), tests that the key opens
your drive, and stores the key in your desktop keyring. That is the same key
your browser keeps in local storage. You can sign out from the tray menu
(**Account & settings… → Sign out**).

**Save token to secure keyring** (on by default) also keeps the token there, so
the window can fill it in for you. Untick it to remove it. Neither the token nor
the key is ever stored outside the encrypted keyring.

**Sign out and forget this device** removes everything that says which account
or server you used: the keys (and it checks that they're gone: if the keyring is
locked and you don't unlock it, it tells you that you're still signed in), the
server's address, and the start-at-login entry. `cryptpad-mount sign-out` and
`./install.sh --uninstall` do the same. Your browser keeps its own sign-in and
history: sign out of CryptPad there too.

Your drive is mounted like a USB stick, always at
`/media/<you>/CryptPad/CryptDrive`, where Linux mounts removable disks (and
VeraCrypt its volumes). It can never land on or inside your own folders, and
there is no path to choose. (Not `/run/media`: Ubuntu's security rules only
allow this kind of drive under `/media`.)

- `/media/<you>` belongs to root, so the very first mount asks for your
  password (the standard system prompt, like VeraCrypt) to create a
  `CryptPad` folder there, owned by you. The small helper that runs as root
  does only that: it takes no paths or names from anyone.
- The `CryptDrive` folder inside only exists while the drive is mounted: the
  app creates it on mount and removes it on unmount (only ever when empty).
  A file manager showing the drive leaves it as it unmounts, like an ejected
  USB stick, and nothing can be saved there by mistake. `CryptPad` itself is
  locked while unmounted.
- GNOME Files lists it in the sidebar with the other drives. Its eject button
  unmounts the drive and quits the app, just like **Unmount and quit**, and
  both show a "CryptDrive unmounted" notification. Dolphin lists it under
  *Devices*.

## Windows and launcher

- The app-menu / dock launcher starts the background service if needed and
  shows the settings window. At login, autostart only starts the tray
  (`--background`), so no window appears.
- The settings window opens in the screen corner where the tray icon is
  (read from the GNOME AppIndicator / Dash to Panel or KDE Plasma panel
  settings), clear of panels. It's on the monitor your mouse is on, or on
  Wayland, where the app can't see the mouse, on the main monitor, where the
  tray icon is.
- There is only ever one settings window. Clicking the launcher or the tray
  menu again brings the open window to the front (and back to its corner).
- Starting the app first stops any copy of a different version that is still
  running (eg from before an update), so an old tray icon or mount never
  lingers next to the new one. `cryptpad-mount quit` stops every copy.
- **Auto-hide** closes the window when you click elsewhere. It's turned on when
  you sign in, and off again when you sign out.
  It never closes while it's connecting.
- The server you type is kept when the window closes (eg auto-hide while you
  copy the token from the browser), in memory only: `$XDG_RUNTIME_DIR` is a RAM
  filesystem that only you can read and that is wiped at logout. It's cleared
  once you're connected. A pasted token isn't kept, so the window doesn't
  auto-hide until it's been used.
- **Unmount** in the bottom-right corner and in the tray menu unmounts the drive
  and leaves the app in the tray, signed in. **Mount** in the tray menu or
  **Connect and mount** brings the drive back, as does the next login.
- **Unmount and quit** below it, also in the tray menu, stops the tray service
  too. It's just called **Quit** when nothing is mounted.
- The settings window stays on top of other windows by default. The **Keep window
  on top** checkbox in its bottom bar is the same setting as **Always on Top** in
  the GNOME or KDE window menu: change either one and the other follows. The choice is remembered.
- The window runs on X11 (XWayland on Wayland sessions), so these behaviours
  are identical on GNOME and KDE. On a desktop with no X server it falls back
  to native Wayland without them.

## Tray icon

The tray shows a monochrome CryptPad logo that tells you the state at a glance:

<p align="center"><img src="assets/tray-icons.png" alt="Tray icon states" width="256"></p>

Left to right: **connected**, **connecting**, **offline / signed out** (greyed
out). The top row is for dark panels, the bottom row for light panels.

**Auto** (the default) picks the variant for your desktop: on GNOME the top bar
is dark in both light and dark mode, so it uses the light icon. On KDE and
other desktops it follows the system colour scheme (via the freedesktop
appearance portal) and switches live when you change themes. You can force
either variant with **Tray icon** in the bottom bar of the settings window. Changes apply to the tray within about two seconds.

## What you see

| In CryptPad | On disk |
|---|---|
| Folders | Folders |
| Uploaded files (PDFs, images, videos…) | Real files, decrypted on demand. Large files stream: only the parts being read are downloaded (HTTP range requests, 128 KiB chunks) |
| Documents (rich text, code, sheets, kanban…) | `Title (app).html`: opening it opens the document in your browser |
| Shared folders | Folders |
| Links | `Name (link).html` |

Changes made in the browser show up within about a second: the app follows
your drive's realtime channel. Open file manager windows update by
themselves too (no need to press F5): file managers only hear about changes
made through this computer, so the app repeats each remote change on the
drive as a no-op operation that the drive only acknowledges, and the kernel
passes it on to them (see `src/announce.rs`). If the connection drops (or there's
no network yet at login) it keeps trying, 2 seconds apart at first and at
most 30 seconds apart, so the drive mounts soon after the network comes up.
**Refresh now** in the tray menu retries straight away, and the tray menu,
settings window and **Unmount and quit** keep working while it's connecting.
With **Remount after a disconnect** turned off, a dropped connection unmounts the
drive instead, until you click **Connect and mount** or **Refresh now** (unless
files are still being saved, which need the connection back).

## Changing things

The drive works like a USB stick: create folders, copy files in, edit and
save them, rename, move and delete, from any program. Every change is made
the way CryptPad's web client makes it, so the browser shows it right away
(and edits made in a browser at the same moment are kept too).

- **New files** are encrypted on your computer and uploaded in CryptPad's
  own format, owned by and counted against your account, like uploading
  them in the browser. A file is uploaded about a second after the program
  writing it closes it; until the server has it, it lives only in memory
  (see *Files still being copied* below).
- **Folders, renames, moves and deletes** show at once and are sent to the
  server right after, all those made in the meantime in one go. If somebody
  else changes the drive at the same moment, or the connection drops, they're
  made again on top of the newer version.
- **Saving a changed file** uploads the new version and points the drive
  entry at it: it keeps its place and name, and the old version is released.
  Editors that save through a temporary file work as expected.
- **Deleting** moves things to CryptPad's trash, as in the browser. Your
  file manager's Trash shows CryptPad's trash too (everything in it, also
  what you deleted in the browser), with where each item was: **Restore** and
  **Undo** put things back, **Delete permanently** and **Empty Trash** delete
  them for good, as emptying the trash in the browser does. This works
  through the hidden `.Trash-<uid>` folder file managers use on removable
  drives, which here shows CryptPad's trash. Shared folders have no trash
  in CryptPad, so there the file manager asks to delete right away, which is
  final (as in the browser).
- Scratch files of editors and office suites (`.~lock.*#`, `.goutputstream-*`,
  vim swap files…) are kept in memory only, never uploaded.
- If an upload fails (offline, quota full), the app keeps trying and tells
  you.
- Files can be as large as the server takes (`maxUploadSize` in its settings;
  `cryptpad-mount --check-writable` shows it). A copy of one that's too large
  is refused right away, not halfway.
- CryptPad documents (rich text, sheets…) can be renamed, moved and deleted,
  but their `.html` launchers can't be edited as files. Moving things between
  your drive and a shared folder copies them, as on any two separate disks.
- Before writing, the app checks that the drive document is in exactly the
  format it writes itself; otherwise it leaves that drive read-only rather
  than risk garbling it. `cryptpad-mount --check-writable` runs that check
  (it only reads).

### Files still being copied

Copying into the drive works like copying to a slow USB disk: the file manager
shows its usual progress, at the speed of the upload, and when it says it's
done, the file is on the server. For that, files are uploaded while they're
being written, programs writing faster are held back, and closing a copied file
waits for the rest of it. Small files that programs save are uploaded right
after. Until everything is saved:

- The tray menu and the settings window say how far it is ("Copying film.mkv to
  CryptPad · 1.2 GB of 8.0 GB (15%), about 4 h left"). You can use files that
  are still waiting already.
- **Unmount and quit** (and the file manager's eject button) waits for them,
  however long it takes, and then quits by itself. The window offers to wait,
  not to quit after all, or to quit now and lose them, which it asks twice.
  Clicking quit again never loses anything. **Unmount** does the same, without
  quitting.
- The desktop is asked not to log out, shut down or suspend (GNOME says why
  when you try; elsewhere systemd holds it off).
- A file only counts as saved once the app has seen that the server has all
  of it, readable with its key, and that the drive lists it.

### Files larger than the memory

Nothing is written to the disk, and large files aren't kept in memory either:
what's uploaded is let go of, so an 80 GB file takes no more than a small one
(about 30 MB, plus a cache of up to 256 MB for reading). Files waiting for
their turn take up to 256 MB together, less if the computer is short of memory.

- **If the connection drops**, the upload goes on where it was. The server only
  allows that for 5 minutes, though. After that (or if it was restarted) the
  upload starts over: the app reads what it needs again from the file you're
  copying, after checking that it hasn't changed. Only what a program makes
  itself, with no file to read again, is lost then if it's over 32 MB. The
  program gets an error, and you're told.
- **Changing part of a large file** means uploading all of it again, as
  CryptPad's files can't be changed. The rest is read from the server meanwhile.
- **Other files wait** while a large one is uploaded, as the server takes one
  file at a time. They can be used already, but are only in memory until then.

### Speed, and big drives

- CryptPad takes one upload at a time per account, in pieces of 128 kB that
  each wait for the one before, so uploads depend on how far away the server
  is: about 10 round trips per MB. (A browser needs 14 or more.) The server
  also adds up everything in the account for each upload, so they get slower
  as the account fills up, about half a second each at 1,000 files.
- If another computer uploads to the same account at the same time, they take
  turns, however long that takes: the app tells your other devices that it's
  uploading. Browsers don't say so; an upload that's in the way for more than
  10 minutes without a word is taken for a broken one, and cancelled.
- What that means for large files: with a server 230 ms away it's about half a
  MB per second, whatever your connection can do: 2 hours for 4 GB, almost two
  days for 80 GB. Nearer servers are faster in proportion.
- Listing folders doesn't wait for the server: sizes of all files come in bulk
  when the drive is mounted. (Pictures uploaded in a browser may hold a small
  preview, which makes them look a little bigger until they're opened.)
- Files read from start to end are downloaded ahead of the reader, and so are
  the next files when a whole folder is read.
- CryptPad keeps all folders and file names of a drive in one document that
  every browser loads whole. Drives of 50,000 files work well here; from about
  100,000 on, CryptPad's own server has trouble with a document that big.

## Security notes

- The mount is `noexec,nosuid,nodev`, and (as with all FUSE mounts without
  `allow_other`) only your user can access it, not even root.
- Decrypted content is only held in memory (a cache of at most 256 MB, less on
  computers with little memory, and files being written until they're
  uploaded). The app writes nothing to disk except
  the config in `~/.config/cryptpad-mount/`: your preferences and, while you're
  signed in, the server's address.
- File managers store thumbnails on disk, whatever drive the files are on. The
  app moves those of the drive's files to memory as they're made
  (`$XDG_RUNTIME_DIR`, with a link in `~/.cache/thumbnails`). Whenever the drive
  is unmounted it removes them, and the drive's files from the desktop's list of
  recent files (`recently-used.xbel`). If the app was killed, its helper does
  that. Other programs may keep names or copies of what you open with them.
- With **Clear system thumbnails on unmount** off, thumbnails stay in memory when the
  drive is unmounted, so they're there at once next time. They're still never on
  the disk, and go when you log out of your computer or sign out in the app.
  (The option is greyed out on systems without `~/.cache/thumbnails`.)
- **Disable thumbnail caching** (off by default) turns away programs that make
  thumbnails when they open the drive's files, so those aren't downloaded for it
  either. GNOME's, Xfce's and KDE's are known; what others store in
  `~/.cache/thumbnails` is removed at once. qimgv makes thumbnails itself and
  keeps them in `~/.cache/qimgv`: those of the drive's files are recognised by
  their names (`src/viewer.rs`) and removed at once too, or on unmount with this
  option off. **Clear system thumbnails on
  unmount** still looks for any that are left, also from before.
- **Mount method** says what the drive looks like to other programs: a **Local
  disk**, or a **Network disk**, for which most desktops don't make thumbnails
  by default (GNOME Files: *Show Thumbnails: On This Device Only*). Desktops
  only know a fixed list of network disks, so it then calls itself `sshfs` in
  the mount table. It can be changed while the drive isn't mounted.
  Nemo, Caja, PCManFM and elementary's Files take every mounted disk for a local
  one. Turning on **Disable thumbnail caching** says which setting to change in
  your file browser (`src/browser.rs`).
- There is no log. Log messages are left out when the app is compiled, and what
  libraries or programs opened by the app might print is discarded rather than
  passed on to your system's journal (except in a terminal).
- The process marks itself non-dumpable so keys can't leak into core dumps.
- At most 3 files download at once by default, to go easy on the server
  (**Parallel downloads** in the bottom bar, 1–8; changes apply right away).
- The drive never makes your system hang: every request from a program
  reading it is answered within two minutes (with an I/O error at worst),
  downloads that stall are given up after 30 seconds, and memory use stays bounded (a server
  that ignores partial downloads can't make it load a huge file into memory).
- If the app crashes or is killed, a small helper process unmounts the drive
  right away, so you never get a dead "Transport endpoint is not connected"
  folder. Should you ever see one anyway,
  `fusermount3 -u -z /media/$USER/CryptPad/CryptDrive` removes it (the app also
  does this on its next start).
- The app never deletes or writes anything on your computer outside its own
  config, its mount folders in `/media/<you>/CryptPad`, and thumbnails of the
  drive's files.
- Messages from the server's history are handled the way the web client
  handles them. Live messages from other users have their Ed25519 signature
  checked against the channel's validate key.
- Remote servers must use `https://` (`http://` is accepted only for
  `localhost`). The login block is only fetched from your chosen server or its
  file host.
- `.html` launchers only point at your own CryptPad server (or, for CryptPad
  "links", at plain http(s) URLs).

## Command line

```
cryptpad-mount                 start in the tray (if needed) and show the settings window
cryptpad-mount --background    only run in the tray and mount the drive (used at login)
cryptpad-mount --setup         open the sign-in / settings window
cryptpad-mount quit            unmount the drive and stop every running copy
cryptpad-mount sign-out        sign out and forget the account on this computer
cryptpad-mount --list          print the drive contents without mounting
cryptpad-mount --check-writable  check the drive can be written safely (only reads)
cryptpad-mount --check <url>   test whether a server is compatible (no account needed)
```
`CRYPTPAD_MOUNT_DEV_MOUNT=/some/folder/CryptDrive` (with its own
`XDG_CONFIG_HOME` and `XDG_RUNTIME_DIR`) runs a separate test copy mounted
there, leaving the installed app alone: for testing against a local CryptPad
server.
`CRYPTPAD_MOUNT_SCREENSHOT=out.png cryptpad-mount --setup` saves a screenshot
of the settings window and exits.

## Limitations (v0.1)

- Document contents are not exported to files (they open in the browser).
- Team drives and the trash are not shown.
- Password-protected shared folders are opened only if the password is saved
  in your drive (which is what CryptPad normally does).

## Layout

```
src/crypto.rs    chainpad-crypto / file-crypto / login-block port
src/hash.rs      CryptPad hash & href parsing
src/chainpad.rs  ChainPad (history replay, best-chain selection, writing patches)
src/jsjson.rs    JSON written exactly as CryptPad's JavaScript writes it
src/edit.rs      drive changes (folders, moves, trash, files) as the web client makes them
src/drafts.rs    files being written, until uploaded
src/saver.rs     the queue that uploads them and adds them to the drive
src/upload.rs    signed RPC and file uploads
src/netflux.rs   websocket protocol (JOIN, GET_HISTORY, live messages)
src/server.rs    /api/config discovery, browser-token → drive key
src/drive.rs     drive JSON → file tree (folders, shared folders, names)
src/sync.rs      keeps the drive and shared folders up to date, sends changes
src/blob.rs      ranged download, reading ahead, decryption, cache, sizes
src/fs.rs        FUSE filesystem
src/announce.rs  telling open file manager windows about remote changes
src/daemon.rs    tray icon, mount lifecycle, reconnects
src/gui.rs       egui setup window
src/contents.rs  files being written, page by page, however large
src/inhibit.rs   holds off logout and shutdown while files are copied
src/thumbs.rs    keeps thumbnails of the drive's files off the disk
src/viewer.rs    recognises thumbnails that qimgv made of the drive's files
src/traces.rs    clears recent files after unmounting, makes sure nothing is logged
src/memory.rs    how much memory there is
src/icon.rs      logo rendering (app + monochrome tray icons), theme detection
src/x11.rs       window placement and raising, keep-on-top sync (EWMH)
src/panel.rs     which screen corner the tray icon is in
src/instance.rs  finds and stops other running copies (other versions, `quit`)
assets/          CryptPad logo, README images
packaging/       .desktop launcher, AppStream metainfo, AppImage build
src/stress.rs    stress tests with very big drives (tests only)
```

Tests: `cargo test`, and `cargo test fuse -- --ignored` for the real FUSE mount
test. `cargo test --release stress -- --ignored --nocapture` times a big drive
(`CPM_FOLDERS`, `CPM_FILES`).
