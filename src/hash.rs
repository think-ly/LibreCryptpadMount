//! Parsing of CryptPad hashes and hrefs (subset of `common-hash.js`)

use anyhow::{Result, anyhow, bail};

use crate::crypto::{self, ChannelKeys, FileKeys};

/// What an href found in the drive points to
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedHref {
    /// Application, eg "pad", "code", "sheet", "file", "drive"
    pub app: String,
    /// The part after `#`, eg `/2/pad/edit/<key>/`
    pub hash: String,
}

/// Split `"/pad/#/2/pad/edit/xxx/"` or `"https://host/pad/#/..."` into app + hash
pub fn parse_href(href: &str) -> Option<ParsedHref> {
    let (before, hash) = href.split_once('#')?;
    let path = match before.find("://") {
        Some(i) => {
            let rest = &before[i + 3..];
            rest.find('/').map(|j| &rest[j..]).unwrap_or("/")
        }
        None => before,
    };
    let app = path
        .trim_matches('/')
        .split('/')
        .next()
        .unwrap_or("")
        .to_string();
    if app.is_empty() {
        return None;
    }
    Some(ParsedHref {
        app,
        hash: hash.to_string(),
    })
}

fn hash_parts(hash: &str) -> Vec<&str> {
    // `fixDuplicateSlashes` + split
    hash.split('/').filter(|s| !s.is_empty()).collect()
}

fn b64_to_hex(s: &str) -> Result<String> {
    Ok(hex::encode(crypto::b64_decode(s)?))
}

/// Keys of a realtime document or drive from its hash (`Hash.getSecrets` for
/// type "pad"/"drive")
pub fn channel_secrets(hash: &str, password: Option<&str>) -> Result<ChannelKeys> {
    let p = hash_parts(hash);
    match p.first().copied() {
        Some("1") => {
            // /1/<edit|view>/<b64 channel>/<key>/
            let mode = p.get(1).ok_or_else(|| anyhow!("truncated hash"))?;
            let chan = b64_to_hex(p.get(2).ok_or_else(|| anyhow!("truncated hash"))?)?;
            let key = p.get(3).ok_or_else(|| anyhow!("truncated hash"))?;
            if chan.len() != 32 {
                bail!("invalid channel id in hash");
            }
            match *mode {
                "edit" => crypto::edit_cryptor1(chan, key),
                "view" => crypto::view_cryptor1(chan, key),
                _ => bail!("unsupported hash mode"),
            }
        }
        Some("2") => {
            // /2/<app>/<edit|view>/<key>/[p/]...
            let mode = p.get(2).ok_or_else(|| anyhow!("truncated hash"))?;
            let key = p.get(3).ok_or_else(|| anyhow!("truncated hash"))?;
            let k = match *mode {
                "edit" => crypto::edit_cryptor2(key, password)?,
                "view" => crypto::view_cryptor2(key, password)?,
                _ => bail!("unsupported hash mode"),
            };
            Ok(k)
        }
        Some("3") => bail!("hidden hashes (/3/) cannot be opened without the original link"),
        _ => bail!("unsupported or legacy hash format"),
    }
}

/// Keys of an uploaded file from its hash (`/2/file/<key>/` or `/1/<chan>/<key>/`)
pub fn file_secrets(hash: &str, password: Option<&str>) -> Result<FileKeys> {
    let p = hash_parts(hash);
    match p.first().copied() {
        Some("1") => {
            let chan = b64_to_hex(p.get(1).ok_or_else(|| anyhow!("truncated hash"))?)?;
            let key = crypto::b64_decode(p.get(2).ok_or_else(|| anyhow!("truncated hash"))?)?;
            let crypt_key: [u8; 32] = key.try_into().map_err(|_| anyhow!("bad file key"))?;
            Ok(FileKeys {
                channel: chan,
                crypt_key,
            })
        }
        Some("2") => {
            let key = p.get(2).ok_or_else(|| anyhow!("truncated hash"))?;
            let k = crypto::file_cryptor2(key, password)?;
            if k.channel.len() != 48 {
                bail!("invalid file id");
            }
            Ok(k)
        }
        _ => bail!("unsupported file hash"),
    }
}

/// `Hash.getBlobPathFromHex`
pub fn blob_path(channel_hex: &str) -> String {
    format!(
        "/blob/{}/{}",
        &channel_hex[..2.min(channel_hex.len())],
        channel_hex
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn href_parsing() {
        let p = parse_href("/pad/#/2/pad/edit/abc/").unwrap();
        assert_eq!(p.app, "pad");
        assert_eq!(p.hash, "/2/pad/edit/abc/");
        let p = parse_href("https://cryptpad.example/file/#/2/file/xyz/").unwrap();
        assert_eq!(p.app, "file");
        assert!(parse_href("/pad/").is_none());
    }

    #[test]
    fn blob_paths() {
        assert_eq!(blob_path("abcdef"), "/blob/ab/abcdef");
    }
}
