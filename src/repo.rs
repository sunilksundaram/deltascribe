use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::access::{
    now_unix_secs, AccessLevel, AccessRegistry, FileGrant, UploadCheckResult, UploadDedupStatus,
    UserFileEntry,
};
use crate::codec::CodecRegistry;
use crate::db::{ChangeQuery, FileQuery, IndexedChange, IndexedFileVersion, MetadataStore};
use crate::diff::{ChangeKind, CommitChangeLog, DocumentDiff, FileDiff, FileHistoryEntry};
use crate::diff_render::{
    render_document_diff_html, render_document_diff_json, render_document_diff_markdown,
    render_document_diff_text, render_revisions_diff_html, render_revisions_diff_json,
    render_revisions_diff_markdown, render_revisions_diff_text, DiffRenderFormat,
};
use crate::error::{DeltascribeError, Result};
use crate::hash::ObjectId;
use crate::ingest::{
    collect_directory_items, run_parallel_ingest, FileTag, FileTagTarget, FileVersionAlternative,
    FileVersionsView, IngestItem, IngestOptions, IngestProgress, IngestReport,
};
use crate::model::{
    Commit, DocumentFormat, DocumentSnapshot, RepoStats, SegmentEncoding, Tree, TreeEntry,
};
use crate::store::{BlobBackend, GcReport, ObjectStore};
use crate::users::{
    ct_eq, derive_master_key, generate_api_key, hash_api_key, hash_password, verify_password_hash,
    CreatedApiKey, UserInfo, UserRecord, UserRegistry, UserRole,
};

const REPO_DIR_NAME: &str = ".deltascribe";

/// Strategy used when both branches modify the same document differently during [`Repository::merge`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStrategy {
    /// Abort without modifying the workspace or creating a commit if any conflict exists.
    #[default]
    AbortOnConflict,
    /// Keep the current branch's (`HEAD`) version on conflict.
    Ours,
    /// Take the incoming branch's version on conflict.
    Theirs,
}

/// Details of a single conflicting file during a 3-way merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConflict {
    pub path: String,
    pub reason: String,
}

/// Result returned by [`Repository::merge`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MergeOutcome {
    /// Target revision is already an ancestor of `HEAD`.
    AlreadyUpToDate { commit_id: ObjectId },
    /// `HEAD` was an ancestor of target; fast-forwarded directly without a merge commit.
    FastForward { commit_id: ObjectId },
    /// Created a new 2-parent merge commit cleanly (or resolved conflicts per strategy).
    Merged {
        commit_id: ObjectId,
        conflicts_resolved: usize,
    },
    /// Merge aborted because conflicts were found under [`MergeStrategy::AbortOnConflict`].
    Conflicts { conflicts: Vec<MergeConflict> },
}

/// Options controlling repository garbage collection & packfile compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GcOptions {
    /// When `true` (default), compact all reachable objects into an indexed packfile
    /// (`.deltascribe/objects/pack/pack-<hash>.dspk` + `.idx`) and remove loose files.
    pub pack: bool,
}

