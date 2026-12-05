use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::codec::CodecRegistry;
use crate::db::{ChangeQuery, FileQuery, IndexedChange, IndexedFileVersion, MetadataStore};
use crate::diff::{ChangeKind, CommitChangeLog, DocumentDiff, FileDiff, FileHistoryEntry};
use crate::error::{DeltascribeError, Result};
use crate::hash::ObjectId;
use crate::model::{
    Commit, DocumentFormat, DocumentSnapshot, RepoStats, SegmentEncoding, Tree, TreeEntry,
};
use crate::store::{BlobBackend, GcReport, ObjectStore};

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
        })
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

    /// Compute the BLAKE3 fingerprint of any file on disk (for use with [`Repository::find_by_fingerprint`]).
    pub fn fingerprint_file(path: impl AsRef<Path>) -> Result<ObjectId> {
        let bytes = fs::read(path)?;
        Ok(ObjectId::from_bytes(&bytes))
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
        let index = self.load_index()?;
        let tree_id = self.store.put_json(&index)?;

        let head_commit_id = self.head_commit_id()?;
        let parent_tree = if let Some(parent_id) = head_commit_id {
            let parent = self.get_commit(parent_id)?;
            if parent.tree_id == tree_id {
                return Err(DeltascribeError::NothingToCommit);
            }
            Some(self.get_tree(parent.tree_id)?)
        } else {
            if index.entries.is_empty() {
                return Err(DeltascribeError::NothingToCommit);
            }
            None
        };

        // Compute and persist the structured CommitChangeLog alongside this commit.
        let files = self.diff_trees(parent_tree.as_ref(), &index)?;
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
            .record_commit(commit_id, &commit, &index, &changelog)?;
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
    pub fn history_of(
        &self,
        repo_path: &str,
        start_rev: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<FileHistoryEntry>> {
        let norm_path = normalize_repo_path(repo_path);
        let commits = self.log(start_rev, None)?;
        let mut history = Vec::new();

        for (commit_id, commit) in commits {
            let log = self.changelog(&commit_id.to_hex())?;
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
        fs::write(ref_path, format!("{}\n", target_id.to_hex()))?;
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
        fs::write(ref_path, format!("{}\n", target_id.to_hex()))?;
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
            if let Ok(id) = self.resolve_rev(&b) {
                commit_queue.push_back(id);
            }
        }
        for t in self.list_tags()? {
            if let Ok(id) = self.resolve_rev(&t) {
                commit_queue.push_back(id);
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

        // Handle `base~N` ancestry syntax (e.g. HEAD~1, main~2).
        if let Some((base, steps_str)) = rev.rsplit_once('~')
            && let Ok(steps) = steps_str.parse::<usize>() {
                let mut current = self.resolve_rev(base)?;
                for _ in 0..steps {
                    let commit = self.get_commit(current)?;
                    current = *commit.parents.first().ok_or_else(|| {
                        DeltascribeError::InvalidRevision(format!(
                            "'{rev}' walks past root commit"
                        ))
                    })?;
                }
                return Ok(current);
            }

        if rev == "HEAD" {
            return self
                .head_commit_id()?
                .ok_or_else(|| DeltascribeError::RefNotFound("HEAD".into()));
        }

        // Branch ref
        let branch_path = self.meta_dir.join("refs").join("heads").join(rev);
        if branch_path.is_file() {
            return ObjectId::from_hex(&fs::read_to_string(branch_path)?);
        }

        // Tag ref
        let tag_path = self.meta_dir.join("refs").join("tags").join(rev);
        if tag_path.is_file() {
            return ObjectId::from_hex(&fs::read_to_string(tag_path)?);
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

    fn advance_head(&self, commit_id: ObjectId) -> Result<()> {
        let head = fs::read_to_string(self.meta_dir.join("HEAD"))?;
        let trimmed = head.trim();
        if let Some(ref_rel) = trimmed.strip_prefix("ref: ") {
            let ref_path = self.meta_dir.join(ref_rel);
            if let Some(parent) = ref_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(ref_path, format!("{}\n", commit_id.to_hex()))?;
        } else {
            fs::write(
                self.meta_dir.join("HEAD"),
                format!("{}\n", commit_id.to_hex()),
            )?;
        }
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
        fs::write(path, serde_json::to_vec_pretty(tree)?)?;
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
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workdir.join(path)
        };
        let rel = abs
            .strip_prefix(&self.workdir)
            .map_err(|_| DeltascribeError::PathOutsideRepo(abs.clone()))?;
        Ok((normalize_repo_path(&rel.to_string_lossy()), abs))
    }
}

fn normalize_repo_path(p: &str) -> String {
    p.replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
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
