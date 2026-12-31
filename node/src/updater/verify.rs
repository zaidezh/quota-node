use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::signature::{UnparsedPublicKey, ED25519};
use std::collections::BTreeMap;

pub const OFFICIAL_RELEASE_PUBKEYS_B64: &[&str] = &["Teq8NYIfy9w9Q7RxEQT6cFpjLhxq8pXQXWrbTxpSQVk="];
pub const MAX: u64 = 128 * 1024 * 1024;
pub const MANIFEST: &str = "quota-node-release.json";
pub const SIG: &str = "quota-node-release.json.sig";
pub const KEY_ERROR: &str = "release_public_key_not_configured";
pub fn key(s: &str) -> Result<[u8; 32]> {
    STANDARD
        .decode(s.trim())
        .ok()
        .and_then(|v| v.try_into().ok())
        .ok_or(KEY_ERROR.into())
}
// Validate every pin before trying any signature, including pins after a match.
pub fn decode_keys(entries: &[&str]) -> Result<Vec<[u8; 32]>> {
    if entries.is_empty() {
        return Err(KEY_ERROR.into());
    }
    entries.iter().map(|entry| key(entry)).collect()
}

pub fn pubkey_configured() -> bool {
    decode_keys(OFFICIAL_RELEASE_PUBKEYS_B64).is_ok()
}

pub fn message(raw: &[u8]) -> Vec<u8> {
    [b"quota-node-release-v1\n".as_slice(), raw].concat()
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    pub schema_version: u32,
    pub version: String,
    pub channel: UpdateChannel,
    pub published_at: String,
    pub notes: String,
    pub min_updater_version: Option<String>,
    pub assets: BTreeMap<String, ReleaseAsset>,
}
#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ReleaseAsset {
    pub filename: String,
    pub sha256: String,
    pub size: u64,
    pub files: BTreeMap<String, ReleaseFileDigest>,
}
#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseFileDigest {
    pub sha256: String,
    pub size: u64,
}

pub type Version = (u64, u64, u64, u8, u64);
pub fn version(s: &str) -> Result<Version> {
    fn number(s: &str) -> Result<u64> {
        if (s.len() > 1 && s.starts_with('0')) || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err("invalid_version".into());
        }
        s.parse().map_err(|_| "invalid_version".into())
    }
    let (core, rank, n) = match s.split_once('-') {
        None => (s, 3, 0),
        Some((core, pre)) => {
            let (label, n) = pre.split_once('.').ok_or("invalid_version")?;
            (
                core,
                match label {
                    "alpha" => 0,
                    "beta" => 1,
                    "rc" => 2,
                    _ => return Err("invalid_version".into()),
                },
                number(n)?,
            )
        }
    };
    let mut parts = core.split('.');
    let mut next = || number(parts.next().unwrap_or_default());
    let result = (next()?, next()?, next()?, rank, n);
    if parts.next().is_some() {
        return Err("invalid_version".into());
    }
    Ok(result)
}
pub fn allowed_file(name: &str) -> bool {
    matches!(
        name,
        "quota-node.exe" | "quota-gpui.exe" | "quota-node" | "quota-gpui"
    )
}
pub fn basename(name: &str) -> bool {
    name.len() <= 180
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
fn valid_digest(size: u64, hash: &str) -> bool {
    (1..=MAX).contains(&size)
        && hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
pub fn verify_manifest_bytes(
    raw: &[u8],
    sig: &[u8],
    pubkey_bytes: &[u8],
) -> Result<ReleaseManifest> {
    let public = pubkey_bytes.try_into().map_err(|_| KEY_ERROR)?;
    verify_with_keys(raw, sig, &[public])
}

pub fn verify_with_keys(raw: &[u8], sig: &[u8], keys: &[[u8; 32]]) -> Result<ReleaseManifest> {
    if keys.is_empty() {
        return Err(KEY_ERROR.into());
    }
    if raw.len() > 256 * 1024 || sig.len() > 4096 {
        return Err("metadata_too_large".into());
    }
    let signature = STANDARD
        .decode(sig.trim_ascii())
        .map_err(|_| "invalid_release_signature")?;
    let payload = message(raw);
    if !keys.iter().any(|public| {
        UnparsedPublicKey::new(&ED25519, public)
            .verify(&payload, &signature)
            .is_ok()
    }) {
        return Err("invalid_release_signature".into());
    }
    let m: ReleaseManifest = serde_json::from_slice(raw)?;
    let v = version(&m.version)?;
    chrono::DateTime::parse_from_rfc3339(&m.published_at)?;
    if let Some(min) = &m.min_updater_version {
        version(min)?;
    }
    if m.schema_version != 1
        || m.notes.len() > 32768
        || m.assets.is_empty()
        || (m.channel == UpdateChannel::Stable && v.3 != 3)
    {
        return Err("invalid_manifest".into());
    }
    for (target, a) in &m.assets {
        let windows = target.starts_with("windows-");
        if !basename(target)
            || !basename(&a.filename)
            || !a.filename.ends_with(".tar.zst")
            || !valid_digest(a.size, &a.sha256)
            || !a.files.contains_key(if windows {
                "quota-node.exe"
            } else {
                "quota-node"
            })
            || a.files.iter().any(|(name, f)| {
                !allowed_file(name)
                    || windows != name.ends_with(".exe")
                    || !valid_digest(f.size, &f.sha256)
            })
        {
            return Err("invalid_release_asset".into());
        }
    }
    Ok(m)
}
pub fn eligibility(m: &ReleaseManifest, current: &str, c: &UpdaterConfig) -> Result<&'static str> {
    if c.channel == UpdateChannel::Stable && m.channel == UpdateChannel::Beta {
        return Err("channel_mismatch".into());
    }
    let now = version(current)?;
    if version(&m.version)? <= now || c.skipped_version.as_ref() == Some(&m.version) {
        return Ok("up_to_date");
    }
    if let Some(min) = &m.min_updater_version {
        if now < version(min)? {
            return Ok("manual_upgrade_required");
        }
    }
    Ok("available")
}
