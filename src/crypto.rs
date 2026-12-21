//! Re-implementation of the parts of `chainpad-crypto` (and CryptPad's
//! `file-crypto.js` / `login-block.js`) that a read-only client needs
//!
//! Everything here mirrors the JavaScript byte-for-byte:
//!  * `Nacl.hash` is SHA-512
//!  * `Nacl.secretbox` is XSalsa20-Poly1305 with the tag prepended
//!  * `Nacl.sign` is Ed25519 with the 64-byte signature prepended
//!  * base64 is the standard alphabet; "url safe" variants only swap `/` for `-`

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use crypto_secretbox::XSalsa20Poly1305;
use crypto_secretbox::aead::{Aead, KeyInit};
use ed25519_dalek::{Signature, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256, Sha512};

const B64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_encode_padding(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

pub fn b64_encode(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

/// Decode standard base64, tolerating missing padding and the `-` for `/`
/// substitution CryptPad uses inside URLs
pub fn b64_decode(s: &str) -> Result<Vec<u8>> {
    B64.decode(s.trim().replace('-', "/"))
        .context("invalid base64")
}

/// `b64Encode` from chainpad-crypto: url-ish base64 without padding
pub fn b64_encode_safe(bytes: &[u8]) -> String {
    b64_encode(bytes)
        .replace('/', "-")
        .trim_end_matches('=')
        .to_string()
}

pub fn sha512(data: &[u8]) -> [u8; 64] {
    let mut out = [0u8; 64];
    out.copy_from_slice(&Sha512::digest(data));
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

pub fn secretbox_open(boxed: &[u8], nonce: &[u8; 24], key: &[u8; 32]) -> Result<Vec<u8>> {
    let cipher = XSalsa20Poly1305::new(key.into());
    cipher
        .decrypt(nonce.into(), boxed)
        .map_err(|_| anyhow!("decryption failed (wrong key or corrupted data)"))
}

fn key32(b: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 32];
    k.copy_from_slice(&b[..32]);
    k
}

/// Keys needed to read a realtime (chainpad) channel
#[derive(Clone)]
pub struct ChannelKeys {
    /// 32 hex chars (pads/drives) identifying the channel on the server
    pub channel: String,
    /// XSalsa20-Poly1305 key for message contents
    pub crypt_key: [u8; 32],
    /// Ed25519 public key that signs every message (base64), if known from the hash
    pub validate_key: Option<String>,
    /// Key used to encrypt edit-hrefs inside shared folders (base64 string form)
    pub secondary_key: Option<String>,
    /// Ed25519 seed that signs our messages; only with an edit hash
    pub sign_seed: Option<[u8; 32]>,
}

impl std::fmt::Debug for ChannelKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print key material
        f.debug_struct("ChannelKeys")
            .field("channel", &self.channel)
            .finish_non_exhaustive()
    }
}

/// Keys needed to read an uploaded file ("blob")
#[derive(Clone)]
pub struct FileKeys {
    /// 48 hex chars: blob id on the server
    pub channel: String,
    pub crypt_key: [u8; 32],
}

impl std::fmt::Debug for FileKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileKeys")
            .field("channel", &self.channel)
            .finish_non_exhaustive()
    }
}

fn super_seed(seed: &[u8], password: Option<&str>) -> Vec<u8> {
    match password {
        Some(pw) if !pw.is_empty() => {
            let mut v = pw.as_bytes().to_vec();
            v.extend_from_slice(seed);
            v
        }
        _ => seed.to_vec(),
    }
}

/// `Crypto.createViewCryptor2`
pub fn view_cryptor2(view_key_str: &str, password: Option<&str>) -> Result<ChannelKeys> {
    let seed = b64_decode(view_key_str)?;
    let hash = sha512(&super_seed(&seed, password));
    Ok(ChannelKeys {
        channel: hex::encode(&hash[0..16]),
        crypt_key: key32(&hash[16..48]),
        validate_key: None,
        secondary_key: None,
        sign_seed: None,
    })
}

