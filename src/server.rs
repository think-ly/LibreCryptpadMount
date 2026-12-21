//! Server discovery and turning what the user pasted from their browser into
//! the secret that unlocks their CryptDrive

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use crate::crypto;

#[derive(Debug, Clone)]
pub struct ServerInfo {
    /// eg `https://cryptpad.example.org` (no trailing slash)
    pub origin: String,
    pub ws_url: String,
    /// Where `/blob/...` and `/block/...` are served (often == origin)
    pub file_host: String,
    /// Largest file the server accepts (`maxUploadSize`)
    pub max_upload: u64,
}

/// `maxUploadSize` unless the server says otherwise
const DEFAULT_MAX_UPLOAD: u64 = 20 * 1024 * 1024;

pub fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!(
            "cryptpad-mount/{} (+{})",
            env!("CARGO_PKG_VERSION"),
            crate::REPO_URL
        ))
        .connect_timeout(Duration::from_secs(15))
        // A connection that has died (the computer slept, or the network
        // changed) is noticed, and not used again
        .http2_keep_alive_interval(Duration::from_secs(10))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .https_only(false) // checked ourselves in `normalize_origin` (http only for localhost)
        .build()
        .context("could not create HTTP client")
}

/// Accept "cryptpad.example.org", "https://cryptpad.example.org/drive/#..."
/// and return the bare origin. Plain http is only allowed for local testing
pub fn normalize_origin(input: &str) -> Result<String> {
    let mut s = input.trim().to_string();
    if s.is_empty() {
        bail!("server address is empty");
    }
    if !s.contains("://") {
        s = format!("https://{s}");
    }
    let (scheme, rest) = s.split_once("://").unwrap();
    let host = rest.split(['/', '#', '?']).next().unwrap_or("");
    if host.is_empty() || host.contains('@') || host.contains(char::is_whitespace) {
        bail!("invalid server address");
    }
    let hostname = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    let local = matches!(hostname, "localhost" | "127.0.0.1" | "[::1]");
    match scheme {
        "https" => {}
        "http" if local => {}
        "http" => bail!("refusing to use unencrypted http:// for a remote server; use https://"),
        _ => bail!("unsupported URL scheme"),
    }
    Ok(format!("{scheme}://{host}"))
}