impl Default for GcOptions {
    fn default() -> Self {
        Self { pack: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RepoConfig {
    version: u32,
    hash_algorithm: String,
    default_branch: String,
}

/// Summary of working tree & staging area changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoStatus {
    /// Files staged to be added/modified/removed compared to HEAD.
    pub staged: Vec<(String, ChangeKind)>,
    /// Tracked files modified in the working directory since staging.
    pub modified_in_workdir: Vec<String>,
    /// Tracked files deleted in the working directory.
    pub deleted_in_workdir: Vec<String>,
}

/// A Git-like, format-aware, bit-exact document versioning repository.
pub struct Repository {
    workdir: PathBuf,
    meta_dir: PathBuf,
    store: ObjectStore,
    registry: CodecRegistry,
    metadata: Arc<dyn MetadataStore>,
    auth_master_key: Option<[u8; 32]>,
}

fn default_metadata_store(meta_dir: &Path) -> Result<Arc<dyn MetadataStore>> {
    #[cfg(feature = "sqlite")]
    {
        Ok(Arc::new(crate::db::SqliteStore::open(
            meta_dir.join("metadata.db"),
        )?))
    }
    #[cfg(not(feature = "sqlite"))]
    {
        let _ = meta_dir;
        Ok(Arc::new(crate::db::NoopMetadataStore))
    }
}

impl Repository {
    /// Initialize a new `deltascribe` repository at `workdir` (creating `.deltascribe/`).
    ///
    /// Automatically initializes the default SQLite3 metadata index at `.deltascribe/metadata.db`
    /// (when the `sqlite` feature is enabled). Use [`Repository::with_metadata_store`] to switch
    /// to PostgreSQL or any custom [`MetadataStore`] backend.
    pub fn init(workdir: impl AsRef<Path>) -> Result<Self> {
        let workdir = workdir.as_ref().to_path_buf();
        let meta_dir = workdir.join(REPO_DIR_NAME);
        if meta_dir.exists() {
            return Err(DeltascribeError::RepoAlreadyExists(meta_dir));
        }

        fs::create_dir_all(meta_dir.join("refs").join("heads"))?;
        fs::create_dir_all(meta_dir.join("refs").join("tags"))?;

        let store = ObjectStore::new(meta_dir.join("objects"));
        store.init()?;

        let config = RepoConfig {
            version: 1,
            hash_algorithm: "blake3".into(),
            default_branch: "main".into(),
        };
        fs::write(
            meta_dir.join("config.json"),
            serde_json::to_vec_pretty(&config)?,
        )?;
        fs::write(meta_dir.join("HEAD"), "ref: refs/heads/main\n")?;
        fs::write(
            meta_dir.join("index.json"),
            serde_json::to_vec_pretty(&Tree::default())?,
        )?;

        let metadata = default_metadata_store(&meta_dir)?;

        Ok(Self {
            workdir,
            meta_dir,
            store,
            registry: CodecRegistry::with_builtins(),
            metadata,
            auth_master_key: None,
        })
    }

    /// Open an existing `deltascribe` repository at `workdir`.
    pub fn open(workdir: impl AsRef<Path>) -> Result<Self> {
        let workdir = workdir.as_ref().to_path_buf();
        let meta_dir = workdir.join(REPO_DIR_NAME);
        if !meta_dir.is_dir() {
            return Err(DeltascribeError::RepoNotFound(meta_dir));
        }
        let store = ObjectStore::new(meta_dir.join("objects"));
        let metadata = default_metadata_store(&meta_dir)?;
        Ok(Self {
            workdir,
            meta_dir,
            store,
            registry: CodecRegistry::with_builtins(),
            metadata,
            auth_master_key: None,
        })
    }

    /// Configure an explicit master encryption key (passphrase or 64-char hex) for the
    /// encrypted user store (`.deltascribe/users.enc`).
    pub fn with_auth_master_key(mut self, secret: &str) -> Self {
        self.auth_master_key = Some(derive_master_key(secret));
        self
    }

    /// Set or replace the master encryption key for `.deltascribe/users.enc` in place.
    pub fn set_auth_master_key(&mut self, secret: &str) {
        self.auth_master_key = Some(derive_master_key(secret));
    }

    /// Attach a custom [`MetadataStore`] backend (e.g. `SqliteStore`, `PostgresStore`,
    /// `NoopMetadataStore`, or a user-implemented database backend).
    pub fn with_metadata_store(mut self, store: Arc<dyn MetadataStore>) -> Result<Self> {
        store.init_schema()?;
        self.metadata = store;
        Ok(self)
    }

    /// Replace the active [`MetadataStore`] backend on an open repository.
    pub fn set_metadata_store(&mut self, store: Arc<dyn MetadataStore>) -> Result<()> {
        store.init_schema()?;
        self.metadata = store;
        Ok(())
    }

    /// Return the name of the active metadata database backend (e.g. `"sqlite3"`, `"postgres"`).
    pub fn metadata_backend_name(&self) -> &str {
        self.metadata.backend_name()
    }

    /// Replace the binary blob store with a custom [`BlobBackend`] (e.g. S3, GCS,
    /// Azure Blob, or [`crate::MemoryBlobBackend`]).
    pub fn with_blob_backend(mut self, backend: Arc<dyn BlobBackend>) -> Self {
        self.store = ObjectStore::with_backend(backend);
        self
    }

    /// Return the name of the active binary blob storage backend (`"filesystem"` or custom).
    pub fn blob_backend_name(&self) -> &str {
        self.store.backend_name()
    }

    /// Query indexed semantic changes across the repository using the attached database.
    pub fn query_changes(&self, filter: &ChangeQuery) -> Result<Vec<IndexedChange>> {
        self.metadata.query_changes(filter)
    }

    /// Find the **earliest** commit where a particular change first happened
    /// (matching `summary`, `location`, diff `hunks`, `section`, `page`, `category`, etc.).
    pub fn find_first_occurrence(&self, filter: &ChangeQuery) -> Result<Option<IndexedChange>> {
        let mut q = filter.clone();
        q.ascending = true;
        q.limit = Some(1);
        Ok(self.metadata.query_changes(&q)?.into_iter().next())
    }

    /// Search indexed document versions across history by filename/path, format,
    /// BLAKE3 fingerprint, author, or timestamp window.
    pub fn search_files(&self, filter: &FileQuery) -> Result<Vec<IndexedFileVersion>> {
        self.metadata.query_files(filter)
    }

    /// Find every commit and path where a file with the given BLAKE3 fingerprint
    /// (full 64-char hex or prefix) ever appeared, ordered oldest-first (so index 0 is
    /// when that exact file version was first introduced).
    pub fn find_by_fingerprint(&self, file_hash_hex: &str) -> Result<Vec<IndexedFileVersion>> {
        self.metadata.query_files(&FileQuery {
            file_hash: Some(file_hash_hex.to_string()),
            ascending: true,
            ..Default::default()
        })
    }

    /// Compute the BLAKE3 fingerprint of raw bytes (for use with [`Repository::find_by_fingerprint`]).
    pub fn fingerprint_bytes(data: &[u8]) -> ObjectId {
        ObjectId::from_bytes(data)
    }

    /// Compute the BLAKE3 fingerprint of any file on disk (streaming — constant memory even for multi-GB files).
    pub fn fingerprint_file(path: impl AsRef<Path>) -> Result<ObjectId> {
        let p = path.as_ref();
        if !p.is_file() {
            return Err(DeltascribeError::FileNotFound {
                path: p.to_path_buf(),
                hint: "verify the file path exists and points to a regular file (not a directory)."
                    .into(),
            });
        }
        let mut file = fs::File::open(p)?;
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(&mut file)?;
        Ok(ObjectId::from_raw(*hasher.finalize().as_bytes()))
    }

    /// Walk all reachable commits, branches, and tags and sync them into the active
    /// [`MetadataStore`] (useful after attaching a fresh PostgreSQL or custom database).
    /// Returns the number of commits indexed.
    pub fn reindex_metadata(&self) -> Result<usize> {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();

        if let Some(h) = self.head_commit_id()? {
            queue.push_back(h);
        }
        for b in self.list_branches()? {
            if let Ok(id) = self.resolve_rev(&b) {
                self.metadata.upsert_ref(&format!("refs/heads/{b}"), id)?;
                queue.push_back(id);
            }
        }
        for t in self.list_tags()? {
            if let Ok(id) = self.resolve_rev(&t) {
                self.metadata.upsert_ref(&format!("refs/tags/{t}"), id)?;
                queue.push_back(id);
            }
        }

        let mut indexed = 0usize;
        while let Some(cid) = queue.pop_front() {
            if !visited.insert(cid) {
                continue;
            }
            let commit = self.get_commit(cid)?;
            let tree = self.get_tree(commit.tree_id)?;
            let changelog = self.changelog(&cid.to_hex())?;
            self.metadata.record_commit(cid, &commit, &tree, &changelog)?;
            indexed += 1;
            for &p in &commit.parents {
                queue.push_back(p);
            }
        }
        Ok(indexed)
    }

    /// Replace the codec registry (e.g. to register custom codecs for images, 3D, 2D, etc.).
    pub fn with_registry(mut self, registry: CodecRegistry) -> Self {
        self.registry = registry;
        self
    }

    /// Borrow the active [`CodecRegistry`].
    pub fn registry(&self) -> &CodecRegistry {
        &self.registry
    }

    /// Mutably borrow the active [`CodecRegistry`] to register additional codecs.
    pub fn registry_mut(&mut self) -> &mut CodecRegistry {
        &mut self.registry
    }

    /// Return the repository working directory root.
    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// Return the underlying [`ObjectStore`].
    pub fn store(&self) -> &ObjectStore {
        &self.store
    }

    /// Stage a file from the working directory (relative to `workdir` or absolute inside `workdir`).
    pub fn stage_file(&self, path: impl AsRef<Path>) -> Result<TreeEntry> {
        let (repo_path, abs_path) = self.normalize_path(path.as_ref())?;
        if !abs_path.is_file() {
            return Err(DeltascribeError::FileNotFound {
                path: abs_path,
                hint: format!(
                    "paths passed to stage_file/commit_file are resolved relative to the repository root ('{}'). Place the file inside the repository, or use stage_bytes(repo_path, bytes) / ingest_directory(external_dir) for files outside the repository.",
                    self.workdir.display()
                ),
            });
        }
        let data = fs::read(&abs_path)?;
        self.stage_bytes(&repo_path, &data)
    }

    /// Stage in-memory bytes under a normalized repository path (e.g. `"docs/spec.docx"`).
    ///
    /// Automatically detects the document format, uses the previous version's snapshot
    /// for delta compression, and updates the staging index.
    pub fn stage_bytes(&self, repo_path: &str, data: &[u8]) -> Result<TreeEntry> {
        let norm_path = normalize_repo_path(repo_path);
        let file_hash = ObjectId::from_bytes(data);

        let mut index = self.load_index()?;
        // Fast path: if already staged with identical hash, skip re-decomposition.
        if let Some(existing) = index.entries.get(&norm_path)
            && existing.file_hash == file_hash {
                return Ok(existing.clone());
            }

        // Look up previous snapshot (from index or HEAD) to provide delta hints.
        let prev_snapshot = self.find_previous_snapshot(&norm_path, &index)?;

        let format = self
            .registry
            .detect_format(Path::new(&norm_path), &data[..data.len().min(64)]);
        let codec = self.registry.codec_for(&format);
        let snapshot = codec.decompose(format.clone(), data, &self.store, prev_snapshot.as_ref())?;
        let snapshot_id = self.store.put_json(&snapshot)?;

        let entry = TreeEntry {
            path: norm_path.clone(),
            snapshot_id,
            file_hash,
            file_size: data.len() as u64,
            format,
        };
        index.entries.insert(norm_path, entry.clone());
        self.save_index(&index)?;
        Ok(entry)
    }

    /// Remove a tracked file from the staging index (next commit will drop it).
    pub fn remove_file(&self, repo_path: &str) -> Result<()> {
        let norm_path = normalize_repo_path(repo_path);
        let mut index = self.load_index()?;
        index.entries.remove(&norm_path);
        self.save_index(&index)?;
        Ok(())
    }

    /// Create a new commit from the currently staged index.
    pub fn commit(
        &self,
        author: impl Into<String>,
        message: impl Into<String>,
    ) -> Result<ObjectId> {
        let _lock = self.acquire_repo_lock()?;
        let index = self.load_index()?;
        self.commit_tree_unlocked(&index, author, message)
    }

    fn commit_tree_unlocked(
        &self,
        tree: &Tree,
        author: impl Into<String>,
        message: impl Into<String>,
    ) -> Result<ObjectId> {
        let tree_id = self.store.put_json(tree)?;

        let head_commit_id = self.head_commit_id()?;
        let parent_tree = if let Some(parent_id) = head_commit_id {
            let parent = self.get_commit(parent_id)?;
            if parent.tree_id == tree_id {
                return Err(DeltascribeError::NothingToCommit);
            }
            Some(self.get_tree(parent.tree_id)?)
        } else {
            if tree.entries.is_empty() {
                return Err(DeltascribeError::NothingToCommit);
            }
            None
        };

        // Compute and persist the structured CommitChangeLog alongside this commit.
        let files = self.diff_trees(parent_tree.as_ref(), tree)?;
        let changelog = CommitChangeLog {
            parent_id: head_commit_id,
            files,
        };
        let changelog_id = self.store.put_json(&changelog)?;

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let commit = Commit {
            tree_id,
            parents: head_commit_id.into_iter().collect(),
            author: author.into(),
            timestamp,
            message: message.into(),
            changelog_id: Some(changelog_id),
            metadata: BTreeMap::new(),
        };

        let commit_id = self.store.put_json(&commit)?;
        self.advance_head(commit_id)?;
        self.metadata
            .record_commit(commit_id, &commit, tree, &changelog)?;
        if let Some(branch) = self.current_branch()? {
            self.metadata
                .upsert_ref(&format!("refs/heads/{branch}"), commit_id)?;
        }
        Ok(commit_id)
    }

    /// Convenience helper: stage a single file and immediately commit it.
    pub fn commit_file(
        &self,
        path: impl AsRef<Path>,
        author: impl Into<String>,
        message: impl Into<String>,
    ) -> Result<ObjectId> {
        self.stage_file(path)?;
        self.commit(author, message)
    }

    /// Read the exact, bit-verified bytes of `repo_path` at any revision `rev`
    /// (`"HEAD"`, `"HEAD~1"`, branch name, tag name, full or short commit hash).
    pub fn read_file_at(&self, rev: &str, repo_path: &str) -> Result<Vec<u8>> {
        let norm_path = normalize_repo_path(repo_path);
        let commit_id = self.resolve_rev(rev)?;
        let commit = self.get_commit(commit_id)?;
        let tree = self.get_tree(commit.tree_id)?;

        let entry = tree
            .entries
            .get(&norm_path)
            .ok_or_else(|| DeltascribeError::FileNotInRevision {
                rev: rev.to_string(),
                path: norm_path,
            })?;

        let snapshot: DocumentSnapshot = self.store.get_json(entry.snapshot_id)?;
        let codec = self.registry.codec_for(&snapshot.format);
        codec.reconstruct(&snapshot, &self.store)
    }

    /// Pull any version of a single document directly to `dest` on disk without
    /// altering the current workspace or HEAD. Guaranteed 100% bit-exact.
    pub fn extract_file(&self, rev: &str, repo_path: &str, dest: impl AsRef<Path>) -> Result<()> {
        let bytes = self.read_file_at(rev, repo_path)?;
        if let Some(parent) = dest.as_ref().parent()
            && !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        fs::write(dest, bytes)?;
        Ok(())
    }

    /// Checkout a branch, tag, or commit into the working directory (bit-exact).
    ///
    /// Removes files tracked by the previous HEAD that do not exist in the target
    /// revision, restores all files in the target tree, and updates `HEAD` and `index.json`.
    pub fn checkout(&self, rev: &str) -> Result<ObjectId> {
        let target_commit_id = self.resolve_rev(rev)?;
        let target_commit = self.get_commit(target_commit_id)?;
        let target_tree = self.get_tree(target_commit.tree_id)?;

        // Remove previously tracked files that are absent from target_tree.
        if let Some(old_head_id) = self.head_commit_id()? {
            let old_commit = self.get_commit(old_head_id)?;
            let old_tree = self.get_tree(old_commit.tree_id)?;
            for old_path in old_tree.entries.keys() {
                if !target_tree.entries.contains_key(old_path) {
                    let abs = self.workdir.join(old_path);
                    if abs.is_file() {
                        let _ = fs::remove_file(abs);
                    }
                }
            }
        }

        // Materialize every file in target_tree bit-for-bit.
        for (repo_path, entry) in &target_tree.entries {
            let snapshot: DocumentSnapshot = self.store.get_json(entry.snapshot_id)?;
            let codec = self.registry.codec_for(&snapshot.format);
            let bytes = codec.reconstruct(&snapshot, &self.store)?;
            let abs = self.workdir.join(repo_path);
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(abs, bytes)?;
        }

        // Update index to match target_tree.
        self.save_index(&target_tree)?;

        // If `rev` matches a local branch, attach HEAD to it; otherwise detached HEAD.
        let branch_ref_path = self.meta_dir.join("refs").join("heads").join(rev);
        if branch_ref_path.is_file() {
            fs::write(
                self.meta_dir.join("HEAD"),
                format!("ref: refs/heads/{rev}\n"),
            )?;
        } else {
            fs::write(
                self.meta_dir.join("HEAD"),
                format!("{}\n", target_commit_id.to_hex()),
            )?;
        }

        Ok(target_commit_id)
    }

    /// Return the commit history walking backwards from `start_rev` (default `"HEAD"`).
    pub fn log(
        &self,
        start_rev: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<(ObjectId, Commit)>> {
        let start_id = match start_rev {
            Some(r) => self.resolve_rev(r)?,
            None => match self.head_commit_id()? {
                Some(id) => id,
                None => return Ok(Vec::new()),
            },
        };

        let mut result = Vec::new();
        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();
        queue.push_back(start_id);

        while let Some(id) = queue.pop_front() {
            if !visited.insert(id) {
                continue;
            }
            let commit = self.get_commit(id)?;
            for &p in &commit.parents {
                queue.push_back(p);
            }
            result.push((id, commit));
            if let Some(max) = limit
                && result.len() >= max {
                    break;
                }
        }

        Ok(result)
    }

    /// Compute the working directory and staging area status.
    pub fn status(&self) -> Result<RepoStatus> {
        let index = self.load_index()?;
        let head_tree = match self.head_commit_id()? {
            Some(id) => self.get_tree(self.get_commit(id)?.tree_id)?,
            None => Tree::default(),
        };

        let mut status = RepoStatus::default();

        // Compare index vs HEAD
        let all_paths: BTreeSet<&String> =
            head_tree.entries.keys().chain(index.entries.keys()).collect();
        for path in all_paths {
            match (head_tree.entries.get(path), index.entries.get(path)) {
                (None, Some(_)) => status.staged.push((path.clone(), ChangeKind::Added)),
                (Some(_), None) => status.staged.push((path.clone(), ChangeKind::Removed)),
                (Some(h), Some(i)) if h.file_hash != i.file_hash => {
                    status.staged.push((path.clone(), ChangeKind::Modified))
                }
                _ => {}
            }
        }

        // Compare workdir vs index
        for (path, entry) in &index.entries {
            let abs = self.workdir.join(path);
            if !abs.is_file() {
                status.deleted_in_workdir.push(path.clone());
            } else {
                let bytes = fs::read(&abs)?;
                if ObjectId::from_bytes(&bytes) != entry.file_hash {
                    status.modified_in_workdir.push(path.clone());
                }
            }
        }

        Ok(status)
    }

    /// Compute a format-aware semantic diff across all files between two revisions.
    pub fn diff_revisions(&self, from_rev: &str, to_rev: &str) -> Result<Vec<FileDiff>> {
        let from_commit = self.get_commit(self.resolve_rev(from_rev)?)?;
        let to_commit = self.get_commit(self.resolve_rev(to_rev)?)?;
        let from_tree = self.get_tree(from_commit.tree_id)?;
        let to_tree = self.get_tree(to_commit.tree_id)?;
        self.diff_trees(Some(&from_tree), &to_tree)
    }

    /// Retrieve the persisted structured [`CommitChangeLog`] for any revision (`HEAD`,
    /// branch, tag, or commit hash), detailing what changed in every file of that commit.
    pub fn changelog(&self, rev: &str) -> Result<CommitChangeLog> {
        let commit_id = self.resolve_rev(rev)?;
        let commit = self.get_commit(commit_id)?;
        if let Some(cid) = commit.changelog_id {
            return self.store.get_json(cid);
        }
        // Fallback for commits created without a stored changelog_id.
        let to_tree = self.get_tree(commit.tree_id)?;
        let parent_id = commit.parents.first().copied();
        let from_tree = match parent_id {
            Some(pid) => Some(self.get_tree(self.get_commit(pid)?.tree_id)?),
            None => None,
        };
        let files = self.diff_trees(from_tree.as_ref(), &to_tree)?;
        Ok(CommitChangeLog { parent_id, files })
    }

    /// Return the chronological change history (newest first) of a single document path,
    /// including each commit's persisted format-aware [`DocumentDiff`].
    ///
    /// Streams commits lazily from `start_rev` and stops as soon as `limit` entries are found.
    pub fn history_of(
        &self,
        repo_path: &str,
        start_rev: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<FileHistoryEntry>> {
        let norm_path = normalize_repo_path(repo_path);
        let start_id = match start_rev {
            Some(r) => self.resolve_rev(r)?,
            None => match self.head_commit_id()? {
                Some(id) => id,
                None => return Ok(Vec::new()),
            },
        };

        let mut history = Vec::new();
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(start_id);

        while let Some(commit_id) = queue.pop_front() {
            if !visited.insert(commit_id) {
                continue;
            }
            let commit = self.get_commit(commit_id)?;
            for &parent in &commit.parents {
                queue.push_back(parent);
            }
            let log = if let Some(cl_id) = commit.changelog_id {
                self.store.get_json::<CommitChangeLog>(cl_id)?
            } else {
                let parent_id = commit.parents.first().copied();
                let parent_tree = match parent_id {
                    Some(pid) => Some(self.get_tree(self.get_commit(pid)?.tree_id)?),
                    None => None,
                };
                let cur_tree = self.get_tree(commit.tree_id)?;
                CommitChangeLog {
                    parent_id,
                    files: self.diff_trees(parent_tree.as_ref(), &cur_tree)?,
                }
            };
            if let Some(file_diff) = log.files.into_iter().find(|f| f.path == norm_path) {
                history.push(FileHistoryEntry {
                    commit_id,
                    author: commit.author,
                    timestamp: commit.timestamp,
                    message: commit.message,
                    kind: file_diff.kind,
                    format: file_diff.format,
                    old_size: file_diff.old_size,
                    new_size: file_diff.new_size,
                    document_diff: file_diff.document_diff,
                });
                if let Some(max) = limit
                    && history.len() >= max
                {
                    break;
                }
            }
        }

        Ok(history)
    }

    fn diff_trees(&self, from_tree: Option<&Tree>, to_tree: &Tree) -> Result<Vec<FileDiff>> {
        let empty = Tree::default();
        let from_tree = from_tree.unwrap_or(&empty);
        let all_paths: BTreeSet<&String> =
            from_tree.entries.keys().chain(to_tree.entries.keys()).collect();
        let mut diffs = Vec::new();

        for path in all_paths {
            match (from_tree.entries.get(path), to_tree.entries.get(path)) {
                (None, Some(te)) => {
                    diffs.push(FileDiff {
                        path: path.clone(),
                        kind: ChangeKind::Added,
                        format: te.format.clone(),
                        old_size: None,
                        new_size: Some(te.file_size),
                        document_diff: None,
                    });
                }
                (Some(fe), None) => {
                    diffs.push(FileDiff {
                        path: path.clone(),
                        kind: ChangeKind::Removed,
                        format: fe.format.clone(),
                        old_size: Some(fe.file_size),
                        new_size: None,
                        document_diff: None,
                    });
                }
                (Some(fe), Some(te)) if fe.file_hash != te.file_hash => {
                    let old_snap: DocumentSnapshot = self.store.get_json(fe.snapshot_id)?;
                    let new_snap: DocumentSnapshot = self.store.get_json(te.snapshot_id)?;
                    let codec = self.registry.codec_for(&new_snap.format);
                    let doc_diff = codec.diff(&old_snap, &new_snap, &self.store)?;
                    diffs.push(FileDiff {
                        path: path.clone(),
                        kind: ChangeKind::Modified,
                        format: te.format.clone(),
                        old_size: Some(fe.file_size),
                        new_size: Some(te.file_size),
                        document_diff: Some(doc_diff),
                    });
                }
                _ => {}
            }
        }

        Ok(diffs)
    }

    /// Compute a format-aware semantic diff for a single file between two revisions.
    pub fn diff_file(
        &self,
        from_rev: &str,
        to_rev: &str,
        repo_path: &str,
    ) -> Result<DocumentDiff> {
        let norm_path = normalize_repo_path(repo_path);
        let from_commit = self.get_commit(self.resolve_rev(from_rev)?)?;
        let to_commit = self.get_commit(self.resolve_rev(to_rev)?)?;
        let from_tree = self.get_tree(from_commit.tree_id)?;
        let to_tree = self.get_tree(to_commit.tree_id)?;

        let fe = from_tree
            .entries
            .get(&norm_path)
            .ok_or_else(|| DeltascribeError::FileNotInRevision {
                rev: from_rev.to_string(),
                path: norm_path.clone(),
            })?;
        let te = to_tree
            .entries
            .get(&norm_path)
            .ok_or_else(|| DeltascribeError::FileNotInRevision {
                rev: to_rev.to_string(),
                path: norm_path,
            })?;

        let old_snap: DocumentSnapshot = self.store.get_json(fe.snapshot_id)?;
        let new_snap: DocumentSnapshot = self.store.get_json(te.snapshot_id)?;
        let codec = self.registry.codec_for(&new_snap.format);
        codec.diff(&old_snap, &new_snap, &self.store)
    }

    /// Create a new branch pointing to `start_rev` (or `HEAD` if `None`).
    pub fn create_branch(&self, name: &str, start_rev: Option<&str>) -> Result<ObjectId> {
        validate_ref_name(name)?;
        let ref_path = self.meta_dir.join("refs").join("heads").join(name);
        if ref_path.exists() {
            return Err(DeltascribeError::RefAlreadyExists(name.to_string()));
        }
        let target_id = match start_rev {
            Some(r) => self.resolve_rev(r)?,
            None => self
                .head_commit_id()?
                .ok_or_else(|| DeltascribeError::RefNotFound("HEAD".into()))?,
        };
        if let Some(parent) = ref_path.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_write(&ref_path, format!("{}\n", target_id.to_hex()).as_bytes())?;
        self.metadata
            .upsert_ref(&format!("refs/heads/{name}"), target_id)?;
        Ok(target_id)
    }

    /// List all local branch names.
    pub fn list_branches(&self) -> Result<Vec<String>> {
        list_refs_in(&self.meta_dir.join("refs").join("heads"))
    }

    /// Return the name of the currently checked-out branch, or `None` if HEAD is detached.
    pub fn current_branch(&self) -> Result<Option<String>> {
        let head = fs::read_to_string(self.meta_dir.join("HEAD"))?;
        let trimmed = head.trim();
        Ok(trimmed.strip_prefix("ref: refs/heads/").map(|s| s.to_string()))
    }

    /// Create a lightweight tag pointing to `target_rev` (or `HEAD` if `None`).
    pub fn create_tag(&self, name: &str, target_rev: Option<&str>) -> Result<ObjectId> {
        validate_ref_name(name)?;
        let ref_path = self.meta_dir.join("refs").join("tags").join(name);
        if ref_path.exists() {
            return Err(DeltascribeError::RefAlreadyExists(name.to_string()));
        }
        let target_id = match target_rev {
            Some(r) => self.resolve_rev(r)?,
            None => self
                .head_commit_id()?
                .ok_or_else(|| DeltascribeError::RefNotFound("HEAD".into()))?,
        };
        if let Some(parent) = ref_path.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_write(&ref_path, format!("{}\n", target_id.to_hex()).as_bytes())?;
        self.metadata
            .upsert_ref(&format!("refs/tags/{name}"), target_id)?;
        Ok(target_id)
    }

    /// List all tags in the repository.
    pub fn list_tags(&self) -> Result<Vec<String>> {
        list_refs_in(&self.meta_dir.join("refs").join("tags"))
    }

    /// Delete a local branch (refuses to delete the currently checked-out branch).
    pub fn delete_branch(&self, name: &str) -> Result<()> {
        if self.current_branch()?.as_deref() == Some(name) {
            return Err(DeltascribeError::InvalidRevision(format!(
                "cannot delete currently checked-out branch '{name}'"
            )));
        }
        let ref_path = self.meta_dir.join("refs").join("heads").join(name);
        if !ref_path.is_file() {
            return Err(DeltascribeError::RefNotFound(name.to_string()));
        }
        fs::remove_file(ref_path)?;
        self.metadata.delete_ref(&format!("refs/heads/{name}"))?;
        Ok(())
    }

    /// Delete a tag.
    pub fn delete_tag(&self, name: &str) -> Result<()> {
        let ref_path = self.meta_dir.join("refs").join("tags").join(name);
        if !ref_path.is_file() {
            return Err(DeltascribeError::RefNotFound(name.to_string()));
        }
        fs::remove_file(ref_path)?;
        self.metadata.delete_ref(&format!("refs/tags/{name}"))?;
        Ok(())
    }

    // ---- Parallel Bulk Ingestion ----

    /// Ingest all files from `source_dir` in parallel across CPU cores, with optional
    /// real-time progress callback, automatic commit, whole-batch tagging, and file-level tags.
    pub fn ingest_directory<F>(
        &self,
        source_dir: impl AsRef<Path>,
        options: &IngestOptions,
        on_progress: Option<&F>,
    ) -> Result<IngestReport>
    where
        F: Fn(&IngestProgress) + Send + Sync,
    {
        let items = collect_directory_items(
            source_dir.as_ref(),
            options.prefix.as_deref(),
            options.recursive,
        )?;
        run_parallel_ingest(self, items, options, on_progress)
    }

    /// Ingest a batch of in-memory `(repo_path, bytes)` streams in parallel across CPU cores,
    /// with optional real-time progress callback, automatic commit, and repo/file tagging.
    pub fn ingest_streams<F>(
        &self,
        streams: Vec<(String, Vec<u8>)>,
        options: &IngestOptions,
        on_progress: Option<&F>,
    ) -> Result<IngestReport>
    where
        F: Fn(&IngestProgress) + Send + Sync,
    {
        let items = streams
            .into_iter()
            .map(|(p, data)| {
                let norm = normalize_repo_path(&p);
                let repo_path = match options.prefix.as_deref() {
                    Some(pref) if !pref.trim_matches('/').is_empty() => {
                        format!("{}/{}", pref.trim_matches('/'), norm)
                    }
                    _ => norm,
                };
                IngestItem::Bytes { repo_path, data }
            })
            .collect();
        run_parallel_ingest(self, items, options, on_progress)
    }

    // ---- File-Level / Subset Tagging ----

    /// Tag a single file at `rev` (default `HEAD`) with a file-specific tag name.
    pub fn tag_file(
        &self,
        tag_name: &str,
        repo_path: &str,
        rev: Option<&str>,
    ) -> Result<FileTag> {
        self.tag_files(tag_name, &[repo_path], rev)
    }

    /// Tag a specific set of files at `rev` (default `HEAD`) with a file-specific tag name.
    ///
    /// Unlike commit-level tags (which point to the entire repository tree), file tags let you
    /// tag an individual file or subset of files independently (e.g. `"legal-approved"` on
    /// `["contracts/msa.docx", "contracts/nda.pdf"]`).
    pub fn tag_files(
        &self,
        tag_name: &str,
        repo_paths: &[&str],
        rev: Option<&str>,
    ) -> Result<FileTag> {
        let rev_str = rev.unwrap_or("HEAD");
        let commit_id = self.resolve_rev(rev_str)?;
        let commit = self.get_commit(commit_id)?;
        let tree = self.get_tree(commit.tree_id)?;

        let mut targets = Vec::with_capacity(repo_paths.len());
        for raw_path in repo_paths {
            let norm = normalize_repo_path(raw_path);
            let entry =
                tree.entries
                    .get(&norm)
                    .ok_or_else(|| DeltascribeError::FileNotInRevision {
                        rev: rev_str.to_string(),
                        path: norm.clone(),
                    })?;
            targets.push(FileTagTarget {
                path: norm,
                commit_id,
                snapshot_id: entry.snapshot_id,
                file_hash: entry.file_hash,
                file_size: entry.file_size,
                format: entry.format.clone(),
            });
        }

        let created_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let file_tag = FileTag {
            name: tag_name.to_string(),
            created_at,
            targets,
        };

        let dir = self.meta_dir.join("refs").join("file_tags");
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join(format!("{tag_name}.json")),
            serde_json::to_vec_pretty(&file_tag)?,
        )?;
        self.metadata
            .upsert_ref(&format!("refs/file_tags/{tag_name}"), commit_id)?;
        Ok(file_tag)
    }

    /// Load a file-level tag by name.
    pub fn get_file_tag(&self, tag_name: &str) -> Result<FileTag> {
        let path = self
            .meta_dir
            .join("refs")
            .join("file_tags")
            .join(format!("{tag_name}.json"));
        if !path.is_file() {
            return Err(DeltascribeError::RefNotFound(format!("file_tag:{tag_name}")));
        }
        let bytes = fs::read(path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// List all file-level tags in the repository.
    pub fn list_file_tags(&self) -> Result<Vec<FileTag>> {
        let dir = self.meta_dir.join("refs").join("file_tags");
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut tags = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                let bytes = fs::read(&path)?;
                if let Ok(ft) = serde_json::from_slice::<FileTag>(&bytes) {
                    tags.push(ft);
                }
            }
        }
        tags.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(tags)
    }

    /// Delete a file-level tag.
    pub fn delete_file_tag(&self, tag_name: &str) -> Result<()> {
        let path = self
            .meta_dir
            .join("refs")
            .join("file_tags")
            .join(format!("{tag_name}.json"));
        if !path.is_file() {
            return Err(DeltascribeError::RefNotFound(format!("file_tag:{tag_name}")));
        }
        fs::remove_file(path)?;
        self.metadata
            .delete_ref(&format!("refs/file_tags/{tag_name}"))?;
        Ok(())
    }

    /// Read the exact original bytes of `repo_path` referenced by a file-level tag `tag_name`.
    pub fn read_file_by_file_tag(&self, tag_name: &str, repo_path: &str) -> Result<Vec<u8>> {
        let norm = normalize_repo_path(repo_path);
        let ft = self.get_file_tag(tag_name)?;
        let target = ft
            .targets
            .iter()
            .find(|t| t.path == norm)
            .ok_or_else(|| DeltascribeError::FileNotInRevision {
                rev: format!("file_tag:{tag_name}"),
                path: norm,
            })?;
        let snapshot: DocumentSnapshot = self.store.get_json(target.snapshot_id)?;
        let codec = self.registry.codec_for(&snapshot.format);
        codec.reconstruct(&snapshot, &self.store)
    }

    // ---- Linux `update-alternatives`-Style Version & Tag Listing ----

    /// List all available versions (and associated repo-level + file-level tags) for
    /// specific `paths`, paths matching `path_contains`, or all tracked files if both are `None`.
    pub fn list_versions(
        &self,
        paths: Option<&[&str]>,
        path_contains: Option<&str>,
    ) -> Result<Vec<FileVersionsView>> {
        // 1. Build reverse map: commit_id -> Vec<repo_tag_name>
        let mut repo_tags_by_commit: BTreeMap<ObjectId, Vec<String>> = BTreeMap::new();
        for tname in self.list_tags()? {
            if let Ok(cid) = self.resolve_rev(&tname) {
                repo_tags_by_commit.entry(cid).or_default().push(tname);
            }
        }

        // 2. Build reverse map: (path, commit_id) -> Vec<file_tag_name>
        let mut file_tags_by_key: BTreeMap<(String, ObjectId), Vec<String>> = BTreeMap::new();
        for ft in self.list_file_tags()? {
            for target in ft.targets {
                file_tags_by_key
                    .entry((target.path, target.commit_id))
                    .or_default()
                    .push(ft.name.clone());
            }
        }

        // 3. Determine currently active file hashes in HEAD
        let head_tree = match self.head_commit_id()? {
            Some(hid) => Some((hid, self.get_tree(self.get_commit(hid)?.tree_id)?)),
            None => None,
        };

        let exact_filter: Option<HashSet<String>> = paths.map(|ps| {
            ps.iter()
                .map(|p| normalize_repo_path(p))
                .collect()
        });
        let sub_lower = path_contains.map(|s| s.to_ascii_lowercase());

        // 4. Walk commits oldest-first so each version is attributed to the commit that
        //    actually introduced it (skipping later commits that didn't touch this file
        //    unless they carry a tag for it), then reverse to newest-first.
        let mut commits = self.log(None, None)?;
        commits.reverse();

        let mut per_file: BTreeMap<String, (DocumentFormat, Vec<FileVersionAlternative>)> =
            BTreeMap::new();
        let mut last_hash_for_path: HashMap<String, ObjectId> = HashMap::new();

        for (cid, commit) in commits {
            let tree = self.get_tree(commit.tree_id)?;
            for (path, entry) in tree.entries {
                if let Some(ref exact) = exact_filter
                    && !exact.contains(&path)
                {
                    continue;
                }
                if let Some(ref sub) = sub_lower
                    && !path.to_ascii_lowercase().contains(sub)
                {
                    continue;
                }

                let rtags = repo_tags_by_commit.get(&cid).cloned().unwrap_or_default();
                let ftags = file_tags_by_key
                    .get(&(path.clone(), cid))
                    .cloned()
                    .unwrap_or_default();

                let changed = last_hash_for_path.get(&path) != Some(&entry.file_hash);
                let has_tags = !rtags.is_empty() || !ftags.is_empty();
                if !changed && !has_tags {
                    continue;
                }
                last_hash_for_path.insert(path.clone(), entry.file_hash);

                let is_current = head_tree
                    .as_ref()
                    .and_then(|(_, ht)| ht.entries.get(&path))
                    .map(|he| he.file_hash == entry.file_hash)
                    .unwrap_or(false);

                let (_, list) = per_file
                    .entry(path.clone())
                    .or_insert_with(|| (entry.format.clone(), Vec::new()));

                list.push(FileVersionAlternative {
                    selection: 0,
                    commit_id: cid,
                    short_id: cid.short_hex(),
                    is_current,
                    author: commit.author.clone(),
                    timestamp: commit.timestamp,
                    message: commit.message.clone(),
                    file_hash: entry.file_hash,
                    file_size: entry.file_size,
                    repo_tags: rtags,
                    file_tags: ftags,
                });
            }
        }

        let mut views = Vec::with_capacity(per_file.len());
        for (path, (format, mut versions)) in per_file {
            versions.reverse(); // Newest first (selection 1 = latest)
            let mut marked = false;
            let mut current_commit = None;
            for (idx, v) in versions.iter_mut().enumerate() {
                v.selection = idx + 1;
                if v.is_current && !marked {
                    marked = true;
                    current_commit = Some(v.commit_id);
                } else {
                    v.is_current = false;
                }
            }
            views.push(FileVersionsView {
                path,
                format,
                current_commit,
                versions,
            });
        }

        Ok(views)
    }

    pub(crate) fn load_index_for_ingest(&self) -> Result<Tree> {
        self.load_index()
    }

    pub(crate) fn save_index_for_ingest(&self, tree: &Tree) -> Result<()> {
        self.save_index(tree)
    }

    /// Perform a Git-like 3-way merge of `rev` into the current `HEAD`.
    ///
    /// - Fast-forwards if `HEAD` is an ancestor of `rev`.
    /// - Returns [`MergeOutcome::AlreadyUpToDate`] if `rev` is already in `HEAD`'s history.
    /// - Otherwise performs a 3-way tree merge against their lowest common ancestor (LCA),
    ///   handling conflicts according to `strategy` (`AbortOnConflict`, `Ours`, or `Theirs`),
    ///   materializes the merged workspace bit-for-bit, persists a 2-parent merge commit +
    ///   changelog, and indexes it into the active [`MetadataStore`].
    pub fn merge(
        &self,
        rev: &str,
        author: impl Into<String>,
        message: Option<String>,
        strategy: MergeStrategy,
    ) -> Result<MergeOutcome> {
        let head_id = self
            .head_commit_id()?
            .ok_or_else(|| DeltascribeError::RefNotFound("HEAD".into()))?;
        let target_id = self.resolve_rev(rev)?;

        if head_id == target_id || self.is_ancestor(target_id, head_id)? {
            return Ok(MergeOutcome::AlreadyUpToDate { commit_id: head_id });
        }

        // Fast-forward when HEAD is a direct ancestor of target.
        if self.is_ancestor(head_id, target_id)? {
            let target_tree = self.get_tree(self.get_commit(target_id)?.tree_id)?;
            self.materialize_tree(&target_tree, Some(head_id))?;
            self.save_index(&target_tree)?;
            self.advance_head(target_id)?;
            if let Some(branch) = self.current_branch()? {
                self.metadata
                    .upsert_ref(&format!("refs/heads/{branch}"), target_id)?;
            }
            return Ok(MergeOutcome::FastForward {
                commit_id: target_id,
            });
        }

        // 3-way merge using LCA (merge base)
        let base_tree = match self.find_merge_base(head_id, target_id)? {
            Some(base_id) => self.get_tree(self.get_commit(base_id)?.tree_id)?,
            None => Tree::default(),
        };
        let ours_tree = self.get_tree(self.get_commit(head_id)?.tree_id)?;
        let theirs_tree = self.get_tree(self.get_commit(target_id)?.tree_id)?;

        let all_paths: BTreeSet<&String> = base_tree
            .entries
            .keys()
            .chain(ours_tree.entries.keys())
            .chain(theirs_tree.entries.keys())
            .collect();

        let mut merged_tree = Tree::default();
        let mut conflicts = Vec::new();
        let mut conflicts_resolved = 0usize;

        for path in all_paths {
            let b = base_tree.entries.get(path);
            let o = ours_tree.entries.get(path);
            let t = theirs_tree.entries.get(path);

            let bh = b.map(|e| e.file_hash);
            let oh = o.map(|e| e.file_hash);
            let th = t.map(|e| e.file_hash);

            if oh == th {
                if let Some(entry) = o {
                    merged_tree.entries.insert(path.clone(), entry.clone());
                }
            } else if oh == bh {
                // Only theirs changed (added, modified, or deleted)
                if let Some(entry) = t {
                    merged_tree.entries.insert(path.clone(), entry.clone());
                }
            } else if th == bh {
                // Only ours changed
                if let Some(entry) = o {
                    merged_tree.entries.insert(path.clone(), entry.clone());
                }
            } else {
                // Both sides diverged on `path`
                let reason = match (o, t) {
                    (Some(_), Some(_)) => "both branches modified file differently".to_string(),
                    (Some(_), None) => "modified on current branch, deleted on incoming branch".to_string(),
                    (None, Some(_)) => "deleted on current branch, modified on incoming branch".to_string(),
                    (None, None) => unreachable!(),
                };
                match strategy {
                    MergeStrategy::AbortOnConflict => {
                        conflicts.push(MergeConflict {
                            path: path.clone(),
                            reason,
                        });
                    }
                    MergeStrategy::Ours => {
                        conflicts_resolved += 1;
                        if let Some(entry) = o {
                            merged_tree.entries.insert(path.clone(), entry.clone());
                        }
                    }
                    MergeStrategy::Theirs => {
                        conflicts_resolved += 1;
                        if let Some(entry) = t {
                            merged_tree.entries.insert(path.clone(), entry.clone());
                        }
                    }
                }
            }
        }

        if !conflicts.is_empty() {
            return Ok(MergeOutcome::Conflicts { conflicts });
        }

        let tree_id = self.store.put_json(&merged_tree)?;
        let files = self.diff_trees(Some(&ours_tree), &merged_tree)?;
        let changelog = CommitChangeLog {
            parent_id: Some(head_id),
            files,
        };
        let changelog_id = self.store.put_json(&changelog)?;

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let commit = Commit {
            tree_id,
            parents: vec![head_id, target_id],
            author: author.into(),
            timestamp,
            message: message.unwrap_or_else(|| format!("Merge '{rev}' into HEAD")),
            changelog_id: Some(changelog_id),
            metadata: BTreeMap::new(),
        };

        let commit_id = self.store.put_json(&commit)?;
        self.materialize_tree(&merged_tree, Some(head_id))?;
        self.save_index(&merged_tree)?;
        self.advance_head(commit_id)?;
        self.metadata
            .record_commit(commit_id, &commit, &merged_tree, &changelog)?;
        if let Some(branch) = self.current_branch()? {
            self.metadata
                .upsert_ref(&format!("refs/heads/{branch}"), commit_id)?;
        }

        Ok(MergeOutcome::Merged {
            commit_id,
            conflicts_resolved,
        })
    }

    fn is_ancestor(&self, candidate: ObjectId, descendant: ObjectId) -> Result<bool> {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(descendant);
        while let Some(cid) = queue.pop_front() {
            if cid == candidate {
                return Ok(true);
            }
            if !visited.insert(cid) {
                continue;
            }
            let commit = self.get_commit(cid)?;
            for &p in &commit.parents {
                queue.push_back(p);
            }
        }
        Ok(false)
    }

    fn find_merge_base(&self, a: ObjectId, b: ObjectId) -> Result<Option<ObjectId>> {
        let mut ancestors_a = HashSet::new();
        let mut q = VecDeque::new();
        q.push_back(a);
        while let Some(cid) = q.pop_front() {
            if !ancestors_a.insert(cid) {
                continue;
            }
            for &p in &self.get_commit(cid)?.parents {
                q.push_back(p);
            }
        }

        let mut visited_b = HashSet::new();
        q.push_back(b);
        while let Some(cid) = q.pop_front() {
            if ancestors_a.contains(&cid) {
                return Ok(Some(cid));
            }
            if !visited_b.insert(cid) {
                continue;
            }
            for &p in &self.get_commit(cid)?.parents {
                q.push_back(p);
            }
        }
        Ok(None)
    }

    fn materialize_tree(&self, target_tree: &Tree, prev_head: Option<ObjectId>) -> Result<()> {
        if let Some(old_head_id) = prev_head {
            let old_tree = self.get_tree(self.get_commit(old_head_id)?.tree_id)?;
            for old_path in old_tree.entries.keys() {
                if !target_tree.entries.contains_key(old_path) {
                    let abs = self.workdir.join(old_path);
                    if abs.is_file() {
                        let _ = fs::remove_file(abs);
                    }
                }
            }
        }
        for (repo_path, entry) in &target_tree.entries {
            let snapshot: DocumentSnapshot = self.store.get_json(entry.snapshot_id)?;
            let codec = self.registry.codec_for(&snapshot.format);
            let bytes = codec.reconstruct(&snapshot, &self.store)?;
            let abs = self.workdir.join(repo_path);
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(abs, bytes)?;
        }
        Ok(())
    }

    /// Run garbage collection and optional packfile compaction.
    ///
    /// Walks all reachable commits from `HEAD`, all branches, all tags, and the
    /// staging index, preserves every referenced tree, snapshot, segment blob, and
    /// delta-chain base, prunes orphaned objects, and (when `options.pack` is true)
    /// compacts reachable objects into a single indexed packfile.
    pub fn gc(&self, options: GcOptions) -> Result<GcReport> {
        let mut reachable = HashSet::new();
        let mut commit_queue = VecDeque::new();

        if let Some(h) = self.head_commit_id()? {
            commit_queue.push_back(h);
        }
        for b in self.list_branches()? {
            if let Ok(Some(id)) = self.read_ref_file(&format!("refs/heads/{b}")) {
                commit_queue.push_back(id);
            }
        }
        for t in self.list_tags()? {
            if let Ok(Some(id)) = self.read_ref_file(&format!("refs/tags/{t}")) {
                commit_queue.push_back(id);
            }
        }
        for ft in self.list_file_tags()? {
            for target in ft.targets {
                commit_queue.push_back(target.commit_id);
            }
        }

        let mut tree_ids = HashSet::new();
        let mut snapshot_ids = HashSet::new();

        // Mark staged index entries as reachable so uncommitted work is never pruned.
        let index = self.load_index()?;
        for entry in index.entries.values() {
            snapshot_ids.insert(entry.snapshot_id);
        }

        let mut reachable_commits = HashSet::new();
        while let Some(cid) = commit_queue.pop_front() {
            if !reachable.insert(cid) {
                continue;
            }
            reachable_commits.insert(cid);
            let commit = self.get_commit(cid)?;
            tree_ids.insert(commit.tree_id);
            if let Some(cl_id) = commit.changelog_id {
                reachable.insert(cl_id);
            }
            for &p in &commit.parents {
                commit_queue.push_back(p);
            }
        }

        for tid in tree_ids {
            reachable.insert(tid);
            let tree = self.get_tree(tid)?;
            for entry in tree.entries.values() {
                snapshot_ids.insert(entry.snapshot_id);
            }
        }

        let mut blob_ids = Vec::new();
        for sid in snapshot_ids {
            reachable.insert(sid);
            let snap: DocumentSnapshot = self.store.get_json(sid)?;
            for seg in &snap.segments {
                match seg.encoding {
                    SegmentEncoding::Raw { blob_id } => blob_ids.push(blob_id),
                    SegmentEncoding::DeflateReproducible {
                        uncompressed_id, ..
                    } => blob_ids.push(uncompressed_id),
                    SegmentEncoding::DeflateExact {
                        raw_id,
                        uncompressed_id,
                    } => {
                        blob_ids.push(raw_id);
                        if let Some(uid) = uncompressed_id {
                            blob_ids.push(uid);
                        }
                    }
                }
            }
        }

        // Expand delta chains so every delta base remains reachable.
        let mut stack = blob_ids;
        while let Some(bid) = stack.pop() {
            if !reachable.insert(bid) {
                continue;
            }
            if let Ok(Some(base_id)) = self.store.delta_base(bid) {
                stack.push(base_id);
            }
        }

        let report = self.store.compact_and_prune(&reachable, options.pack)?;
        self.metadata.prune_unreachable(&reachable_commits)?;
        Ok(report)
    }

    /// Resolve a revision spec (`HEAD`, `HEAD~N`, branch, tag, full hex, or short hex prefix).
    pub fn resolve_rev(&self, rev: &str) -> Result<ObjectId> {
        let rev = rev.trim();

        // Handle `base~N` ancestry syntax (e.g. HEAD~1, main~2) with cycle detection.
        if let Some((base, steps_str)) = rev.rsplit_once('~')
            && let Ok(steps) = steps_str.parse::<usize>() {
                let mut current = self.resolve_rev(base)?;
                let mut seen = HashSet::new();
                seen.insert(current);
                for _ in 0..steps {
                    let commit = self.get_commit(current)?;
                    current = *commit.parents.first().ok_or_else(|| {
                        DeltascribeError::InvalidRevision(format!(
                            "'{rev}' walks past root commit"
                        ))
                    })?;
                    if !seen.insert(current) {
                        return Err(DeltascribeError::CorruptedObject {
                            id: current,
                            reason: "cycle detected in commit parent graph".into(),
                        });
                    }
                }
                return Ok(current);
            }

        if rev == "HEAD" {
            return self
                .head_commit_id()?
                .ok_or_else(|| DeltascribeError::RefNotFound("HEAD".into()));
        }

        // Branch ref (reject path traversal in ref names)
        if !rev.contains("..") && !rev.starts_with('/') && !rev.contains('\\') {
            let branch_path = self.meta_dir.join("refs").join("heads").join(rev);
            if branch_path.is_file() {
                return ObjectId::from_hex(&fs::read_to_string(branch_path)?);
            }

            // Tag ref
            let tag_path = self.meta_dir.join("refs").join("tags").join(rev);
            if tag_path.is_file() {
                return ObjectId::from_hex(&fs::read_to_string(tag_path)?);
            }
        }

        // Full 64-char hex hash
        if rev.len() == 64 {
            let id = ObjectId::from_hex(rev)?;
            if self.store.exists(id) {
                return Ok(id);
            }
        }

        // Short hex prefix (at least 4 hex chars) across both loose objects and packfiles
        if rev.len() >= 4 && rev.len() < 64 && rev.chars().all(|c| c.is_ascii_hexdigit()) {
            let lower = rev.to_ascii_lowercase();
            let matches = self.store.find_by_prefix(&lower)?;
            if matches.len() == 1 {
                return Ok(matches[0]);
            }
        }

        Err(DeltascribeError::InvalidRevision(rev.to_string()))
    }

    /// Load a [`Commit`] by its [`ObjectId`].
    pub fn get_commit(&self, id: ObjectId) -> Result<Commit> {
        self.store.get_json(id)
    }

    /// Load a [`Tree`] by its [`ObjectId`].
    pub fn get_tree(&self, id: ObjectId) -> Result<Tree> {
        self.store.get_json(id)
    }

    /// Compute storage & deduplication statistics across all reachable commits.
    pub fn stats(&self) -> Result<RepoStats> {
        let mut commit_ids = HashSet::new();
        let mut queue = VecDeque::new();

        if let Some(h) = self.head_commit_id()? {
            queue.push_back(h);
        }
        for b in self.list_branches()? {
            if let Ok(id) = self.resolve_rev(&b) {
                queue.push_back(id);
            }
        }
        for t in self.list_tags()? {
            if let Ok(id) = self.resolve_rev(&t) {
                queue.push_back(id);
            }
        }

        let mut total_logical_bytes = 0u64;
        while let Some(cid) = queue.pop_front() {
            if !commit_ids.insert(cid) {
                continue;
            }
            let commit = self.get_commit(cid)?;
            let tree = self.get_tree(commit.tree_id)?;
            for entry in tree.entries.values() {
                total_logical_bytes += entry.file_size;
            }
            for &p in &commit.parents {
                queue.push_back(p);
            }
        }

        let (object_count, total_stored_bytes) = self.store.disk_usage()?;
        let savings_ratio = if total_logical_bytes > 0 {
            1.0 - (total_stored_bytes as f64 / total_logical_bytes as f64)
        } else {
            0.0
        };

        Ok(RepoStats {
            commit_count: commit_ids.len(),
            object_count,
            total_logical_bytes,
            total_stored_bytes,
            savings_ratio,
        })
    }

    /// List all tracked file paths at revision `rev`.
    pub fn list_files_at(&self, rev: &str) -> Result<Vec<String>> {
        let commit = self.get_commit(self.resolve_rev(rev)?)?;
        let tree = self.get_tree(commit.tree_id)?;
        Ok(tree.entries.keys().cloned().collect())
    }

    // ---- Human-Readable & Visual Diff Rendering ----

    /// Render the semantic differences of a single file between `from_rev` and `to_rev`
    /// as plain text (`Text`), GitHub-flavored `Markdown`, or interactive `Html`.
    ///
    /// Both `from_rev` and `to_rev` accept commit hashes, `HEAD`/`HEAD~N`, branch names,
    /// repo tags, or file-specific tags prefixed with `"file:"` (e.g. `"file:v1-approved"`).
    pub fn render_file_diff(
        &self,
        from_rev: &str,
        to_rev: &str,
        repo_path: &str,
        format: DiffRenderFormat,
    ) -> Result<String> {
        let norm_path = normalize_repo_path(repo_path);
        let resolved_from = self.resolve_rev_or_file_tag(from_rev, &norm_path)?;
        let resolved_to = self.resolve_rev_or_file_tag(to_rev, &norm_path)?;
        let diff = self.diff_file(&resolved_from, &resolved_to, &norm_path)?;
        Ok(match format {
            DiffRenderFormat::Text => render_document_diff_text(&diff, &norm_path, from_rev, to_rev),
            DiffRenderFormat::Markdown => {
                render_document_diff_markdown(&diff, &norm_path, from_rev, to_rev)
            }
            DiffRenderFormat::Html => render_document_diff_html(&diff, &norm_path, from_rev, to_rev),
            DiffRenderFormat::Json => render_document_diff_json(&diff, &norm_path, from_rev, to_rev)?,
        })
    }

    /// Render all file differences between two revisions (`from_rev` -> `to_rev`)
    /// as plain text (`Text`), GitHub-flavored `Markdown`, or interactive `Html`.
    pub fn render_revisions_diff(
        &self,
        from_rev: &str,
        to_rev: &str,
        format: DiffRenderFormat,
    ) -> Result<String> {
        let files = self.diff_revisions(from_rev, to_rev)?;
        Ok(match format {
            DiffRenderFormat::Text => render_revisions_diff_text(&files, from_rev, to_rev),
            DiffRenderFormat::Markdown => render_revisions_diff_markdown(&files, from_rev, to_rev),
            DiffRenderFormat::Html => render_revisions_diff_html(&files, from_rev, to_rev),
            DiffRenderFormat::Json => render_revisions_diff_json(&files, from_rev, to_rev)?,
        })
    }

    /// Compute the semantic diff between two versions of `canonical_path` on behalf of `user`,
    /// enforcing user roles (`none`/`read`/`edit`) and file access grants (pinned users cannot diff
    /// against unapproved future revisions).
    pub fn diff_file_for_user(
        &self,
        user: &str,
        from_rev: &str,
        to_rev: &str,
        canonical_path: &str,
    ) -> Result<DocumentDiff> {
        let norm_path = normalize_repo_path(canonical_path);
        self.enforce_user_role(user, &norm_path, false)?;
        let grant = self.resolve_user_grant(user, &norm_path)?;
        let resolved_from = self.resolve_rev_or_file_tag(from_rev, &norm_path)?;
        let resolved_to = self.resolve_rev_or_file_tag(to_rev, &norm_path)?;

        if grant.level == AccessLevel::Pinned {
            let pinned = grant.pinned_commit_id.ok_or_else(|| {
                DeltascribeError::AccessDenied {
                    user: user.to_string(),
                    path: norm_path.clone(),
                    reason: "pinned grant has no commit id.".into(),
                }
            })?;
            let id_from = self.resolve_rev(&resolved_from)?;
            let id_to = self.resolve_rev(&resolved_to)?;
            if id_from != pinned || id_to != pinned {
                return Err(DeltascribeError::AccessDenied {
                    user: user.to_string(),
                    path: norm_path.clone(),
                    reason: format!(
                        "user '{user}' is pinned to commit {} and cannot diff other revisions. Hint: ask the file owner to allow updates via allow_updates().",
                        &pinned.to_hex()[..12]
                    ),
                });
            }
        }
        self.diff_file(&resolved_from, &resolved_to, &norm_path)
    }

    /// Render the semantic diff of `canonical_path` between `from_rev` and `to_rev` on behalf of `user`.
    pub fn render_file_diff_for_user(
        &self,
        user: &str,
        from_rev: &str,
        to_rev: &str,
        canonical_path: &str,
        format: DiffRenderFormat,
    ) -> Result<String> {
        let norm_path = normalize_repo_path(canonical_path);
        let diff = self.diff_file_for_user(user, from_rev, to_rev, &norm_path)?;
        Ok(match format {
            DiffRenderFormat::Text => render_document_diff_text(&diff, &norm_path, from_rev, to_rev),
            DiffRenderFormat::Markdown => {
                render_document_diff_markdown(&diff, &norm_path, from_rev, to_rev)
            }
            DiffRenderFormat::Html => render_document_diff_html(&diff, &norm_path, from_rev, to_rev),
            DiffRenderFormat::Json => render_document_diff_json(&diff, &norm_path, from_rev, to_rev)?,
        })
    }

    fn resolve_rev_or_file_tag(&self, rev: &str, norm_path: &str) -> Result<String> {
        if let Some(tag_name) = rev.strip_prefix("file:") {
            let ftag = self.get_file_tag(tag_name)?;
            if let Some(target) = ftag.targets.iter().find(|t| t.path == norm_path) {
                return Ok(target.commit_id.to_hex());
            }
            return Err(DeltascribeError::FileNotInRevision {
                rev: rev.to_string(),
                path: norm_path.to_string(),
            });
        }
        Ok(rev.to_string())
    }

    // ---- Deduplicated Multi-User Upload & Shared Access Control ----

    /// Pre-flight BLAKE3 fingerprint check (0 bytes uploaded over the network).
    ///
    /// - If a file with `file_hash` already exists in the repository, the file is **not**
    ///   uploaded again. Instead, `user` is automatically granted [`AccessLevel::Pinned`]
    ///   access to that exact version (proof of possession) and [`UploadCheckResult::skipped_upload`]
    ///   is `true`.
    /// - If `user` already has access to the canonical file, their existing grant is preserved
    ///   and `status` is [`UploadDedupStatus::AlreadyHasAccess`].
    /// - If no file matches `file_hash`, returns [`UploadDedupStatus::NewFileRequired`] so the
    ///   caller can upload the bytes once via [`Repository::upload_bytes_for_user`].
    pub fn check_or_claim_by_fingerprint(
        &self,
        user: &str,
        file_hash_hex: &str,
    ) -> Result<UploadCheckResult> {
        self.enforce_user_role(user, "<fingerprint>", false)?;
        let file_hash = ObjectId::from_hex(file_hash_hex)?;
        let Some((canonical_path, commit_id, first_author)) =
            self.find_canonical_by_fingerprint(file_hash)?
        else {
            return Ok(UploadCheckResult {
                status: UploadDedupStatus::NewFileRequired,
                skipped_upload: false,
                file_hash,
                canonical_path: None,
                owner: None,
                commit_id: None,
                grant: None,
                message: "No existing file matches this BLAKE3 fingerprint; proceed with upload."
                    .into(),
            });
        };

        let mut reg = AccessRegistry::load(&self.meta_dir)?;
        let owner = self.ensure_owner_in_registry(&mut reg, &canonical_path, &first_author);

        if let Some(existing) = reg.get(&canonical_path, user).cloned() {
            reg.save(&self.meta_dir)?;
            return Ok(UploadCheckResult {
                status: UploadDedupStatus::AlreadyHasAccess,
                skipped_upload: true,
                file_hash,
                canonical_path: Some(canonical_path.clone()),
                owner: Some(owner),
                commit_id: Some(commit_id),
                grant: Some(existing.clone()),
                message: format!(
                    "File already exists at '{canonical_path}' and user '{user}' already has '{}' access; upload skipped.",
                    existing.level.as_str()
                ),
            });
        }

        let grant = FileGrant {
            canonical_path: canonical_path.clone(),
            user: user.to_string(),
            level: AccessLevel::Pinned,
            pinned_commit_id: Some(commit_id),
            granted_by: "system:dedup".to_string(),
            granted_at: now_unix_secs(),
        };
        reg.upsert(grant.clone());
        reg.save(&self.meta_dir)?;

        Ok(UploadCheckResult {
            status: UploadDedupStatus::DuplicateLinked,
            skipped_upload: true,
            file_hash,
            canonical_path: Some(canonical_path.clone()),
            owner: Some(owner.clone()),
            commit_id: Some(commit_id),
            grant: Some(grant),
            message: format!(
                "Identical file already exists at '{canonical_path}' (owner: '{owner}'). Upload skipped; '{user}' granted pinned access to commit {}. Owner '{owner}' can allow future updates via allow_updates().",
                &commit_id.to_hex()[..12]
            ),
        })
    }

    /// Deduplicated upload of raw bytes on behalf of `user`.
    ///
    /// 1. If the exact same bytes (BLAKE3 fingerprint) already exist anywhere in the repository,
    ///    the file is **NOT stored again** — `user` is linked to the existing canonical file with
    ///    [`AccessLevel::Pinned`] access (or keeps their existing access).
    /// 2. If the bytes are new and `repo_path` is new, the file is committed once and `user` is
    ///    recorded as its [`AccessLevel::Owner`].
    /// 3. If the bytes are new and `repo_path` already exists, `user` must have [`AccessLevel::Owner`]
    ///    or [`AccessLevel::ReadWrite`] permission; otherwise [`DeltascribeError::AccessDenied`] is returned.
    pub fn upload_bytes_for_user(
        &self,
        user: &str,
        repo_path: &str,
        data: &[u8],
        message: Option<&str>,
    ) -> Result<UploadCheckResult> {
        let file_hash = ObjectId::from_bytes(data);
        let preflight = self.check_or_claim_by_fingerprint(user, &file_hash.to_hex())?;
        if preflight.skipped_upload {
            return Ok(preflight);
        }

        let norm_path = normalize_repo_path(repo_path);
        self.enforce_user_role(user, &norm_path, true)?;
        let _lock = self.acquire_repo_lock()?;
        let mut reg = AccessRegistry::load(&self.meta_dir)?;

        let path_exists = self.path_exists_in_head(&norm_path)?;
        if path_exists {
            let implicit_owner = self.first_author_for_path(&norm_path)?.unwrap_or_else(|| user.to_string());
            let owner = self.ensure_owner_in_registry(&mut reg, &norm_path, &implicit_owner);
            let allowed = reg
                .get(&norm_path, user)
                .map(|g| g.level.can_write())
                .unwrap_or(false);
            if !allowed {
                return Err(DeltascribeError::AccessDenied {
                    user: user.to_string(),
                    path: norm_path.clone(),
                    reason: format!(
                        "user '{user}' does not have write permission on '{norm_path}'. Hint: ask owner '{owner}' to grant write access with allow_updates('{owner}', '{user}', '{norm_path}', allow_write=True)."
                    ),
                });
            }

            let commit_msg = message
                .map(str::to_string)
                .unwrap_or_else(|| format!("Update {norm_path} by {user}"));
            let commit_id = self.commit_single_file_unlocked(&norm_path, data, user, &commit_msg)?;
            let grant = reg.get(&norm_path, user).cloned();
            reg.save(&self.meta_dir)?;

            Ok(UploadCheckResult {
                status: UploadDedupStatus::UpdatedExisting,
                skipped_upload: false,
                file_hash,
                canonical_path: Some(norm_path.clone()),
                owner: Some(owner),
                commit_id: Some(commit_id),
                grant,
                message: format!(
                    "Updated '{norm_path}' at commit {}. All users with follow_updates or read_write access now receive this update.",
                    &commit_id.to_hex()[..12]
                ),
            })
        } else {
            let commit_msg = message
                .map(str::to_string)
                .unwrap_or_else(|| format!("Upload {norm_path} by {user}"));
            let commit_id = self.commit_single_file_unlocked(&norm_path, data, user, &commit_msg)?;
            let grant = FileGrant {
                canonical_path: norm_path.clone(),
                user: user.to_string(),
                level: AccessLevel::Owner,
                pinned_commit_id: None,
                granted_by: user.to_string(),
                granted_at: now_unix_secs(),
            };
            reg.upsert(grant.clone());
            reg.save(&self.meta_dir)?;

            Ok(UploadCheckResult {
                status: UploadDedupStatus::UploadedNew,
                skipped_upload: false,
                file_hash,
                canonical_path: Some(norm_path.clone()),
                owner: Some(user.to_string()),
                commit_id: Some(commit_id),
                grant: Some(grant),
                message: format!(
                    "Uploaded new canonical file '{norm_path}' at commit {}; '{user}' is the owner.",
                    &commit_id.to_hex()[..12]
                ),
            })
        }
    }

    /// Commit a single file directly on top of `HEAD`'s tree without sweeping in unrelated staged entries.
    fn commit_single_file_unlocked(
        &self,
        norm_path: &str,
        data: &[u8],
        author: &str,
        message: &str,
    ) -> Result<ObjectId> {
        let mut head_tree = match self.head_commit_id()? {
            Some(cid) => self.get_tree(self.get_commit(cid)?.tree_id)?,
            None => Tree::default(),
        };
        let prev_snapshot = head_tree
            .entries
            .get(norm_path)
            .map(|e| self.store.get_json::<DocumentSnapshot>(e.snapshot_id))
            .transpose()?;
        let format = self
            .registry
            .detect_format(Path::new(norm_path), &data[..data.len().min(64)]);
        let codec = self.registry.codec_for(&format);
        let snapshot = codec.decompose(format.clone(), data, &self.store, prev_snapshot.as_ref())?;
        let snapshot_id = self.store.put_json(&snapshot)?;
        let entry = TreeEntry {
            path: norm_path.to_string(),
            snapshot_id,
            file_hash: ObjectId::from_bytes(data),
            file_size: data.len() as u64,
            format,
        };
        head_tree.entries.insert(norm_path.to_string(), entry.clone());
        let commit_id = self.commit_tree_unlocked(&head_tree, author, message)?;

        // Also mirror the newly committed entry into index.json without touching other staged files.
        let mut index = self.load_index()?;
        index.entries.insert(norm_path.to_string(), entry);
        self.save_index(&index)?;
        Ok(commit_id)
    }

    /// Deduplicated upload of a local file on disk (from any path) on behalf of `user`.
    pub fn upload_file_for_user(
        &self,
        user: &str,
        source_path: impl AsRef<Path>,
        repo_path: Option<&str>,
        message: Option<&str>,
    ) -> Result<UploadCheckResult> {
        let src = source_path.as_ref();
        if !src.is_file() {
            return Err(DeltascribeError::FileNotFound {
                path: src.to_path_buf(),
                hint: "pass an existing local file path to upload_file_for_user(...).".into(),
            });
        }
        let target_repo_path = match repo_path {
            Some(p) => normalize_repo_path(p),
            None => src
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| src.to_string_lossy().replace('\\', "/")),
        };
        let bytes = fs::read(src)?;
        self.upload_bytes_for_user(user, &target_repo_path, &bytes, message)
    }

    /// Set `target_user`'s access level on `canonical_path` (only an [`AccessLevel::Owner`] can call this).
    ///
    /// - [`AccessLevel::FollowUpdates`]: allow `target_user` to read all future updates/upgrades.
    /// - [`AccessLevel::ReadWrite`]: allow `target_user` to read AND push future updates/upgrades.
    /// - [`AccessLevel::Pinned`]: pin `target_user` to their current or latest commit (stops future updates).
    /// - [`AccessLevel::Owner`]: grant co-ownership.
    pub fn set_file_access(
        &self,
        owner: &str,
        target_user: &str,
        canonical_path: &str,
        level: AccessLevel,
    ) -> Result<FileGrant> {
        let norm_path = normalize_repo_path(canonical_path);
        let first_author = self.first_author_for_path(&norm_path)?.ok_or_else(|| {
            DeltascribeError::FileNotInRevision {
                rev: "HEAD".into(),
                path: norm_path.clone(),
            }
        })?;

        let mut reg = AccessRegistry::load(&self.meta_dir)?;
        let resolved_owner = self.ensure_owner_in_registry(&mut reg, &norm_path, &first_author);

        let caller_is_owner = reg
            .get(&norm_path, owner)
            .map(|g| g.level.can_manage_access())
            .unwrap_or(false);
        if !caller_is_owner {
            return Err(DeltascribeError::AccessDenied {
                user: owner.to_string(),
                path: norm_path.clone(),
                reason: format!(
                    "only an owner ('{resolved_owner}') can manage access for '{norm_path}'."
                ),
            });
        }

        if target_user == owner && level != AccessLevel::Owner {
            let owners = reg.owners_of(&norm_path);
            if owners.len() <= 1 {
                return Err(DeltascribeError::AccessDenied {
                    user: owner.to_string(),
                    path: norm_path.clone(),
                    reason: "cannot downgrade the last remaining owner of a file. Hint: assign another owner first.".into(),
                });
            }
        }

        let pinned_commit_id = if level == AccessLevel::Pinned {
            reg.get(&norm_path, target_user)
                .and_then(|g| g.pinned_commit_id)
                .or_else(|| self.latest_commit_for_path(&norm_path).ok().flatten())
                .or_else(|| self.head_commit_id().ok().flatten())
        } else {
            None
        };

        let grant = FileGrant {
            canonical_path: norm_path.clone(),
            user: target_user.to_string(),
            level,
            pinned_commit_id,
            granted_by: owner.to_string(),
            granted_at: now_unix_secs(),
        };
        reg.upsert(grant.clone());
        reg.save(&self.meta_dir)?;
        Ok(grant)
    }

    /// Convenience helper for the owner to allow `target_user` to receive all future updates/upgrades
    /// to `canonical_path` (`allow_write = false` → `FollowUpdates`, `allow_write = true` → `ReadWrite`).
    pub fn allow_updates(
        &self,
        owner: &str,
        target_user: &str,
        canonical_path: &str,
        allow_write: bool,
    ) -> Result<FileGrant> {
        let level = if allow_write {
            AccessLevel::ReadWrite
        } else {
            AccessLevel::FollowUpdates
        };
        self.set_file_access(owner, target_user, canonical_path, level)
    }

    /// Revoke `target_user`'s access to `canonical_path` (only an [`AccessLevel::Owner`] can call this).
    pub fn revoke_file_access(
        &self,
        owner: &str,
        target_user: &str,
        canonical_path: &str,
    ) -> Result<()> {
        let norm_path = normalize_repo_path(canonical_path);
        let first_author = self.first_author_for_path(&norm_path)?.ok_or_else(|| {
            DeltascribeError::FileNotInRevision {
                rev: "HEAD".into(),
                path: norm_path.clone(),
            }
        })?;

        let mut reg = AccessRegistry::load(&self.meta_dir)?;
        let resolved_owner = self.ensure_owner_in_registry(&mut reg, &norm_path, &first_author);

        let caller_is_owner = reg
            .get(&norm_path, owner)
            .map(|g| g.level.can_manage_access())
            .unwrap_or(false);
        if !caller_is_owner {
            return Err(DeltascribeError::AccessDenied {
                user: owner.to_string(),
                path: norm_path.clone(),
                reason: format!(
                    "only an owner ('{resolved_owner}') can revoke access for '{norm_path}'."
                ),
            });
        }

        if let Some(existing) = reg.get(&norm_path, target_user)
            && existing.level == AccessLevel::Owner
            && reg.owners_of(&norm_path).len() <= 1
        {
            return Err(DeltascribeError::AccessDenied {
                user: owner.to_string(),
                path: norm_path.clone(),
                reason: "cannot revoke access for the last remaining owner of a file.".into(),
            });
        }

        reg.remove(&norm_path, target_user);
        reg.save(&self.meta_dir)?;
        Ok(())
    }

    /// List all access grants for `canonical_path`.
    pub fn list_file_grants(&self, canonical_path: &str) -> Result<Vec<FileGrant>> {
        let norm_path = normalize_repo_path(canonical_path);
        let mut reg = AccessRegistry::load(&self.meta_dir)?;
        if let Some(first_author) = self.first_author_for_path(&norm_path)? {
            self.ensure_owner_in_registry(&mut reg, &norm_path, &first_author);
        }
        Ok(reg.grants_for_file(&norm_path))
    }

    /// List all files accessible to `user`, including whether newer updates are available.
    ///
    /// Uses a single commit-graph pass to resolve owners and latest commits in O(C) instead of O(F × C).
    pub fn list_user_files(&self, user: &str) -> Result<Vec<UserFileEntry>> {
        if self.enforce_user_role(user, "*", false).is_err() {
            return Ok(Vec::new());
        }
        let mut reg = AccessRegistry::load(&self.meta_dir)?;
        let (first_authors, latest_commits) = self.scan_file_first_and_latest_commits()?;

        // Ensure implicit ownership is visible for tracked files at HEAD.
        if let Ok(head_files) = self.list_files_at("HEAD") {
            for p in head_files {
                if reg.owners_of(&p).is_empty()
                    && let Some(first_author) = first_authors.get(&p)
                {
                    self.ensure_owner_in_registry(&mut reg, &p, first_author);
                }
            }
        }

        let mut out = Vec::new();
        for (path, grants) in &reg.files {
            if let Some(grant) = grants.get(user) {
                let owner = reg
                    .owners_of(path)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| grant.granted_by.clone());
                let latest_commit_id = latest_commits.get(path).copied();
                let update_available = match (grant.level, grant.pinned_commit_id, latest_commit_id)
                {
                    (AccessLevel::Pinned, Some(pinned), Some(latest)) => pinned != latest,
                    _ => false,
                };
                out.push(UserFileEntry {
                    canonical_path: path.clone(),
                    owner,
                    level: grant.level,
                    pinned_commit_id: grant.pinned_commit_id,
                    latest_commit_id,
                    update_available,
                    can_read_latest: grant.level.can_follow_updates(),
                    can_write: grant.level.can_write(),
                });
            }
        }
        Ok(out)
    }

    /// Single-pass walk over the commit history returning `(first_author_by_path, latest_touch_commit_by_path)`.
    fn scan_file_first_and_latest_commits(
        &self,
    ) -> Result<(HashMap<String, String>, HashMap<String, ObjectId>)> {
        let mut first_authors: HashMap<String, String> = HashMap::new();
        let mut latest_commits: HashMap<String, ObjectId> = HashMap::new();
        let mut latest_hashes: HashMap<String, ObjectId> = HashMap::new();
        let mut finalized_latest: HashSet<String> = HashSet::new();

        let mut cur = self.head_commit_id()?;
        let mut visited = HashSet::new();
        while let Some(cid) = cur {
            if !visited.insert(cid) {
                break;
            }
            let commit = self.get_commit(cid)?;
            let tree = self.get_tree(commit.tree_id)?;
            for (path, entry) in &tree.entries {
                first_authors.insert(path.clone(), commit.author.clone());
                if !finalized_latest.contains(path) {
                    match latest_hashes.get(path) {
                        None => {
                            latest_hashes.insert(path.clone(), entry.file_hash);
                            latest_commits.insert(path.clone(), cid);
                        }
                        Some(&h) if h == entry.file_hash => {
                            latest_commits.insert(path.clone(), cid);
                        }
                        Some(_) => {
                            finalized_latest.insert(path.clone());
                        }
                    }
                }
            }
            cur = commit.parents.first().copied();
        }
        Ok((first_authors, latest_commits))
    }

    /// Read `canonical_path` on behalf of `user`, enforcing their access level:
    /// - `Pinned`: returns the exact pinned version (or errors if a different revision is requested).
    /// - `FollowUpdates` / `ReadWrite` / `Owner`: returns `HEAD` (latest update) or any requested revision.
    pub fn read_file_for_user(
        &self,
        user: &str,
        canonical_path: &str,
        rev: Option<&str>,
    ) -> Result<Vec<u8>> {
        let norm_path = normalize_repo_path(canonical_path);
        self.enforce_user_role(user, &norm_path, false)?;
        let grant = self.resolve_user_grant(user, &norm_path)?;

        match grant.level {
            AccessLevel::Pinned => {
                let pinned = grant.pinned_commit_id.ok_or_else(|| {
                    DeltascribeError::AccessDenied {
                        user: user.to_string(),
                        path: norm_path.clone(),
                        reason: "pinned grant has no commit id.".into(),
                    }
                })?;
                if let Some(requested_rev) = rev {
                    let resolved = self.resolve_rev(requested_rev)?;
                    if resolved != pinned {
                        let owner = self
                            .list_file_grants(&norm_path)?
                            .into_iter()
                            .find(|g| g.level == AccessLevel::Owner)
                            .map(|g| g.user)
                            .unwrap_or_else(|| "owner".into());
                        return Err(DeltascribeError::AccessDenied {
                            user: user.to_string(),
                            path: norm_path.clone(),
                            reason: format!(
                                "user '{user}' is pinned to commit {} and cannot access revision '{requested_rev}'. Hint: ask owner '{owner}' to allow future updates via allow_updates('{owner}', '{user}', '{norm_path}', allow_write=False).",
                                &pinned.to_hex()[..12]
                            ),
                        });
                    }
                }
                self.read_file_at(&pinned.to_hex(), &norm_path)
            }
            AccessLevel::Owner | AccessLevel::FollowUpdates | AccessLevel::ReadWrite => {
                self.read_file_at(rev.unwrap_or("HEAD"), &norm_path)
            }
        }
    }

    /// List versions of `canonical_path` visible to `user`:
    /// - `Pinned`: only their pinned commit version.
    /// - `FollowUpdates` / `ReadWrite` / `Owner`: full version history including all updates.
    pub fn list_versions_for_user(
        &self,
        user: &str,
        canonical_path: &str,
    ) -> Result<FileVersionsView> {
        let norm_path = normalize_repo_path(canonical_path);
        self.enforce_user_role(user, &norm_path, false)?;
        let grant = self.resolve_user_grant(user, &norm_path)?;
        let views = self.list_versions(Some(&[norm_path.as_str()]), None)?;
        let mut view = views
            .into_iter()
            .next()
            .ok_or_else(|| DeltascribeError::FileNotInRevision {
                rev: "HEAD".into(),
                path: norm_path.clone(),
            })?;

        if grant.level == AccessLevel::Pinned
            && let Some(pinned) = grant.pinned_commit_id
        {
            view.versions.retain(|v| v.commit_id == pinned);
        }
        Ok(view)
    }

    fn resolve_user_grant(&self, user: &str, norm_path: &str) -> Result<FileGrant> {
        let mut reg = AccessRegistry::load(&self.meta_dir)?;
        if let Some(first_author) = self.first_author_for_path(norm_path)? {
            self.ensure_owner_in_registry(&mut reg, norm_path, &first_author);
        }
        reg.get(norm_path, user)
            .cloned()
            .ok_or_else(|| DeltascribeError::AccessDenied {
                user: user.to_string(),
                path: norm_path.to_string(),
                reason: format!(
                    "user '{user}' does not have access to '{norm_path}'. Hint: ask the file owner to grant access with set_file_access() or allow_updates()."
                ),
            })
    }

    fn ensure_owner_in_registry(
        &self,
        reg: &mut AccessRegistry,
        norm_path: &str,
        fallback_owner: &str,
    ) -> String {
        if let Some(existing_owner) = reg.owners_of(norm_path).into_iter().next() {
            return existing_owner;
        }
        let grant = FileGrant {
            canonical_path: norm_path.to_string(),
            user: fallback_owner.to_string(),
            level: AccessLevel::Owner,
            pinned_commit_id: None,
            granted_by: fallback_owner.to_string(),
            granted_at: now_unix_secs(),
        };
        reg.upsert(grant);
        fallback_owner.to_string()
    }

    fn path_exists_in_head(&self, norm_path: &str) -> Result<bool> {
        let Some(head_id) = self.head_commit_id()? else {
            return Ok(false);
        };
        let commit = self.get_commit(head_id)?;
        let tree = self.get_tree(commit.tree_id)?;
        Ok(tree.entries.contains_key(norm_path))
    }

    fn first_author_for_path(&self, norm_path: &str) -> Result<Option<String>> {
        let mut cur = self.head_commit_id()?;
        let mut visited = HashSet::new();
        let mut first_author: Option<String> = None;

        while let Some(cid) = cur {
            if !visited.insert(cid) {
                break;
            }
            let commit = self.get_commit(cid)?;
            let tree = self.get_tree(commit.tree_id)?;
            if tree.entries.contains_key(norm_path) {
                first_author = Some(commit.author.clone());
            }
            cur = commit.parents.first().copied();
        }
        Ok(first_author)
    }

    fn latest_commit_for_path(&self, norm_path: &str) -> Result<Option<ObjectId>> {
        let mut cur = self.head_commit_id()?;
        let mut visited = HashSet::new();
        let mut prev_hash: Option<ObjectId> = None;
        let mut last_touch: Option<ObjectId> = None;

        // Walk newest-first; the first commit where the file's hash differs from its parent
        // (or the earliest commit containing it) is the latest commit that touched it.
        while let Some(cid) = cur {
            if !visited.insert(cid) {
                break;
            }
            let commit = self.get_commit(cid)?;
            let tree = self.get_tree(commit.tree_id)?;
            if let Some(entry) = tree.entries.get(norm_path) {
                match prev_hash {
                    None => {
                        prev_hash = Some(entry.file_hash);
                        last_touch = Some(cid);
                    }
                    Some(h) if h == entry.file_hash => {
                        last_touch = Some(cid);
                    }
                    Some(_) => {
                        return Ok(last_touch);
                    }
                }
            } else if prev_hash.is_some() {
                return Ok(last_touch);
            }
            cur = commit.parents.first().copied();
        }
        Ok(last_touch)
    }

    fn find_canonical_by_fingerprint(
        &self,
        file_hash: ObjectId,
    ) -> Result<Option<(String, ObjectId, String)>> {
        let hex = file_hash.to_hex();
        if let Ok(mut indexed) = self.find_by_fingerprint(&hex)
            && !indexed.is_empty()
        {
            // Earliest commit that introduced these bytes (canonical path + original uploader).
            indexed.sort_by_key(|v| v.timestamp);
            let first = &indexed[0];
            return Ok(Some((
                first.path.clone(),
                first.commit_id,
                first.author.clone(),
            )));
        }

        // Fallback walk when MetadataStore is NoopMetadataStore.
        let mut cur = self.head_commit_id()?;
        let mut visited = HashSet::new();
        let mut earliest: Option<(String, ObjectId, String)> = None;

        while let Some(cid) = cur {
            if !visited.insert(cid) {
                break;
            }
            let commit = self.get_commit(cid)?;
            let tree = self.get_tree(commit.tree_id)?;
            for (path, entry) in &tree.entries {
                if entry.file_hash == file_hash {
                    earliest = Some((path.clone(), cid, commit.author.clone()));
                    break;
                }
            }
            cur = commit.parents.first().copied();
        }
        Ok(earliest)
    }

    // ---- Encrypted User Store, Roles & API Keys ----

    /// Create a new user in the encrypted user store (`.deltascribe/users.enc`).
    ///
    /// - `role`: [`UserRole::None`] (no file access), [`UserRole::Read`] (read-only), or [`UserRole::Edit`] (read + edit).
    /// - `password`: hashed using salted iterated BLAKE3 KDF before encrypting at rest.
    pub fn create_user(
        &self,
        user_id: &str,
        username: &str,
        password: &str,
        role: UserRole,
        is_admin: bool,
    ) -> Result<UserInfo> {
        let uid = user_id.trim();
        if uid.is_empty() {
            return Err(DeltascribeError::InvalidRevision(
                "user_id cannot be empty.".into(),
            ));
        }
        let mut reg = UserRegistry::load(&self.meta_dir, self.auth_master_key.as_ref())?;
        if reg.users.contains_key(uid) {
            return Err(DeltascribeError::RefAlreadyExists(format!("user:{uid}")));
        }
        let now = now_unix_secs();
        let record = UserRecord {
            user_id: uid.to_string(),
            username: username.trim().to_string(),
            password_hash: hash_password(password)?,
            role,
            is_admin,
            disabled: false,
            api_keys: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        let info = UserInfo::from(&record);
        reg.users.insert(uid.to_string(), record);
        reg.save(&self.meta_dir, self.auth_master_key.as_ref())?;
        Ok(info)
    }

    /// Retrieve public profile & roles for `user_id` (never exposes password/key hashes).
    pub fn get_user(&self, user_id: &str) -> Result<UserInfo> {
        let reg = UserRegistry::load(&self.meta_dir, self.auth_master_key.as_ref())?;
        reg.users
            .get(user_id)
            .map(UserInfo::from)
            .ok_or_else(|| DeltascribeError::RefNotFound(format!("user:{user_id}")))
    }

    /// List all users in the encrypted user store.
    pub fn list_users(&self) -> Result<Vec<UserInfo>> {
        let reg = UserRegistry::load(&self.meta_dir, self.auth_master_key.as_ref())?;
        Ok(reg.users.values().map(UserInfo::from).collect())
    }

    /// Update `user_id`'s role (`None`, `Read`, or `Edit`).
    pub fn set_user_role(&self, user_id: &str, role: UserRole) -> Result<UserInfo> {
        let mut reg = UserRegistry::load(&self.meta_dir, self.auth_master_key.as_ref())?;
        let user = reg
            .users
            .get_mut(user_id)
            .ok_or_else(|| DeltascribeError::RefNotFound(format!("user:{user_id}")))?;
        user.role = role;
        user.updated_at = now_unix_secs();
        let info = UserInfo::from(&*user);
        reg.save(&self.meta_dir, self.auth_master_key.as_ref())?;
        Ok(info)
    }

    /// Update `user_id`'s password (re-hashed & re-encrypted at rest).
    pub fn set_user_password(&self, user_id: &str, new_password: &str) -> Result<()> {
        let mut reg = UserRegistry::load(&self.meta_dir, self.auth_master_key.as_ref())?;
        let user = reg
            .users
            .get_mut(user_id)
            .ok_or_else(|| DeltascribeError::RefNotFound(format!("user:{user_id}")))?;
        user.password_hash = hash_password(new_password)?;
        user.updated_at = now_unix_secs();
        reg.save(&self.meta_dir, self.auth_master_key.as_ref())?;
        Ok(())
    }

    /// Enable or disable a user account.
    pub fn set_user_disabled(&self, user_id: &str, disabled: bool) -> Result<UserInfo> {
        let mut reg = UserRegistry::load(&self.meta_dir, self.auth_master_key.as_ref())?;
        let user = reg
            .users
            .get_mut(user_id)
            .ok_or_else(|| DeltascribeError::RefNotFound(format!("user:{user_id}")))?;
        user.disabled = disabled;
        user.updated_at = now_unix_secs();
        let info = UserInfo::from(&*user);
        reg.save(&self.meta_dir, self.auth_master_key.as_ref())?;
        Ok(info)
    }

    /// Delete a user from the encrypted user store.
    pub fn delete_user(&self, user_id: &str) -> Result<()> {
        let mut reg = UserRegistry::load(&self.meta_dir, self.auth_master_key.as_ref())?;
        if reg.users.remove(user_id).is_none() {
            return Err(DeltascribeError::RefNotFound(format!("user:{user_id}")));
        }
        reg.save(&self.meta_dir, self.auth_master_key.as_ref())?;
        Ok(())
    }

    /// Verify a user's password in constant time.
    pub fn verify_password(&self, user_id: &str, password: &str) -> Result<UserInfo> {
        let reg = UserRegistry::load(&self.meta_dir, self.auth_master_key.as_ref())?;
        let user = reg.users.get(user_id).ok_or_else(|| DeltascribeError::AccessDenied {
            user: user_id.to_string(),
            path: "auth".into(),
            reason: "invalid user_id or password.".into(),
        })?;
        if user.disabled {
            return Err(DeltascribeError::AccessDenied {
                user: user_id.to_string(),
                path: "auth".into(),
                reason: "user account is disabled.".into(),
            });
        }
        if !verify_password_hash(password, &user.password_hash) {
            return Err(DeltascribeError::AccessDenied {
                user: user_id.to_string(),
                path: "auth".into(),
                reason: "invalid user_id or password.".into(),
            });
        }
        Ok(UserInfo::from(user))
    }

    /// Mint a new encrypted API key for `user_id` (no expiration; plaintext `api_key` returned once).
    pub fn create_api_key(&self, user_id: &str, label: &str) -> Result<CreatedApiKey> {
        self.create_api_key_with_ttl(user_id, label, None)
    }

    /// Mint a new encrypted API key for `user_id` with an optional TTL in seconds (`expires_at`).
    pub fn create_api_key_with_ttl(
        &self,
        user_id: &str,
        label: &str,
        ttl_secs: Option<u64>,
    ) -> Result<CreatedApiKey> {
        let mut reg = UserRegistry::load(&self.meta_dir, self.auth_master_key.as_ref())?;
        let user = reg
            .users
            .get_mut(user_id)
            .ok_or_else(|| DeltascribeError::RefNotFound(format!("user:{user_id}")))?;
        let (created, record) = generate_api_key(user_id, label, ttl_secs)?;
        user.api_keys.push(record);
        user.updated_at = now_unix_secs();
        reg.save(&self.meta_dir, self.auth_master_key.as_ref())?;
        Ok(created)
    }

    /// Revoke a specific API key belonging to `user_id`.
    pub fn revoke_api_key(&self, user_id: &str, key_id: &str) -> Result<()> {
        let mut reg = UserRegistry::load(&self.meta_dir, self.auth_master_key.as_ref())?;
        let user = reg
            .users
            .get_mut(user_id)
            .ok_or_else(|| DeltascribeError::RefNotFound(format!("user:{user_id}")))?;
        let key = user
            .api_keys
            .iter_mut()
            .find(|k| k.key_id == key_id)
            .ok_or_else(|| DeltascribeError::RefNotFound(format!("api_key:{key_id}")))?;
        key.revoked = true;
        user.updated_at = now_unix_secs();
        reg.save(&self.meta_dir, self.auth_master_key.as_ref())?;
        Ok(())
    }

    /// Authenticate a `(user_id, api_key)` pair in constant time.
    ///
    /// Both `user_id` AND `api_key` must match an active, non-revoked key for that user,
    /// and the user must not be disabled.
    pub fn authenticate_api_key(&self, user_id: &str, api_key: &str) -> Result<UserInfo> {
        let reg = UserRegistry::load(&self.meta_dir, self.auth_master_key.as_ref())?;
        let user = reg.users.get(user_id).ok_or_else(|| DeltascribeError::AccessDenied {
            user: user_id.to_string(),
            path: "auth".into(),
            reason: "invalid user_id or API key. Hint: send both X-User-Id and X-API-Key headers.".into(),
        })?;
        if user.disabled {
            return Err(DeltascribeError::AccessDenied {
                user: user_id.to_string(),
                path: "auth".into(),
                reason: "user account is disabled.".into(),
            });
        }
        let now = now_unix_secs();
        let candidate_hash = hash_api_key(api_key);
        let matched = user.api_keys.iter().any(|k| {
            !k.revoked
                && k.expires_at.map(|exp| now < exp).unwrap_or(true)
                && ct_eq(k.key_hash.as_bytes(), candidate_hash.as_bytes())
        });
        if !matched {
            return Err(DeltascribeError::AccessDenied {
                user: user_id.to_string(),
                path: "auth".into(),
                reason: "invalid, expired, or revoked API key for this user_id.".into(),
            });
        }
        Ok(UserInfo::from(user))
    }

    fn enforce_user_role(&self, user_id: &str, path: &str, require_edit: bool) -> Result<()> {
        let reg = UserRegistry::load(&self.meta_dir, self.auth_master_key.as_ref())?;
        if reg.is_empty() {
            // Standalone library mode without registered users.
            return Ok(());
        }
        let user = reg.users.get(user_id).ok_or_else(|| DeltascribeError::AccessDenied {
            user: user_id.to_string(),
            path: path.to_string(),
            reason: format!(
                "user '{user_id}' is not registered in the user store. Hint: register the user with create_user(...) and assign role 'read' or 'edit'."
            ),
        })?;
        if user.disabled {
            return Err(DeltascribeError::AccessDenied {
                user: user_id.to_string(),
                path: path.to_string(),
                reason: format!("user '{user_id}' is disabled."),
            });
        }
        if !user.role.can_read() {
            return Err(DeltascribeError::AccessDenied {
                user: user_id.to_string(),
                path: path.to_string(),
                reason: format!(
                    "user '{user_id}' has role 'none' and cannot access any files. Hint: assign role 'read' or 'edit' via set_user_role('{user_id}', ...)."
                ),
            });
        }
        if require_edit && !user.role.can_edit() {
            return Err(DeltascribeError::AccessDenied {
                user: user_id.to_string(),
                path: path.to_string(),
                reason: format!(
                    "user '{user_id}' has role 'read' which does not allow editing or uploading files. Hint: assign role 'edit' via set_user_role('{user_id}', 'edit')."
                ),
            });
        }
        Ok(())
    }

    // ---- Internal helpers ----

    fn head_commit_id(&self) -> Result<Option<ObjectId>> {
        let head = fs::read_to_string(self.meta_dir.join("HEAD"))?;
        let trimmed = head.trim();
        if let Some(ref_rel) = trimmed.strip_prefix("ref: ") {
            let ref_path = self.meta_dir.join(ref_rel);
            if !ref_path.is_file() {
                return Ok(None);
            }
            let hex = fs::read_to_string(ref_path)?;
            Ok(Some(ObjectId::from_hex(&hex)?))
        } else if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(ObjectId::from_hex(trimmed)?))
        }
    }