/// `Crypto.createEditCryptor2`
pub fn edit_cryptor2(edit_key_str: &str, password: Option<&str>) -> Result<ChannelKeys> {
    let seed = b64_decode(edit_key_str)?;
    if seed.len() != 18 {
        bail!("unexpected edit key length");
    }
    let hash = sha512(&super_seed(&seed, password));
    let sign = SigningKey::from_bytes(&key32(&hash[0..32]));
    // tweetnacl's 64-byte secret key is seed || public key
    let mut nacl_secret = [0u8; 64];
    nacl_secret[..32].copy_from_slice(&hash[0..32]);
    nacl_secret[32..].copy_from_slice(sign.verifying_key().as_bytes());
    let secondary = sha512(&nacl_secret);
    let view_key_str = b64_encode_safe(&hash[32..64]);
    let view = view_cryptor2(&view_key_str, password)?;
    Ok(ChannelKeys {
        validate_key: Some(b64_encode(sign.verifying_key().as_bytes())),
        secondary_key: Some(b64_encode(&secondary[..32])),
        sign_seed: Some(key32(&hash[0..32])),
        ..view
    })
}

/// `Crypto.createEditCryptor` (version 1 hashes). Channel comes from the hash itself
pub fn edit_cryptor1(channel_hex: String, edit_key_str: &str) -> Result<ChannelKeys> {
    let hash = sha512(&b64_decode(edit_key_str)?);
    let sign = SigningKey::from_bytes(&key32(&hash[0..32]));
    Ok(ChannelKeys {
        channel: channel_hex,
        crypt_key: key32(&hash[32..64]),
        validate_key: Some(b64_encode(sign.verifying_key().as_bytes())),
        secondary_key: None,
        sign_seed: Some(key32(&hash[0..32])),
    })
}

/// `Crypto.createViewCryptor` (version 1 hashes)
pub fn view_cryptor1(channel_hex: String, view_key_str: &str) -> Result<ChannelKeys> {
    let k = b64_decode(view_key_str)?;
    if k.len() != 32 {
        bail!("unexpected view key length");
    }
    Ok(ChannelKeys {
        channel: channel_hex,
        crypt_key: key32(&k),
        validate_key: None,
        secondary_key: None,
        sign_seed: None,
    })
}

/// `Crypto.createFileCryptor2`
pub fn file_cryptor2(file_key_str: &str, password: Option<&str>) -> Result<FileKeys> {
    let seed = b64_decode(file_key_str)?;
    let hash = sha512(&super_seed(&seed, password));
    Ok(FileKeys {
        channel: hex::encode(&hash[0..24]),
        crypt_key: key32(&hash[24..56]),
    })
}

/// A new file's key (`Hash.createRandomHash('file')`): returns the key as
/// written in its link (`/file/#/2/file/<key>/`) and what it unlocks
pub fn new_file_key() -> Result<(String, FileKeys)> {
    let seed: [u8; 18] = random_bytes()?;
    let key_str = b64_encode_safe(&seed);
    let keys = file_cryptor2(&key_str, None)?;
    Ok((key_str, keys))
}

/// `FileCrypto.encrypt`: the pieces to upload, in order. First the metadata
/// (`JSON.stringify(metadata)` in a box, after its 2-byte big-endian
/// length), then the contents in boxes of `PLAIN_CHUNK` bytes (an empty
/// file still gets one empty box); the nonce counts up after every box
#[cfg(test)]
pub fn encrypt_file(plain: &[u8], metadata: &str, key: &[u8; 32]) -> Result<Vec<Vec<u8>>> {
    let mut out = vec![encrypt_file_metadata(metadata, key)?];
    for (i, c) in file_chunks(plain).iter().enumerate() {
        out.push(secretbox_seal(c, &blob_nonce(i as u64 + 1), key)?);
    }
    Ok(out)
}

/// The first piece of an encrypted file: the 2-byte length, then the
/// metadata box (nonce 0)
pub fn encrypt_file_metadata(metadata: &str, key: &[u8; 32]) -> Result<Vec<u8>> {
    let meta = secretbox_seal(metadata.as_bytes(), &blob_nonce(0), key)?;
    if meta.len() > 65535 {
        bail!("the file's name is too long");
    }
    let mut first = (meta.len() as u16).to_be_bytes().to_vec();
    first.extend(meta);
    Ok(first)
}

/// The contents in `PLAIN_CHUNK` pieces, each boxed with nonce 1, 2, …
/// (an empty file is one empty piece)
#[cfg(test)]
pub fn file_chunks(plain: &[u8]) -> Vec<&[u8]> {
    let mut chunks: Vec<&[u8]> = plain.chunks(PLAIN_CHUNK as usize).collect();
    if chunks.is_empty() {
        chunks.push(&[]);
    }
    chunks
}

