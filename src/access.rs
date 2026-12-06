use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{DeltascribeError, Result};
use crate::hash::ObjectId;

/// Permission level a user holds on a canonical file in the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessLevel {
    /// Original uploader / owner. Can read latest, push updates, and manage other users' access.
    Owner,
    /// Read-only access pinned to a specific commit (auto-granted on duplicate upload via
    /// BLAKE3 proof-of-possession). Does not receive future updates until upgraded by the owner.
    Pinned,
    /// Read-only access that automatically receives all future updates/upgrades (`HEAD`).
    FollowUpdates,
    /// Read latest updates AND push new updates/upgrades to the shared canonical file.
    ReadWrite,
}

impl AccessLevel {
    /// Parse a level from a string (`"owner"`, `"pinned"`, `"follow_updates"`, `"read_write"`).
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "owner" => Ok(Self::Owner),
            "pinned" => Ok(Self::Pinned),
            "follow_updates" | "follow" | "read" | "read_updates" => Ok(Self::FollowUpdates),
            "read_write" | "readwrite" | "write" | "contributor" => Ok(Self::ReadWrite),
            other => Err(DeltascribeError::InvalidRevision(format!(
                "unknown access level '{other}'. Hint: use 'owner', 'pinned', 'follow_updates', or 'read_write'."
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Pinned => "pinned",
            Self::FollowUpdates => "follow_updates",
            Self::ReadWrite => "read_write",
        }
    }

    pub fn can_follow_updates(&self) -> bool {
        matches!(self, Self::Owner | Self::FollowUpdates | Self::ReadWrite)
    }

    pub fn can_write(&self) -> bool {
        matches!(self, Self::Owner | Self::ReadWrite)
    }

    pub fn can_manage_access(&self) -> bool {
        matches!(self, Self::Owner)
    }
}

/// A persisted access grant linking a user to a canonical repository file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileGrant {
    pub canonical_path: String,
    pub user: String,
    pub level: AccessLevel,
    /// For `Pinned` grants, the exact commit ID the user is pinned to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_commit_id: Option<ObjectId>,
    pub granted_by: String,
    pub granted_at: u64,
}

/// Outcome of a deduplicated upload check or upload operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadDedupStatus {
    /// A file with the exact same BLAKE3 fingerprint already existed; the upload was skipped
    /// and the user was auto-granted `Pinned` access to the existing canonical file.
    DuplicateLinked,
    /// A file with the exact same BLAKE3 fingerprint already existed and the user already had
    /// access to it; the upload was skipped.
    AlreadyHasAccess,
    /// No existing file matches this BLAKE3 fingerprint; client may upload the bytes once.
    NewFileRequired,
    /// New file was uploaded and committed; the user is now recorded as its `Owner`.
    UploadedNew,
    /// Existing canonical file was updated by an authorized user (`Owner` or `ReadWrite`).
    UpdatedExisting,
}

/// Result returned by pre-flight fingerprint checks and deduplicated user uploads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadCheckResult {
    pub status: UploadDedupStatus,
    /// `true` when the file was NOT uploaded/stored again because it already existed.
    pub skipped_upload: bool,
    pub file_hash: ObjectId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_id: Option<ObjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<FileGrant>,
    pub message: String,
}

/// Summary of a file accessible to a specific user (returned by `list_user_files`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserFileEntry {
    pub canonical_path: String,
    pub owner: String,
    pub level: AccessLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_commit_id: Option<ObjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_commit_id: Option<ObjectId>,
    /// `true` when the canonical file has newer commits than the user's pinned version.
    pub update_available: bool,
    pub can_read_latest: bool,
    pub can_write: bool,
}

/// Persisted access registry stored at `.deltascribe/access.json`.
///
/// Maps `canonical_path -> (user -> FileGrant)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct AccessRegistry {
    #[serde(default)]
    pub files: BTreeMap<String, BTreeMap<String, FileGrant>>,
}

impl AccessRegistry {
    pub(crate) fn load(meta_dir: &Path) -> Result<Self> {
        let path = meta_dir.join("access.json");
        if !path.is_file() {
            return Ok(Self::default());
        }
        let bytes = fs::read(path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub(crate) fn save(&self, meta_dir: &Path) -> Result<()> {
        let path = meta_dir.join("access.json");
        let tmp = meta_dir.join(format!(".access.json.{}.tmp", std::process::id()));
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub(crate) fn get(&self, canonical_path: &str, user: &str) -> Option<&FileGrant> {
        self.files.get(canonical_path)?.get(user)
    }

    pub(crate) fn upsert(&mut self, grant: FileGrant) {
        self.files
            .entry(grant.canonical_path.clone())
            .or_default()
            .insert(grant.user.clone(), grant);
    }

    pub(crate) fn remove(&mut self, canonical_path: &str, user: &str) -> Option<FileGrant> {
        let users = self.files.get_mut(canonical_path)?;
        let removed = users.remove(user);
        if users.is_empty() {
            self.files.remove(canonical_path);
        }
        removed
    }

    pub(crate) fn owners_of(&self, canonical_path: &str) -> Vec<String> {
        self.files
            .get(canonical_path)
            .map(|m| {
                m.values()
                    .filter(|g| g.level == AccessLevel::Owner)
                    .map(|g| g.user.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn grants_for_file(&self, canonical_path: &str) -> Vec<FileGrant> {
        self.files
            .get(canonical_path)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }
}

pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
