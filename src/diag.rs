//! Command-line diagnostics

use anyhow::{Context, Result};

use crate::config::{self, Config};
use crate::drive::{Kind, ROOT_INO, Tree};
use crate::netflux::Client;
use crate::server;
use crate::sync::DriveSync;

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

/// `--check <server>`: test discovery and the websocket protocol without an
/// account. Joins a random (empty) channel and asks for its history, which
/// creates nothing on the server
pub fn check(server_arg: &str) -> Result<()> {
    runtime()?.block_on(async {
        let origin = server::normalize_origin(server_arg)?;
        let http = server::http_client()?;
        let info = server::discover(&http, &origin).await?;
        println!("origin:     {}", info.origin);
        println!("websocket:  {}", info.ws_url);
        println!("file host:  {}", info.file_host);
        let (client, _ev) = Client::connect(&info.ws_url, &info.origin).await?;
        println!("websocket:  connected, identified");
        let mut chan = [0u8; 16];
        std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut chan)?;
        let chan = hex::encode(chan);
        client.join(&chan).await.context("JOIN failed")?;
        println!("join:       ok");
        let h = client.history(&chan).await.context("GET_HISTORY failed")?;
        println!(
            "history:    ok ({} messages, as expected for a fresh channel)",
            h.messages.len()
        );
        println!("server looks compatible.");
        Ok(())
    })
}

/// `--list`: print the configured drive as a tree, without mounting
pub fn list() -> Result<()> {
    let cfg = Config::load().context("not configured: run `cryptpad-mount --setup` first")?;
    let secret = config::load_secret(&cfg)?;
    runtime()?.block_on(async {
        let origin = server::normalize_origin(&cfg.server)?;
        let http = server::http_client()?;
        let info = server::discover(&http, &origin).await?;
        let mut sync = DriveSync::new(info, &secret)?;
        let _conn = sync.connect().await?;
        let tree = sync.build_tree().unwrap_or_default();
        print_dir(&tree, ROOT_INO, 0);
        println!(
            "\n{} in the drive, {} in its trash, {} shared folders",
            crate::daemon::items_text(tree.item_counts().drive),
            crate::daemon::items_text(tree.item_counts().trash),
            sync.shared_folder_count()
        );
        Ok(())
    })
}

fn print_dir(tree: &Tree, ino: u64, depth: usize) {
    let Some(Kind::Dir(children)) = tree.nodes.get(&ino).map(|n| &n.kind) else {
        return;
    };
    for (name, child) in children {
        let node = &tree.nodes[child];
        let tag = match node.kind {
            Kind::Dir(_) => "/",
            Kind::Blob(_) => "",
            Kind::Text(_) => "  (link)",
        };
        println!("{}{}{}", "  ".repeat(depth), name, tag);
        print_dir(tree, *child, depth + 1);
    }
}

/// `--check-writable`: whether the drive (and each shared folder) is in the
/// format this program can write safely, and whether uploads would work.
/// Only reads
pub fn check_writable() -> Result<()> {
    let cfg = Config::load().context("not configured: run `cryptpad-mount --setup` first")?;
    let secret = match config::load_secret(&cfg) {
        Ok(s) => s,
        Err(e) => {
            let token = config::load_token(&cfg).ok_or(e)?;
            runtime()?.block_on(async {
                let origin = server::normalize_origin(&cfg.server)?;
                let http = server::http_client()?;
                let info = server::discover(&http, &origin).await?;
                server::resolve_user_hash(&http, &info, &server::parse_token(&token)?).await
            })?
        }
    };
    runtime()?.block_on(async {
        let origin = server::normalize_origin(&cfg.server)?;
        let http = server::http_client()?;
        let info = server::discover(&http, &origin).await?;
        let max = info.max_upload;
        let mut sync = DriveSync::new(info, &secret)?;
        let _conn = sync.connect().await?;
        let mut all = true;
        for (what, ok) in sync.writable_report() {
            all &= ok;
            println!("{:<44} {}", what, if ok { "ok" } else { "NOT in the expected format: won't be written" });
        }
        println!(
            "{:<44} {}",
            "account key (for uploads)",
            if sync.account().is_some() { "ok" } else { "missing: files can't be uploaded" }
        );
        println!("{:<44} {} MB", "largest file the server accepts", max / 1_000_000);
        println!("\n{}", if all { "Everything can be written safely." } else { "Some parts will stay read-only." });
        Ok(())
    })
}

