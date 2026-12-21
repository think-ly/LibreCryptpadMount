//! Stress tests with very large drives, kept out of the normal test run:
//! `cargo test --release stress -- --ignored --nocapture --test-threads 1`
//!
//! Sizes are `CPM_FOLDERS` folders of `CPM_FILES` files each

use std::collections::HashMap;
use std::time::Instant;

use serde_json::{Map, Value, json};

use crate::drive::{self, DriveData, InodeMap, Space, Tree};
use crate::server::ServerInfo;

pub fn env(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

pub fn info() -> ServerInfo {
    ServerInfo {
        origin: "http://localhost:3000".into(),
        ws_url: "ws://localhost:3000/cryptpad_websocket".into(),
        file_host: "http://localhost:3000".into(),
        max_upload: 1 << 30,
    }
}

/// Resident memory of this process, in MB
pub fn rss_mb() -> usize {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    s.lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches(" kB").parse::<usize>().ok())
        .unwrap_or(0)
        / 1024
}

pub fn timed<T>(what: &str, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let r = f();
    println!("{what:<44} {:>10.1} ms   rss {} MB", t.elapsed().as_secs_f64() * 1e3, rss_mb());
    r
}

/// A drive document the way CryptPad stores it
pub fn document(folders: usize, files: usize) -> Value {
    let mut root = Map::new();
    let mut data = Map::new();
    let mut id = 1_000_000_000_000_000u64;
    let mut n = 0u64;
    for d in 0..folders {
        let mut folder = Map::new();
        for f in 0..files {
            id += 7;
            n += 1;
            let mut seed = [0u8; 18];
            seed[..8].copy_from_slice(&n.to_le_bytes());
            let key = crate::crypto::b64_encode_safe(&seed);
            let chan = crate::crypto::file_cryptor2(&key, None).unwrap().channel;
            folder.insert(format!("{n:032x}"), json!(id));
            data.insert(
                id.to_string(),
                json!({
                    "href": format!("/file/#/2/file/{key}/"),
                    "atime": 1_700_000_000_000u64 + n,
                    "ctime": 1_700_000_000_000u64 + n,
                    "title": format!("file {f:05}.bin"),
                    "channel": chan,
                    "owners": ["AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="],
                    "fileType": "application/octet-stream",
                }),
            );
        }
        root.insert(format!("folder {d:06}"), Value::Object(folder));
    }
    json!({"drive": {"root": root, "filesData": data, "trash": {}, "template": [], "static": {}, "sharedFolders": {}}})
}

pub fn tree_of(doc: &Value, inodes: &mut InodeMap) -> Tree {
    drive::build_tree(
        &info(),
        inodes,
        &DriveData {
            drive: drive::drive_of(doc),
            shared: &HashMap::new(),
        },
    )
}

/// Every step of showing a drive and of changing one thing in it
#[test]
#[ignore]
fn stress_document() {
    let (folders, files) = (env("CPM_FOLDERS", 100), env("CPM_FILES", 100));
    println!("\n== {folders} folders x {files} files = {} files", folders * files);
    let doc = timed("make the document", || document(folders, files));
    let text = timed("write the document (sortify)", || crate::jsjson::sortify(&doc).unwrap());
    println!("document: {:.1} MB", text.len() as f64 / 1e6);
    let parsed: Value = timed("parse the document", || serde_json::from_str(&text).unwrap());
    let mut inodes = InodeMap::default();
    let tree = timed("build the tree (first)", || tree_of(&parsed, &mut inodes));
    let again = timed("build the tree (again)", || tree_of(&parsed, &mut inodes));
    timed("compare two trees", || assert!(crate::announce::diff(&tree, &again).is_empty()));
    timed("count items", || tree.item_counts());
    drop((tree, again));

    let mut sync = timed("load it", || crate::sync::tests::loaded(&doc));
    let mut tree = timed("build the tree", || sync.build_tree().unwrap());
    let edits = env("CPM_EDITS", 1000);
    timed(&format!("{edits} new folders"), || {
        for i in 0..edits {
            let name = format!("new {i}");
            let touch = crate::drive::Touch::At { parent: drive::ROOT_INO, key: name.clone(), id: None };
            sync.accept(&Space::Main, crate::edit::mkdir(Space::Main, vec![], name), None).unwrap();
            sync.touch_tree(&mut tree, &[touch]);
        }
    });
    timed("make one patch of them", || sync.commit_for_test());
}