    /// Acquire an exclusive cross-process repository lock on `.deltascribe/repo.lock`.
    fn acquire_repo_lock(&self) -> Result<fs::File> {
        let lock_path = self.meta_dir.join("repo.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        file.lock()?;
        Ok(file)
    }

    fn read_ref_file(&self, rel: &str) -> Result<Option<ObjectId>> {
        let p = self.meta_dir.join(rel);
        if !p.is_file() {
            return Ok(None);
        }
        Ok(Some(ObjectId::from_hex(&fs::read_to_string(p)?)?))
    }

    fn advance_head(&self, commit_id: ObjectId) -> Result<()> {
        let head = fs::read_to_string(self.meta_dir.join("HEAD"))?;
        let trimmed = head.trim();
        let target = if let Some(ref_rel) = trimmed.strip_prefix("ref: ") {
            let ref_path = self.meta_dir.join(ref_rel);
            if let Some(parent) = ref_path.parent() {
                fs::create_dir_all(parent)?;
            }
            ref_path
        } else {
            self.meta_dir.join("HEAD")
        };
        atomic_write(&target, format!("{}\n", commit_id.to_hex()).as_bytes())?;
        Ok(())
    }

    fn load_index(&self) -> Result<Tree> {
        let path = self.meta_dir.join("index.json");
        if !path.is_file() {
            return Ok(Tree::default());
        }
        let bytes = fs::read(path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn save_index(&self, tree: &Tree) -> Result<()> {
        let path = self.meta_dir.join("index.json");
        atomic_write(&path, &serde_json::to_vec_pretty(tree)?)?;
        Ok(())
    }

    fn find_previous_snapshot(
        &self,
        norm_path: &str,
        index: &Tree,
    ) -> Result<Option<DocumentSnapshot>> {
        if let Some(entry) = index.entries.get(norm_path) {
            return Ok(Some(self.store.get_json(entry.snapshot_id)?));
        }
        if let Some(head_id) = self.head_commit_id()? {
            let commit = self.get_commit(head_id)?;
            let tree = self.get_tree(commit.tree_id)?;
            if let Some(entry) = tree.entries.get(norm_path) {
                return Ok(Some(self.store.get_json(entry.snapshot_id)?));
            }
        }
        Ok(None)
    }

    fn normalize_path(&self, path: &Path) -> Result<(String, PathBuf)> {
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workdir.join(path)
        };
        let abs = lexical_normalize(&joined);
        let norm_workdir = lexical_normalize(&self.workdir);
        let rel = abs.strip_prefix(&norm_workdir).map_err(|_| {
            DeltascribeError::PathOutsideRepo {
                path: abs.clone(),
                workdir: self.workdir.clone(),
            }
        })?;
        Ok((normalize_repo_path(&rel.to_string_lossy()), abs))
    }
}

fn validate_ref_name(name: &str) -> Result<()> {
    let n = name.trim();
    if n.is_empty()
        || n.contains("..")
        || n.starts_with('/')
        || n.ends_with('/')
        || n.contains('\\')
        || n.contains('\0')
        || n.contains(':')
    {
        return Err(DeltascribeError::InvalidRevision(format!(
            "invalid ref/tag name '{name}'. Hint: avoid '..', '\\', ':', or leading/trailing '/'."
        )));
    }
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let fname = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".into());
    let tmp = parent.join(format!(".{fname}.{}.tmp", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn normalize_repo_path(p: &str) -> String {
    let cleaned = p.replace('\\', "/");
    let parts: Vec<&str> = cleaned
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != "." && *seg != ".." && !seg.contains(':'))
        .collect();
    parts.join("/")
}

fn list_refs_in(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    if !dir.is_dir() {
        return Ok(names);
    }
    collect_refs_recursive(dir, dir, &mut names)?;
    names.sort();
    Ok(names)
}

fn collect_refs_recursive(root: &Path, current: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_refs_recursive(root, &path, out)?;
        } else if entry.file_type()?.is_file()
            && let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
    }
    Ok(())
}

/// Standalone helper to compute a format-aware semantic diff between two in-memory
/// documents without needing an existing repository.
pub fn diff_documents_in_memory(
    format: DocumentFormat,
    old_bytes: &[u8],
    new_bytes: &[u8],
) -> Result<DocumentDiff> {
    let tmp = tempfile::TempDir::new()?;
    let store = ObjectStore::new(tmp.path().to_path_buf());
    store.init()?;
    let registry = CodecRegistry::with_builtins();
    let codec = registry.codec_for(&format);
    let old_snap = codec.decompose(format.clone(), old_bytes, &store, None)?;
    let new_snap = codec.decompose(format, new_bytes, &store, Some(&old_snap))?;
    codec.diff(&old_snap, &new_snap, &store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn repo_lifecycle_status_remove_tags_and_errors() {
        let dir = TempDir::new().unwrap();
        assert!(Repository::open(dir.path()).is_err());

        let repo = Repository::init(dir.path()).unwrap();
        assert!(Repository::init(dir.path()).is_err());
        assert!(repo.commit("Alice", "empty").is_err());

        // Stage, check status, commit
        let file_path = dir.path().join("notes.txt");
        fs::write(&file_path, b"hello v1\n").unwrap();
        repo.stage_file("notes.txt").unwrap();
        let st = repo.status().unwrap();
        assert_eq!(st.staged, vec![("notes.txt".into(), ChangeKind::Added)]);

        let c1 = repo.commit("Alice", "Initial").unwrap();
        assert!(repo.commit("Alice", "no-op").is_err());
        assert_eq!(repo.list_files_at("HEAD").unwrap(), vec!["notes.txt".to_string()]);

        // Modify in workdir without staging -> detected in status
        fs::write(&file_path, b"hello v2\n").unwrap();
        let st2 = repo.status().unwrap();
        assert_eq!(st2.modified_in_workdir, vec!["notes.txt".to_string()]);

        // Stage & commit v2, diff_revisions
        repo.stage_file("notes.txt").unwrap();
        let c2 = repo.commit("Alice", "Update").unwrap();
        let rev_diffs = repo.diff_revisions(&c1.to_hex(), &c2.to_hex()).unwrap();
        assert_eq!(rev_diffs.len(), 1);
        assert_eq!(rev_diffs[0].kind, ChangeKind::Modified);

        // Tags & branch deletion guards
        repo.create_tag("rel-1", Some(&c1.to_hex())).unwrap();
        assert!(repo.create_tag("rel-1", None).is_err());
        assert_eq!(repo.list_tags().unwrap(), vec!["rel-1".to_string()]);
        repo.delete_tag("rel-1").unwrap();
        assert!(repo.list_tags().unwrap().is_empty());
        assert!(repo.delete_branch("main").is_err());

        // Remove file and commit
        repo.remove_file("notes.txt").unwrap();
        let c3 = repo.commit("Alice", "Remove notes").unwrap();
        assert!(repo.list_files_at(&c3.to_hex()).unwrap().is_empty());
        assert!(repo.read_file_at(&c3.to_hex(), "notes.txt").is_err());

        // HEAD~N past root errors cleanly
        assert!(repo.resolve_rev("HEAD~99").is_err());

        // In-memory diff helper
        let mem = diff_documents_in_memory(DocumentFormat::Binary, b"a\n", b"b\n").unwrap();
        assert!(!mem.identical);
    }
}