/// Read `/api/config` (an AMD module wrapping a JSON object) for the
/// websocket path and file host. Falls back to CryptPad defaults
pub async fn discover(client: &reqwest::Client, origin: &str) -> Result<ServerInfo> {
    let url = format!("{origin}/api/config");
    let text = client
        .get(&url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .with_context(|| format!("could not reach {origin}"))?
        .error_for_status()
        .with_context(|| format!("{origin} does not look like a CryptPad server"))?
        .text()
        .await?;
    let cfg = extract_object(&text);
    let get = |k: &str| {
        cfg.as_ref()
            .and_then(|c| c.get(k))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let ws_url = crate::netflux::websocket_url(origin, get("websocketPath").as_deref())?;
    let file_host = match get("fileHost").filter(|s| !s.is_empty()) {
        Some(h) => normalize_origin(&h)?,
        None => origin.to_string(),
    };
    let max_upload = cfg
        .as_ref()
        .and_then(|c| c.get("maxUploadSize"))
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_UPLOAD);
    Ok(ServerInfo {
        origin: origin.to_string(),
        ws_url,
        file_host,
        max_upload,
    })
}

/// Find the first JSON object literal in a JS file and parse it
fn extract_object(js: &str) -> Option<Value> {
    let mut from = 0;
    while let Some(off) = js[from..].find('{') {
        let start = from + off;
        let mut de = serde_json::Deserializer::from_str(&js[start..]).into_iter::<Value>();
        if let Some(Ok(v @ Value::Object(_))) = de.next()
            && (v.get("websocketPath").is_some()
                || v.get("httpUnsafeOrigin").is_some()
                || v.get("fileHost").is_some())
        {
            return Some(v);
        }
        from = start + 1;
    }
    None
}

/// The values the user copies out of their logged-in browser tab
#[derive(Debug, Default)]
pub struct BrowserToken {
    pub origin: Option<String>,
    pub user_hash: Option<String>,
    pub block_hash: Option<String>,
    pub session_jwt: Option<String>,
}

/// The snippet the user runs in the browser console. It only reads the three
/// values CryptPad's own login code stores in localStorage
pub const CONSOLE_SNIPPET: &str = "copy(JSON.stringify({origin: location.origin, user: localStorage.User_hash, block: localStorage.Block_hash, jwt: localStorage.Session_JWT}))";

pub fn parse_token(pasted: &str) -> Result<BrowserToken> {
    let pasted = pasted.trim();
    if pasted.starts_with('{') {
        let v: Value = serde_json::from_str(pasted).context("pasted text is not valid JSON")?;
        let get = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let t = BrowserToken {
            origin: get("origin"),
            user_hash: get("user").or_else(|| get("User_hash")),
            block_hash: get("block").or_else(|| get("Block_hash")),
            session_jwt: get("jwt").or_else(|| get("Session_JWT")),
        };
        if t.user_hash.is_none() && t.block_hash.is_none() {
            bail!("that browser session is not logged in (no User_hash / Block_hash found)");
        }
        return Ok(t);
    }
    // A bare value: either a block URL or a drive hash
    if pasted.starts_with("http") && pasted.contains("/block/") {
        return Ok(BrowserToken {
            block_hash: Some(pasted.to_string()),
            ..Default::default()
        });
    }
    if pasted.starts_with("/1/") || pasted.starts_with("/2/") {
        return Ok(BrowserToken {
            user_hash: Some(pasted.to_string()),
            ..Default::default()
        });
    }
    bail!("unrecognised input: paste the text copied by the console snippet")
}

/// Resolve a pasted token into the user's drive hash (`User_hash`)
pub async fn resolve_user_hash(
    client: &reqwest::Client,
    info: &ServerInfo,
    t: &BrowserToken,
) -> Result<String> {
    if let Some(h) = &t.user_hash {
        return Ok(h.clone());
    }
    let block = t
        .block_hash
        .as_deref()
        .ok_or_else(|| anyhow!("no login information"))?;
    let (url, key) = block
        .split_once('#')
        .ok_or_else(|| anyhow!("malformed Block_hash"))?;
    // Only fetch blocks from the server the user chose
    let block_origin = normalize_origin(url)?;
    if block_origin != info.origin && block_origin != info.file_host {
        bail!(
            "the login block lives on {block_origin}, which is not {}",
            info.origin
        );
    }
    let path = url
        .split_once("://")
        .and_then(|(_, r)| r.find('/').map(|i| &r[i..]))
        .unwrap_or("");
    if !path.starts_with("/block/") {
        bail!("malformed Block_hash");
    }
    let symmetric = crypto::b64_decode(key)?;
    let mut req = client
        .get(format!("{block_origin}{path}"))
        .timeout(Duration::from_secs(20));
    if let Some(jwt) = &t.session_jwt {
        req = req.bearer_auth(jwt);
    }
    let resp = req.send().await.context("could not fetch login block")?;
    match resp.status().as_u16() {
        200 => {}
        401 => bail!(
            "the server requires two-factor authentication for this account and the session token \
             was missing or expired; log in again in the browser and copy a fresh token"
        ),
        404 => bail!("login block not found (account deleted or password changed?)"),
        s => bail!("server answered {s} while fetching the login block"),
    }
    let bytes = resp.bytes().await?;
    let v = crypto::decrypt_block(&bytes, &symmetric)?;
    v.get("User_hash")
        .and_then(|h| h.as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("login block does not contain a drive hash"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        assert_eq!(
            normalize_origin("cryptpad.fr").unwrap(),
            "https://cryptpad.fr"
        );
        assert_eq!(
            normalize_origin("https://x.org/drive/#/2/x").unwrap(),
            "https://x.org"
        );
        assert_eq!(
            normalize_origin("http://localhost:3000/").unwrap(),
            "http://localhost:3000"
        );
        assert!(normalize_origin("http://evil.example").is_err());
        assert!(normalize_origin("https://user@host").is_err());
    }

    #[test]
    fn api_config_parsing() {
        let js = "define(function(){\n    var obj = {\"httpUnsafeOrigin\":\"https://a\",\"websocketPath\":\"/ws\",\"fileHost\":\"https://f.a\"};\n    return obj;\n});";
        let v = extract_object(js).unwrap();
        assert_eq!(v["websocketPath"], "/ws");
    }

    #[test]
    fn token_parsing() {
        let t =
            parse_token(r#"{"origin":"https://a","block":"https://a/block/ab/abc#k","jwt":""}"#)
                .unwrap();
        assert!(t.block_hash.is_some() && t.session_jwt.is_none());
        assert!(parse_token(r#"{"origin":"https://a"}"#).is_err());
        assert!(
            parse_token("/2/drive/edit/abc/")
                .unwrap()
                .user_hash
                .is_some()
        );
    }
}