/// Where the time goes when uploading, against the configured server (the
/// test copy's: run with its XDG_CONFIG_HOME). Uploads `CPM_N` files of
/// `CPM_SIZE` bytes that are never added to the drive
#[test]
#[ignore]
fn upload_steps() {
    use crate::{config, server};
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let cfg = config::Config::load().unwrap();
        assert!(cfg.server.contains("localhost"), "only for the test server");
        let http = server::http_client().unwrap();
        let info = server::discover(&http, &server::normalize_origin(&cfg.server).unwrap()).await.unwrap();
        let token = server::parse_token(&config::load_token(&cfg).unwrap()).unwrap();
        let hash = server::resolve_user_hash(&http, &info, &token).await.unwrap();
        let mut sync = crate::sync::DriveSync::new(info.clone(), &hash).unwrap();
        let (client, _events) = sync.connect().await.unwrap();
        let up = std::sync::Arc::new(crate::upload::Uploader {
            http,
            info,
            rpc: crate::upload::Rpc::new(client, sync.account().unwrap()),
            turn: Default::default(),
        });
        let data = vec![7u8; env("CPM_SIZE", 1000)];
        for _ in 0..env("CPM_N", 5) {
            let t = Instant::now();
            let p = up.prepare().await.unwrap();
            let prepared = t.elapsed();
            let t = Instant::now();
            up.rpc.call("COOKIE", json!("")).await.unwrap();
            let rpc = t.elapsed();
            let t = Instant::now();
            let mut u = up.open(Some(p), "x", "y", data.len() as u64, 0).await.unwrap();
            for page in data.chunks(crate::contents::PAGE as usize) {
                u.add(page).unwrap();
            }
            u.finish().await.unwrap();
            u.complete(&up.rpc).await.unwrap();
            println!("prepare {prepared:?}  a simple rpc {rpc:?}  upload {:?}", t.elapsed());
        }
    });
}

/// Put `CPM_FOLDERS` folders of `CPM_FILES` files each into the test
/// account's drive (entries only: the files themselves aren't uploaded), to
/// see how the server and the mount cope
#[test]
#[ignore]
fn fill_test_drive() {
    use crate::{config, server};
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let cfg = config::Config::load().unwrap();
        assert!(cfg.server.contains("localhost"), "only for the test server");
        let http = server::http_client().unwrap();
        let info = server::discover(&http, &server::normalize_origin(&cfg.server).unwrap()).await.unwrap();
        let token = server::parse_token(&config::load_token(&cfg).unwrap()).unwrap();
        let hash = server::resolve_user_hash(&http, &info, &token).await.unwrap();
        let mut sync = crate::sync::DriveSync::new(info.clone(), &hash).unwrap();
        let (client, _events) = sync.connect().await.unwrap();
        let more = document(env("CPM_FOLDERS", 100), env("CPM_FILES", 100));
        let change: crate::edit::Change = std::sync::Arc::new(move |doc: &mut Value| {
            for part in ["root", "filesData"] {
                let to = doc["drive"][part].as_object_mut().unwrap();
                for (k, v) in more["drive"][part].as_object().unwrap() {
                    to.insert(k.clone(), v.clone());
                }
            }
            Ok(())
        });
        sync.accept(&Space::Main, change, None).unwrap();
        while let Some(c) = sync.begin_commit(&client).unwrap() {
            let t = Instant::now();
            let mut c = c;
            c.accepted.as_mut().await.unwrap();
            println!("the server accepted a message after {:?}", t.elapsed());
            sync.finish_commit(c);
        }
    });
}

/// How long the server takes to load a drive whose last message is a
/// checkpoint, for growing drives. Uses a channel of its own
#[test]
#[ignore]
fn load_times() {
    use crate::server;
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let http = server::http_client().unwrap();
        let info = server::discover(&http, "http://localhost:3000").await.unwrap();
        for files in [1000, 5000, 10_000, 20_000, 40_000, 60_000] {
            let seed = crate::crypto::random_bytes::<18>().unwrap();
            let hash = format!("/2/drive/edit/{}/", crate::crypto::b64_encode_safe(&seed));
            let keys = drive::drive_keys(&hash, None).unwrap();
            let (client, _ev) = crate::netflux::Client::connect(&info.ws_url, &info.origin).await.unwrap();
            let mut ch = drive::load_channel(&client, keys.clone()).await.unwrap();
            let text = crate::jsjson::sortify(&document(files / 100, 100)).unwrap();
            let mut size = 0;
            for what in ["patch", "checkpoint"] {
                let m = match what {
                    "patch" => ch.chain.patch_to(&text).unwrap(),
                    _ => ch.chain.checkpoint().unwrap(),
                };
                let enc = crate::crypto::encrypt_channel_message(&m, &keys).unwrap();
                let enc = if what == "patch" { enc } else { crate::crypto::checkpoint_prefix(&m) + &enc };
                size = enc.len();
                client.broadcast(&keys.channel, &enc).await.unwrap();
                assert!(ch.chain.push(&m));
            }
            drop(client);
            let (client, _ev) = crate::netflux::Client::connect(&info.ws_url, &info.origin).await.unwrap();
            let t = Instant::now();
            let ch = drive::load_channel(&client, keys).await.unwrap();
            assert_eq!(ch.chain.document().unwrap(), text);
            println!("{files:>6} files: {:>5.1} MB per checkpoint, loaded in {:.1?}", size as f64 / 1e6, t.elapsed());
        }
    });
}
