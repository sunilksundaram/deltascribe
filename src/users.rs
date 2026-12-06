use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::access::now_unix_secs;
use crate::error::{DeltascribeError, Result};

const MAGIC_HEADER: &[u8; 4] = b"DSU1";
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 32;
const KDF_ITERATIONS: u32 = 100_000;
const MASTER_KEY_ENV: &str = "DELTASCRIBE_AUTH_MASTER_KEY";

/// Coarse repository role assigned to a user.
///
/// - [`UserRole::None`]: Cannot access any file at all (read or edit).
/// - [`UserRole::Read`]: Can read files they have access to; cannot edit/upload.
/// - [`UserRole::Edit`]: Can read and edit/upload files (subject to file-level grants).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserRole {
    #[default]
    None,
    Read,
    Edit,
}

impl UserRole {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "" => Ok(Self::None),
            "read" | "reader" | "readonly" | "read_only" => Ok(Self::Read),
            "edit" | "editor" | "write" | "read_write" | "readwrite" => Ok(Self::Edit),
            other => Err(DeltascribeError::InvalidRevision(format!(
                "unknown user role '{other}'. Hint: use 'none', 'read', or 'edit'."
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Read => "read",
            Self::Edit => "edit",
        }
    }

    pub fn can_read(&self) -> bool {
        matches!(self, Self::Read | Self::Edit)
    }

    pub fn can_edit(&self) -> bool {
        matches!(self, Self::Edit)
    }
}

/// Internal persisted API key record (stored inside encrypted `users.enc`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ApiKeyRecord {
    pub key_id: String,
    pub label: String,
    pub key_prefix: String,
    /// Hex-encoded BLAKE3 derived digest of the plaintext API key.
    pub key_hash: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub revoked: bool,
}

/// Safe public view of an API key (never contains the secret or hash).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyInfo {
    pub key_id: String,
    pub label: String,
    pub key_prefix: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    pub revoked: bool,
}

impl From<&ApiKeyRecord> for ApiKeyInfo {
    fn from(r: &ApiKeyRecord) -> Self {
        Self {
            key_id: r.key_id.clone(),
            label: r.label.clone(),
            key_prefix: r.key_prefix.clone(),
            created_at: r.created_at,
            expires_at: r.expires_at,
            revoked: r.revoked,
        }
    }
}

/// Returned once when a new API key is created (includes the plaintext `api_key`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedApiKey {
    pub key_id: String,
    pub user_id: String,
    pub label: String,
    /// Plaintext API key (format `ds_live_<64 hex chars>`). Store securely; shown only once.
    pub api_key: String,
    pub key_prefix: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

/// Internal persisted user record (stored inside encrypted `users.enc`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UserRecord {
    pub user_id: String,
    pub username: String,
    pub password_hash: String,
    pub role: UserRole,
    #[serde(default)]
    pub is_admin: bool,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub api_keys: Vec<ApiKeyRecord>,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Safe public view of a user (omits password hash and API key hashes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInfo {
    pub user_id: String,
    pub username: String,
    pub role: UserRole,
    pub is_admin: bool,
    pub disabled: bool,
    pub api_keys: Vec<ApiKeyInfo>,
    pub created_at: u64,
    pub updated_at: u64,
}

impl From<&UserRecord> for UserInfo {
    fn from(u: &UserRecord) -> Self {
        Self {
            user_id: u.user_id.clone(),
            username: u.username.clone(),
            role: u.role,
            is_admin: u.is_admin,
            disabled: u.disabled,
            api_keys: u.api_keys.iter().map(ApiKeyInfo::from).collect(),
            created_at: u.created_at,
            updated_at: u.updated_at,
        }
    }
}

/// Encrypted user registry persisted at `.deltascribe/users.enc`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct UserRegistry {
    #[serde(default)]
    pub users: BTreeMap<String, UserRecord>,
}

impl UserRegistry {
    pub(crate) fn load(meta_dir: &Path, explicit_key: Option<&[u8; 32]>) -> Result<Self> {
        let enc_path = meta_dir.join("users.enc");
        if !enc_path.is_file() {
            return Ok(Self::default());
        }
        let key = resolve_master_key(meta_dir, explicit_key, false)?;
        let blob = fs::read(&enc_path)?;
        let plaintext = decrypt_authenticated(&key, &blob)?;
        Ok(serde_json::from_slice(&plaintext)?)
    }