/// chainpad-crypto `decryptStr`: `"<b64 nonce>|<b64 box>"`
pub fn decrypt_str(s: &str, key: &[u8; 32]) -> Result<String> {
    let (n, b) = s
        .split_once('|')
        .ok_or_else(|| anyhow!("malformed ciphertext"))?;
    let nonce: [u8; 24] = b64_decode(n)?
        .try_into()
        .map_err(|_| anyhow!("bad nonce length"))?;
    let plain = secretbox_open(&b64_decode(b)?, &nonce, key)?;
    String::from_utf8(plain).context("decrypted message is not UTF-8")
}

/// Decrypt a message as stored by the server: base64(sig64 || "nonce|box").
/// If `validate_key` is given the Ed25519 signature is verified (needed for
/// messages relayed from other users; history-keeper messages were already
/// checked by the server, exactly like the web client assumes)
/// Random bytes from the kernel
pub fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0u8; N];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut b)
        .context("couldn't read random bytes")?;
    Ok(b)
}

pub fn secretbox_seal(plain: &[u8], nonce: &[u8; 24], key: &[u8; 32]) -> Result<Vec<u8>> {
    XSalsa20Poly1305::new(key.into())
        .encrypt(nonce.into(), plain)
        .map_err(|_| anyhow!("encryption failed"))
}

/// chainpad-crypto's `encrypt`: `base64(sign(nonce|secretbox(msg)))`, signed
/// with the channel's own key (the server checks it against the channel's
/// validate key)
pub fn encrypt_channel_message(msg: &str, keys: &ChannelKeys) -> Result<String> {
    let seed = keys
        .sign_seed
        .ok_or_else(|| anyhow!("no permission to edit this (read-only link)"))?;
    let nonce: [u8; 24] = random_bytes()?;
    let boxed = secretbox_seal(msg.as_bytes(), &nonce, &keys.crypt_key)?;
    let inner = format!("{}|{}", b64_encode(&nonce), b64_encode(&boxed));
    let sig = ed25519_dalek::Signer::sign(&SigningKey::from_bytes(&seed), inner.as_bytes());
    let mut signed = sig.to_bytes().to_vec();
    signed.extend_from_slice(inner.as_bytes());
    Ok(b64_encode(&signed))
}

/// The `cp|<id>|` prefix chainpad-netflux puts on checkpoints: the first 8
/// bytes of SHA-512 of the plain message
pub fn checkpoint_prefix(plain: &str) -> String {
    format!("cp|{}|", b64_encode(&sha512(plain.as_bytes())[..8]))
}

pub fn decrypt_channel_message(
    msg: &str,
    key: &[u8; 32],
    validate_key: Option<&str>,
) -> Result<String> {
    let raw = b64_decode(msg)?;
    if raw.len() < 64 {
        bail!("message too short");
    }
    if let Some(vk) = validate_key {
        let vk: [u8; 32] = b64_decode(vk)?
            .try_into()
            .map_err(|_| anyhow!("bad validate key"))?;
        let vk = VerifyingKey::from_bytes(&vk).context("bad validate key")?;
        let sig = Signature::from_slice(&raw[..64]).context("bad signature")?;
        vk.verify(&raw[64..], &sig)
            .map_err(|_| anyhow!("invalid message signature"))?;
    }
    let inner = std::str::from_utf8(&raw[64..]).context("message is not UTF-8")?;
    decrypt_str(inner, key)
}

/// `Crypto.createEncryptor(stringKey)` (used for hrefs encrypted inside shared
/// folders with their `secondaryKey`)
pub fn decrypt_with_string_key(msg: &str, key_str: &str) -> Result<String> {
    let hash = sha512(&b64_decode(key_str)?);
    decrypt_str(msg, &key32(&hash[0..32]))
}

/// Login block: `[version(1)] [nonce(24)] [secretbox]`, plaintext is JSON
pub fn decrypt_block(data: &[u8], symmetric: &[u8]) -> Result<serde_json::Value> {
    if data.len() < 1 + 24 + 16 || symmetric.len() != 32 {
        bail!("invalid login block");
    }
    let nonce: [u8; 24] = data[1..25].try_into().unwrap();
    let plain = secretbox_open(&data[25..], &nonce, &key32(symmetric))
        .context("could not decrypt login block")?;
    Ok(serde_json::from_slice(&plain)?)
}

