//! Keeps the computer from being shut down, or the session from being
//! ended, unnoticed while files are still being copied to the server: the
//! desktop then says so and asks

use zbus::zvariant::OwnedFd;

const REASON: &str = "Files are still being copied to your CryptDrive";
/// org.gnome.SessionManager: logging out (or shutting down), and suspending
const GNOME_FLAGS: u32 = 1 | 4;

pub enum Inhibitor {
    /// GNOME's session manager, with the cookie to end it
    Gnome(zbus::Connection, u32),
    /// systemd-logind (any other desktop): ends when this is closed
    #[allow(dead_code)]
    Login(OwnedFd),
}

/// Start, if the desktop offers a way
pub async fn start() -> Option<Inhibitor> {
    match gnome().await {
        Ok(i) => return Some(i),
        Err(e) => log::debug!("no GNOME session manager: {e}"),
    }
    match login().await {
        Ok(i) => Some(i),
        Err(e) => {
            log::info!("can't hold off a shutdown while files are copied: {e}");
            None
        }
    }
}

async fn gnome() -> zbus::Result<Inhibitor> {
    let conn = zbus::Connection::session().await?;
    let name = "org.gnome.SessionManager";
    let cookie: u32 = conn
        .call_method(
            Some(name),
            "/org/gnome/SessionManager",
            Some(name),
            "Inhibit",
            &(crate::APP_ID, 0u32, REASON, GNOME_FLAGS),
        )
        .await?
        .body()
        .deserialize()?;
    // (It also ends if this connection does)
    Ok(Inhibitor::Gnome(conn, cookie))
}

async fn login() -> zbus::Result<Inhibitor> {
    let conn = zbus::Connection::system().await?;
    let fd: OwnedFd = conn
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &("shutdown:sleep", "CryptPad Mount", REASON, "block"),
        )
        .await?
        .body()
        .deserialize()?;
    Ok(Inhibitor::Login(fd))
}

impl Inhibitor {
    pub async fn stop(self) {
        if let Inhibitor::Gnome(conn, cookie) = self {
            let name = "org.gnome.SessionManager";
            let _ = conn
                .call_method(Some(name), "/org/gnome/SessionManager", Some(name), "Uninhibit", &(cookie,))
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    /// On a GNOME desktop: `cargo test inhibit -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn hold_and_let_go() {
        let count = || async {
            let conn = zbus::Connection::session().await.unwrap();
            let name = "org.gnome.SessionManager";
            let reply = conn.call_method(Some(name), "/org/gnome/SessionManager", Some(name), "IsInhibited", &(1u32,)).await.unwrap();
            reply.body().deserialize::<bool>().unwrap()
        };
        assert!(!count().await, "something else holds off logging out");
        let i = super::start().await.unwrap();
        assert!(count().await);
        i.stop().await;
        assert!(!count().await);
    }
}