    pub(crate) fn save(&self, meta_dir: &Path, explicit_key: Option<&[u8; 32]>) -> Result<()> {
        let key = resolve_master_key(meta_dir, explicit_key, true)?;
        let plaintext = serde_json::to_vec(self)?;
        let blob = encrypt_authenticated(&key, &plaintext)?;
        let path = meta_dir.join("users.enc");
        let tmp = meta_dir.join(format!(".users.enc.{}.tmp", std::process::id()));
        fs::write(&tmp, blob)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.users.is_empty()
    }
}

/// Derive a 32-byte master key from an arbitrary secret string or 64-char hex string.
pub fn derive_master_key(secret: &str) -> [u8; 32] {
    let trimmed = secret.trim();
    if trimmed.len() == 64
        && let Ok(bytes) = hex_decode(trimmed)
        && bytes.len() == 32
    {
        let mut out = [0u8; 32];
        out.copy_from_slice(&bytes);
        return out;
    }
    blake3::derive_key("deltascribe-master-key-v1", trimmed.as_bytes())
}

fn resolve_master_key(
    meta_dir: &Path,
    explicit_key: Option<&[u8; 32]>,
    create_if_missing: bool,
) -> Result<[u8; 32]> {
    if let Some(k) = explicit_key {
        return Ok(*k);
    }
    if let Ok(env_val) = std::env::var(MASTER_KEY_ENV)
        && !env_val.trim().is_empty()
    {
        return Ok(derive_master_key(&env_val));
    }

    let key_path = meta_dir.join("auth.key");
    if key_path.is_file() {
        let raw = fs::read_to_string(&key_path)?;
        return Ok(derive_master_key(&raw));
    }

    if !create_if_missing {
        return Err(DeltascribeError::AccessDenied {
            user: "system".into(),
            path: "users.enc".into(),
            reason: format!(
                "encrypted user store exists but no master key was found. Hint: set {MASTER_KEY_ENV} or call with_auth_master_key(...)."
            ),
        });
    }

    let mut key = [0u8; 32];
    random_bytes(&mut key)?;
    let hex = hex_encode(&key);
    fs::write(&key_path, format!("{hex}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

/// Authenticated encryption (Encrypt-then-MAC using BLAKE3 XOF stream cipher + keyed BLAKE3 MAC).
fn encrypt_authenticated(master_key: &[u8; 32], plaintext: &[u8]) -> Result<Vec<u8>> {
    let k_enc = blake3::derive_key("deltascribe-userstore-enc-v1", master_key);
    let k_mac = blake3::derive_key("deltascribe-userstore-mac-v1", master_key);

    let mut nonce = [0u8; NONCE_LEN];
    random_bytes(&mut nonce)?;

    let mut keystream = vec![0u8; plaintext.len()];
    let mut xof = blake3::Hasher::new_keyed(&k_enc);
    xof.update(&nonce);
    xof.finalize_xof().fill(&mut keystream);

    let mut ciphertext = Vec::with_capacity(plaintext.len());
    for (p, k) in plaintext.iter().zip(keystream.iter()) {
        ciphertext.push(p ^ k);
    }

    let mut mac = blake3::Hasher::new_keyed(&k_mac);
    mac.update(MAGIC_HEADER);
    mac.update(&nonce);
    mac.update(&ciphertext);
    let tag = mac.finalize();

    let mut out = Vec::with_capacity(MAGIC_HEADER.len() + NONCE_LEN + ciphertext.len() + TAG_LEN);
    out.extend_from_slice(MAGIC_HEADER);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    out.extend_from_slice(tag.as_bytes());
    Ok(out)
}

/// Verify MAC in constant time and decrypt `.deltascribe/users.enc`.
fn decrypt_authenticated(master_key: &[u8; 32], blob: &[u8]) -> Result<Vec<u8>> {
    let min_len = MAGIC_HEADER.len() + NONCE_LEN + TAG_LEN;
    if blob.len() < min_len || &blob[..4] != MAGIC_HEADER {
        return Err(DeltascribeError::Delta(
            "corrupted or invalid encrypted user store header".into(),
        ));
    }

    let nonce = &blob[4..4 + NONCE_LEN];
    let ciphertext = &blob[4 + NONCE_LEN..blob.len() - TAG_LEN];
    let stored_tag = &blob[blob.len() - TAG_LEN..];

    let k_enc = blake3::derive_key("deltascribe-userstore-enc-v1", master_key);
    let k_mac = blake3::derive_key("deltascribe-userstore-mac-v1", master_key);

    let mut mac = blake3::Hasher::new_keyed(&k_mac);
    mac.update(MAGIC_HEADER);
    mac.update(nonce);
    mac.update(ciphertext);
    let expected_tag = mac.finalize();

    if !ct_eq(stored_tag, expected_tag.as_bytes()) {
        return Err(DeltascribeError::AccessDenied {
            user: "system".into(),
            path: "users.enc".into(),
            reason: "failed to decrypt user store (wrong master key or tampered file). Hint: verify DELTASCRIBE_AUTH_MASTER_KEY matches the key used to encrypt the store.".into(),
        });
    }

    let mut keystream = vec![0u8; ciphertext.len()];
    let mut xof = blake3::Hasher::new_keyed(&k_enc);
    xof.update(nonce);
    xof.finalize_xof().fill(&mut keystream);

    let mut plaintext = Vec::with_capacity(ciphertext.len());
    for (c, k) in ciphertext.iter().zip(keystream.iter()) {
        plaintext.push(c ^ k);
    }
    Ok(plaintext)
}

/// Salted, iterated BLAKE3 password hash (`ds-b3kdf-v1$<iters>$<salt_hex>$<hash_hex>`).
pub(crate) fn hash_password(password: &str) -> Result<String> {
    let mut salt = [0u8; 16];
    random_bytes(&mut salt)?;
    let digest = stretch_password(password.as_bytes(), &salt, KDF_ITERATIONS);
    Ok(format!(
        "ds-b3kdf-v1${KDF_ITERATIONS}${}${}",
        hex_encode(&salt),
        hex_encode(&digest)
    ))
}

/// Constant-time password verification against a stored `ds-b3kdf-v1` hash.
pub(crate) fn verify_password_hash(password: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 4 || parts[0] != "ds-b3kdf-v1" {
        return false;
    }
    let Ok(iters) = parts[1].parse::<u32>() else {
        return false;
    };
    let (Ok(salt), Ok(expected)) = (hex_decode(parts[2]), hex_decode(parts[3])) else {
        return false;
    };
    if expected.len() != 32 {
        return false;
    }
    let actual = stretch_password(password.as_bytes(), &salt, iters);
    ct_eq(&actual, &expected)
}

fn stretch_password(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let salt_key = blake3::derive_key("deltascribe-pw-salt-v1", salt);
    let mut state = *blake3::keyed_hash(&salt_key, password).as_bytes();
    for _ in 1..iterations.max(1) {
        state = *blake3::keyed_hash(&salt_key, &state).as_bytes();
    }
    state
}

/// Generate a new random API key (`ds_live_<64 hex chars>`) with optional TTL in seconds.
pub(crate) fn generate_api_key(
    user_id: &str,
    label: &str,
    ttl_secs: Option<u64>,
) -> Result<(CreatedApiKey, ApiKeyRecord)> {
    let mut id_bytes = [0u8; 8];
    let mut secret_bytes = [0u8; 32];
    random_bytes(&mut id_bytes)?;
    random_bytes(&mut secret_bytes)?;

    let key_id = format!("dsk_{}", hex_encode(&id_bytes));
    let api_key = format!("ds_live_{}", hex_encode(&secret_bytes));
    let key_prefix = api_key[..16].to_string();
    let key_hash = hash_api_key(&api_key);
    let created_at = now_unix_secs();
    let expires_at = ttl_secs.map(|ttl| created_at.saturating_add(ttl));

    let created = CreatedApiKey {
        key_id: key_id.clone(),
        user_id: user_id.to_string(),
        label: label.to_string(),
        api_key,
        key_prefix: key_prefix.clone(),
        created_at,
        expires_at,
    };
    let record = ApiKeyRecord {
        key_id,
        label: label.to_string(),
        key_prefix,
        key_hash,
        created_at,
        expires_at,
        revoked: false,
    };
    Ok((created, record))
}

pub(crate) fn hash_api_key(api_key: &str) -> String {
    let digest = blake3::derive_key("deltascribe-apikey-v1", api_key.trim().as_bytes());
    hex_encode(&digest)
}

pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn random_bytes(buf: &mut [u8]) -> Result<()> {
    getrandom::fill(buf).map_err(|e| DeltascribeError::Delta(format!("CSPRNG error: {e}")))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn hex_decode(s: &str) -> std::result::Result<Vec<u8>, ()> {
    if !s.len().is_multiple_of(2) {
        return Err(());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = from_hex_digit(bytes[i])?;
        let lo = from_hex_digit(bytes[i + 1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn from_hex_digit(b: u8) -> std::result::Result<u8, ()> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(()),
    }
}