// ---------------------------------------------------------------------------
// Uploaded files: 2-byte BE metadata length, metadata box, then chunks of
// 128 KiB plaintext (+16 byte tag) each, the nonce being a 24-byte big-endian
// counter starting at 0 for the metadata.
// ---------------------------------------------------------------------------

pub const PLAIN_CHUNK: u64 = 128 * 1024;
pub const CIPHER_CHUNK: u64 = PLAIN_CHUNK + 16;

pub fn blob_nonce(counter: u64) -> [u8; 24] {
    let mut n = [0u8; 24];
    n[16..].copy_from_slice(&counter.to_be_bytes());
    n
}

/// Size of the decrypted content, given the encrypted blob size and the
/// length of its metadata box
pub fn blob_plain_size(total: u64, meta_len: u64) -> u64 {
    let body = total.saturating_sub(2 + meta_len);
    let chunks = body.div_ceil(CIPHER_CHUNK);
    body.saturating_sub(chunks * 16)
}

/// Decrypt chunk number `index` (0-based) of the file body
pub fn blob_decrypt_chunk(data: &[u8], index: u64, key: &[u8; 32]) -> Result<Vec<u8>> {
    secretbox_open(data, &blob_nonce(index + 1), key)
}

pub fn blob_decrypt_meta(data: &[u8], key: &[u8; 32]) -> Result<serde_json::Value> {
    let plain = secretbox_open(data, &blob_nonce(0), key)?;
    Ok(serde_json::from_slice(&plain)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_encryption_round_trip() {
        let (key_str, keys) = new_file_key().unwrap();
        assert_eq!(key_str.len(), 24);
        assert_eq!(keys.channel.len(), 48);
        let plain: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let parts = encrypt_file(&plain, r#"{"name":"a.bin"}"#, &keys.crypt_key).unwrap();
        assert_eq!(parts.len(), 1 + 3);
        let blob: Vec<u8> = parts.concat();
        let meta_len = u16::from_be_bytes([blob[0], blob[1]]) as u64;
        assert_eq!(blob_plain_size(blob.len() as u64, meta_len), plain.len() as u64);
        let start = 2 + meta_len as usize;
        let mut back = Vec::new();
        for (i, c) in blob[start..].chunks(CIPHER_CHUNK as usize).enumerate() {
            back.extend(blob_decrypt_chunk(c, i as u64, &keys.crypt_key).unwrap());
        }
        assert_eq!(back, plain);
        // An empty file is one empty box
        assert_eq!(encrypt_file(&[], "{}", &keys.crypt_key).unwrap()[1].len(), 16);
    }

    #[test]
    fn channel_message_round_trip() {
        let keys = edit_cryptor2("0123456789abcdefghijklmn", None).unwrap();
        let enc = encrypt_channel_message("[2,[[0,0,\"x\"],\"h\"],\"l\"]", &keys).unwrap();
        let vk = keys.validate_key.as_deref();
        assert_eq!(
            decrypt_channel_message(&enc, &keys.crypt_key, vk).unwrap(),
            "[2,[[0,0,\"x\"],\"h\"],\"l\"]"
        );
        let other = edit_cryptor2("nmlkjihgfedcba9876543210", None).unwrap();
        assert!(decrypt_channel_message(&enc, &keys.crypt_key, other.validate_key.as_deref()).is_err());
        assert!(checkpoint_prefix("[4,x]").starts_with("cp|") && checkpoint_prefix("[4,x]").len() == 3 + 12 + 1);
    }

    #[test]
    fn plain_size_math() {
        // one full chunk + 10 bytes, metadata of 50
        let total = 2 + 50 + CIPHER_CHUNK + 10 + 16;
        assert_eq!(blob_plain_size(total, 50), PLAIN_CHUNK + 10);
        assert_eq!(blob_plain_size(2 + 50, 50), 0);
    }

    #[test]
    fn nonce_counter() {
        assert_eq!(blob_nonce(0), [0u8; 24]);
        let n = blob_nonce(256);
        assert_eq!(&n[22..], &[1, 0]);
    }
}
