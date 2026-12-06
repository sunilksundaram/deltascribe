use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::delta::{decode_delta, encode_delta};
use crate::error::{DeltascribeError, Result};
use crate::hash::ObjectId;

const OBJ_MAGIC: &[u8; 4] = b"DSO1";
const KIND_ZSTD_RAW: u8 = 0x01;
const KIND_ZSTD_DELTA: u8 = 0x02;

const PACK_MAGIC: &[u8; 4] = b"DSPK";
const IDX_MAGIC: &[u8; 4] = b"DSIX";
const PACK_VERSION: u32 = 1;
const IDX_HEADER_LEN: usize = 12;
const IDX_ENTRY_LEN: usize = 48; // 32 (id) + 8 (offset) + 8 (len)

/// Maximum number of delta hops allowed before storing a fresh full compressed object.
/// Keeps random-access checkout latency strictly bounded.
const MAX_DELTA_CHAIN_DEPTH: u8 = 16;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Summary returned by [`crate::Repository::gc`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    /// Total reachable objects retained.
    pub reachable_objects: usize,
    /// Unreachable/orphaned objects permanently pruned.
    pub pruned_objects: usize,
    /// Reachable objects written into a compact packfile.
    pub packed_objects: usize,
    /// Object store disk size before GC (bytes).
    pub bytes_before: u64,
    /// Object store disk size after GC (bytes).
    pub bytes_after: u64,
}

/// Pluggable binary object storage backend for [`ObjectStore`].
///
/// By default [`ObjectStore`] stores loose objects and `.dspk` packfiles on the
/// local filesystem (`.deltascribe/objects/`). Implement this trait to back
/// `deltascribe` with Amazon S3, Google Cloud Storage, Azure Blob Storage,
/// Cloudflare R2, or any custom blob service.
pub trait BlobBackend: Send + Sync {
    /// Human-readable backend name (e.g. `"s3"`, `"gcs"`, `"memory"`).
    fn backend_name(&self) -> &str;

    /// Check whether raw encoded object `id` exists.
    fn exists(&self, id: ObjectId) -> bool;

    /// Fetch raw encoded object bytes (`DSO1...`), or `Ok(None)` if absent.
    fn get_raw(&self, id: ObjectId) -> Result<Option<Vec<u8>>>;

    /// Store raw encoded object bytes (`DSO1...`) under `id`.
    fn put_raw(&self, id: ObjectId, bytes: &[u8]) -> Result<()>;

    /// Delete raw object `id` (used during `gc`). Returns `true` if deleted.
    fn delete_raw(&self, id: ObjectId) -> Result<bool>;

    /// List all stored `(ObjectId, stored_byte_len)` pairs (used by `stats`, `gc`, and short hashes).
    fn list_ids(&self) -> Result<Vec<(ObjectId, u64)>>;
}

/// Built-in thread-safe in-memory [`BlobBackend`] (useful for ephemeral workers,
/// serverless RAG pipelines, tests, and as a reference for S3/GCS adapters).
#[derive(Debug, Default)]
pub struct MemoryBlobBackend {
    objects: Mutex<HashMap<ObjectId, Vec<u8>>>,
}

impl MemoryBlobBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

impl BlobBackend for MemoryBlobBackend {
    fn backend_name(&self) -> &str {
        "memory"
    }

    fn exists(&self, id: ObjectId) -> bool {
        self.objects
            .lock()
            .map(|m| m.contains_key(&id))
            .unwrap_or(false)
    }

    fn get_raw(&self, id: ObjectId) -> Result<Option<Vec<u8>>> {
        let map = self.objects.lock().map_err(|e| DeltascribeError::Delta(e.to_string()))?;
        Ok(map.get(&id).cloned())
    }

    fn put_raw(&self, id: ObjectId, bytes: &[u8]) -> Result<()> {
        let mut map = self.objects.lock().map_err(|e| DeltascribeError::Delta(e.to_string()))?;
        map.entry(id).or_insert_with(|| bytes.to_vec());
        Ok(())
    }

    fn delete_raw(&self, id: ObjectId) -> Result<bool> {
        let mut map = self.objects.lock().map_err(|e| DeltascribeError::Delta(e.to_string()))?;
        Ok(map.remove(&id).is_some())
    }

    fn list_ids(&self) -> Result<Vec<(ObjectId, u64)>> {
        let map = self.objects.lock().map_err(|e| DeltascribeError::Delta(e.to_string()))?;
        Ok(map.iter().map(|(&id, v)| (id, v.len() as u64)).collect())
    }
}

/// Content-addressed object store under `.deltascribe/objects/`, or backed by a
/// custom [`BlobBackend`] (e.g. S3, GCS, Azure Blob, or [`MemoryBlobBackend`]).
type PackIndexEntries = Vec<(ObjectId, u64, u64)>;

#[derive(Clone)]
pub struct ObjectStore {
    root: PathBuf,
    remote: Option<Arc<dyn BlobBackend>>,
    pack_index_cache: Arc<RwLock<HashMap<PathBuf, Arc<PackIndexEntries>>>>,
}

impl std::fmt::Debug for ObjectStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectStore")
            .field("root", &self.root)
            .field("backend", &self.backend_name())
            .finish()
    }
}

impl ObjectStore {
    /// Open or prepare a local filesystem object store at `root` (e.g. `.deltascribe/objects`).
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            remote: None,
            pack_index_cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Create an object store backed by a custom [`BlobBackend`] (e.g. S3, GCS, or [`MemoryBlobBackend`]).
    pub fn with_backend(backend: Arc<dyn BlobBackend>) -> Self {
        Self {
            root: PathBuf::new(),
            remote: Some(backend),
            pack_index_cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Return the active blob storage backend name (`"filesystem"` or custom backend name).
    pub fn backend_name(&self) -> &str {
        match &self.remote {
            Some(b) => b.backend_name(),
            None => "filesystem",
        }
    }

    /// Ensure the object store root directory exists (no-op for custom remote backends).
    pub fn init(&self) -> Result<()> {
        if self.remote.is_none() {
            fs::create_dir_all(&self.root)?;
        }
        Ok(())
    }

    /// Return the path on disk for a loose `ObjectId` (`objects/ab/cdef...`).
    pub fn object_path(&self, id: ObjectId) -> PathBuf {
        let hex = id.to_hex();
        self.root.join(&hex[..2]).join(&hex[2..])
    }

    /// Return the packfile directory (`objects/pack`).
    pub fn pack_dir(&self) -> PathBuf {
        self.root.join("pack")
    }

    /// Check whether an object exists in the store (loose, packed, or remote backend).
    pub fn exists(&self, id: ObjectId) -> bool {
        if let Some(remote) = &self.remote {
            return remote.exists(id);
        }
        if self.object_path(id).is_file() {
            return true;
        }
        self.find_in_packs(id).ok().flatten().is_some()
    }

    /// Store raw bytes, optionally delta-compressing against `base_hint`.
    /// Returns the content-addressed [`ObjectId`].
    pub fn put_blob(&self, data: &[u8], base_hint: Option<ObjectId>) -> Result<ObjectId> {
        let id = ObjectId::from_bytes(data);
        if self.exists(id) {
            return Ok(id);
        }

        let zstd_raw = zstd::bulk::compress(data, 3)
            .map_err(|e| DeltascribeError::Delta(format!("zstd compress failed: {e}")))?;

        let mut chosen_payload: Option<Vec<u8>> = None;
        if let Some(base_id) = base_hint
            && base_id != id
            && self.exists(base_id)
            && let Ok(base_depth) = self.chain_depth(base_id)
            && base_depth < MAX_DELTA_CHAIN_DEPTH
            && let Ok(base_bytes) = self.get_blob(base_id)
            && let Ok(delta_bytes) = encode_delta(&base_bytes, data)
            && delta_bytes.len() + 33 < zstd_raw.len()
        {
            let mut buf = Vec::with_capacity(4 + 1 + 32 + 1 + delta_bytes.len());
            buf.extend_from_slice(OBJ_MAGIC);
            buf.push(KIND_ZSTD_DELTA);
            buf.extend_from_slice(base_id.as_bytes());
            buf.push(base_depth + 1);
            buf.extend_from_slice(&delta_bytes);
            chosen_payload = Some(buf);
        }

        let final_bytes = match chosen_payload {
            Some(buf) => buf,
            None => {
                let mut buf = Vec::with_capacity(4 + 1 + zstd_raw.len());
                buf.extend_from_slice(OBJ_MAGIC);
                buf.push(KIND_ZSTD_RAW);
                buf.extend_from_slice(&zstd_raw);
                buf
            }
        };

        self.write_atomic(id, &final_bytes)?;
        Ok(id)
    }

    /// Retrieve and verify raw bytes for `id`, transparently resolving packfiles and delta chains.
    pub fn get_blob(&self, id: ObjectId) -> Result<Vec<u8>> {
        let mut delta_stack: Vec<Vec<u8>> = Vec::new();
        let mut current_id = id;
        let mut hops = 0usize;

        let mut base_bytes = loop {
            if hops > (MAX_DELTA_CHAIN_DEPTH as usize + 4) {
                return Err(DeltascribeError::CorruptedObject {
                    id,
                    reason: "delta chain cycle or depth exceeded".into(),
                });
            }
            hops += 1;

            let raw = self.read_raw_object(current_id)?;
            if raw.len() < 5 || &raw[..4] != OBJ_MAGIC {
                return Err(DeltascribeError::CorruptedObject {
                    id: current_id,
                    reason: "invalid object magic".into(),
                });
            }

            match raw[4] {
                KIND_ZSTD_RAW => {
                    let decoded = zstd::stream::decode_all(&raw[5..]).map_err(|e| {
                        DeltascribeError::CorruptedObject {
                            id: current_id,
                            reason: format!("zstd decode failed: {e}"),
                        }
                    })?;
                    break decoded;
                }
                KIND_ZSTD_DELTA => {
                    if raw.len() < 38 {
                        return Err(DeltascribeError::CorruptedObject {
                            id: current_id,
                            reason: "truncated delta header".into(),
                        });
                    }
                    let mut base_arr = [0u8; 32];
                    base_arr.copy_from_slice(&raw[5..37]);
                    let base_id = ObjectId::from_raw(base_arr);
                    delta_stack.push(raw[38..].to_vec());
                    current_id = base_id;
                }
                other => {
                    return Err(DeltascribeError::CorruptedObject {
                        id: current_id,
                        reason: format!("unknown object kind: {other:#x}"),
                    });
                }
            }
        };

        for delta in delta_stack.into_iter().rev() {
            base_bytes = decode_delta(&base_bytes, &delta)?;
        }

        let actual = ObjectId::from_bytes(&base_bytes);
        if actual != id {
            return Err(DeltascribeError::IntegrityMismatch {
                expected: id,
                actual,
            });
        }

        Ok(base_bytes)
    }

    /// Return the delta base `ObjectId` if `id` is stored as a delta, or `None` if raw.
    pub fn delta_base(&self, id: ObjectId) -> Result<Option<ObjectId>> {
        let raw = self.read_raw_object(id)?;
        if raw.len() >= 38 && &raw[..4] == OBJ_MAGIC && raw[4] == KIND_ZSTD_DELTA {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&raw[5..37]);
            return Ok(Some(ObjectId::from_raw(arr)));
        }
        Ok(None)
    }

    /// Serialize a structured object as canonical JSON and store it.
    pub fn put_json<T: Serialize>(&self, value: &T) -> Result<ObjectId> {
        let bytes = serde_json::to_vec(value)?;
        self.put_blob(&bytes, None)
    }

    /// Load and deserialize a structured JSON object.
    pub fn get_json<T: DeserializeOwned>(&self, id: ObjectId) -> Result<T> {
        let bytes = self.get_blob(id)?;
        let value = serde_json::from_slice(&bytes)?;
        Ok(value)
    }

    /// Find all `ObjectId`s (loose, packed, or remote) whose hex representation starts with `prefix`.
    pub fn find_by_prefix(&self, prefix_lower: &str) -> Result<Vec<ObjectId>> {
        if let Some(remote) = &self.remote {
            let matches = remote
                .list_ids()?
                .into_iter()
                .map(|(id, _)| id)
                .filter(|id| id.to_hex().starts_with(prefix_lower))
                .collect();
            return Ok(matches);
        }
        let mut matches = HashSet::new();

        // 1. Loose objects
        if prefix_lower.len() >= 2 && prefix_lower.is_ascii() {
            let shard_dir = self.root.join(&prefix_lower[..2]);
            if shard_dir.is_dir() {
                let rest = &prefix_lower[2..];
                for entry in fs::read_dir(shard_dir)? {
                    let entry = entry?;
                    let fname = entry.file_name().to_string_lossy().into_owned();
                    if fname.starts_with(rest) && !fname.ends_with(".tmp") {
                        let full_hex = format!("{}{}", &prefix_lower[..2], fname);
                        if let Ok(id) = ObjectId::from_hex(&full_hex) {
                            matches.insert(id);
                        }
                    }
                }
            }
        }

        // 2. Packfile indexes
        for (idx_path, _) in self.list_pack_pairs()? {
            if let Ok(entries) = read_pack_index(&idx_path) {
                for (id, _, _) in entries {
                    if id.to_hex().starts_with(prefix_lower) {
                        matches.insert(id);
                    }
                }
            }
        }

        Ok(matches.into_iter().collect())
    }

    /// Return the total object count and on-disk byte size across loose objects, packfiles, or remote backend.
    pub fn disk_usage(&self) -> Result<(usize, u64)> {
        if let Some(remote) = &self.remote {
            let items = remote.list_ids()?;
            let count = items.len();
            let bytes: u64 = items.into_iter().map(|(_, sz)| sz).sum();
            return Ok((count, bytes));
        }
        let mut unique_ids = HashSet::new();
        let mut total_bytes = 0u64;
        if !self.root.exists() {
            return Ok((0, 0));
        }

        // Loose objects
        for (id, path) in self.list_loose_objects()? {
            unique_ids.insert(id);
            total_bytes += fs::metadata(path)?.len();
        }

        // Packfiles (.idx + .dspk)
        for (idx_path, pack_path) in self.list_pack_pairs()? {
            total_bytes += fs::metadata(&idx_path)?.len();
            total_bytes += fs::metadata(&pack_path)?.len();
            if let Ok(entries) = read_pack_index(&idx_path) {
                for (id, _, _) in entries {
                    unique_ids.insert(id);
                }
            }
        }

        Ok((unique_ids.len(), total_bytes))
    }

    /// Prune unreachable objects and optionally compact all reachable objects into a single packfile.
    pub fn compact_and_prune(
        &self,
        reachable: &HashSet<ObjectId>,
        pack: bool,
    ) -> Result<GcReport> {
        let (_, bytes_before) = self.disk_usage()?;

        if let Some(remote) = &self.remote {
            let existing = remote.list_ids()?;
            let mut pruned_objects = 0usize;
            for (id, _) in existing {
                if !reachable.contains(&id) && remote.delete_raw(id)? {
                    pruned_objects += 1;
                }
            }
            let (_, bytes_after) = self.disk_usage()?;
            return Ok(GcReport {
                reachable_objects: reachable.len(),
                pruned_objects,
                packed_objects: 0,
                bytes_before,
                bytes_after,
            });
        }

        let loose = self.list_loose_objects()?;
        let old_packs = self.list_pack_pairs()?;

        // Gather all currently stored unique IDs to compute pruned count.
        let mut all_existing = HashSet::new();
        for (id, _) in &loose {
            all_existing.insert(*id);
        }
        for (idx_path, _) in &old_packs {
            if let Ok(entries) = read_pack_index(idx_path) {
                for (id, _, _) in entries {
                    all_existing.insert(id);
                }
            }
        }

        let pruned_objects = all_existing.difference(reachable).count();
        let mut packed_objects = 0usize;

        if pack {
            // Stream reachable objects one-by-one into a new packfile (O(largest single object) RAM).
            let mut to_pack: Vec<ObjectId> = reachable
                .iter()
                .copied()
                .filter(|id| self.exists(*id))
                .collect();
            to_pack.sort();

            let new_pack_stem = if !to_pack.is_empty() {
                packed_objects = to_pack.len();
                Some(self.write_packfile_streaming(&to_pack)?)
            } else {
                None
            };

            // Remove old packfiles (except the newly written one).
            for (idx_path, pack_path) in &old_packs {
                let is_new = new_pack_stem
                    .as_ref()
                    .map(|s| idx_path.file_stem().and_then(|f| f.to_str()) == Some(s.as_str()))
                    .unwrap_or(false);
                if !is_new {
                    let _ = fs::remove_file(idx_path);
                    let _ = fs::remove_file(pack_path);
                }
            }

            // Remove all loose objects (reachable ones are now packed; unreachable ones are pruned).
            for (_, path) in loose {
                let _ = fs::remove_file(path);
            }
            self.cleanup_empty_shard_dirs()?;
            if let Ok(mut cache) = self.pack_index_cache.write() {
                cache.clear();
            }
        } else {
            // Prune unreachable loose objects only; if old packs contain unreachable objects, repack reachable ones.
            for (id, path) in loose {
                if !reachable.contains(&id) {
                    let _ = fs::remove_file(path);
                }
            }
            self.cleanup_empty_shard_dirs()?;

            let mut packs_have_garbage = false;
            let mut packed_reachable_ids: HashSet<ObjectId> = HashSet::new();
            for (idx_path, _) in &old_packs {
                if let Ok(entries) = read_pack_index(idx_path) {
                    for (id, _, _) in entries {
                        if !reachable.contains(&id) {
                            packs_have_garbage = true;
                        } else {
                            packed_reachable_ids.insert(id);
                        }
                    }
                }
            }
            if packs_have_garbage {
                let mut sorted: Vec<ObjectId> = packed_reachable_ids.into_iter().collect();
                sorted.sort();
                let new_stem = if !sorted.is_empty() {
                    packed_objects = sorted.len();
                    Some(self.write_packfile_streaming(&sorted)?)
                } else {
                    None
                };
                for (idx_path, pack_path) in &old_packs {
                    let is_new = new_stem
                        .as_ref()
                        .map(|s| idx_path.file_stem().and_then(|f| f.to_str()) == Some(s.as_str()))
                        .unwrap_or(false);
                    if !is_new {
                        let _ = fs::remove_file(idx_path);
                        let _ = fs::remove_file(pack_path);
                    }
                }
                if let Ok(mut cache) = self.pack_index_cache.write() {
                    cache.clear();
                }
            }
        }

        let (_, bytes_after) = self.disk_usage()?;
        Ok(GcReport {
            reachable_objects: reachable.len(),
            pruned_objects,
            packed_objects,
            bytes_before,
            bytes_after,
        })
    }

    // ---- Internal helpers ----

    fn read_raw_object(&self, id: ObjectId) -> Result<Vec<u8>> {
        if let Some(remote) = &self.remote {
            return remote
                .get_raw(id)?
                .ok_or(DeltascribeError::ObjectNotFound(id));
        }
        let loose_path = self.object_path(id);
        if loose_path.is_file() {
            return Ok(fs::read(loose_path)?);
        }
        if let Some((pack_path, offset, len)) = self.find_in_packs(id)? {
            let mut f = File::open(pack_path)?;
            f.seek(SeekFrom::Start(offset))?;
            let mut buf = vec![0u8; len as usize];
            f.read_exact(&mut buf)?;
            return Ok(buf);
        }
        Err(DeltascribeError::ObjectNotFound(id))
    }

    fn chain_depth(&self, id: ObjectId) -> Result<u8> {
        let raw = self.read_raw_object(id)?;
        if raw.len() < 5 || &raw[..4] != OBJ_MAGIC {
            return Err(DeltascribeError::CorruptedObject {
                id,
                reason: "invalid object magic".into(),
            });
        }
        match raw[4] {
            KIND_ZSTD_RAW => Ok(0),
            KIND_ZSTD_DELTA => {
                if raw.len() < 38 {
                    return Err(DeltascribeError::CorruptedObject {
                        id,
                        reason: "truncated delta header".into(),
                    });
                }
                Ok(raw[37])
            }
            other => Err(DeltascribeError::CorruptedObject {
                id,
                reason: format!("unknown object kind: {other:#x}"),
            }),
        }
    }

    fn write_atomic(&self, id: ObjectId, bytes: &[u8]) -> Result<()> {
        if let Some(remote) = &self.remote {
            return remote.put_raw(id, bytes);
        }
        let dest = self.object_path(id);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!("{}.{}.{}.tmp", id.short_hex(), std::process::id(), seq);
        let tmp_path = dest
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(tmp_name);
        fs::write(&tmp_path, bytes)?;
        if dest.exists() {
            let _ = fs::remove_file(&tmp_path);
            return Ok(());
        }
        if let Err(e) = fs::rename(&tmp_path, &dest) {
            let _ = fs::remove_file(&tmp_path);
            if !dest.exists() {
                return Err(e.into());
            }
        }
        Ok(())
    }

    fn list_loose_objects(&self) -> Result<Vec<(ObjectId, PathBuf)>> {
        let mut out = Vec::new();
        if !self.root.exists() {
            return Ok(out);
        }
        for shard in fs::read_dir(&self.root)? {
            let shard = shard?;
            if !shard.file_type()?.is_dir() {
                continue;
            }
            let shard_name = shard.file_name().to_string_lossy().into_owned();
            if shard_name.len() != 2 || !shard_name.chars().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }
            for entry in fs::read_dir(shard.path())? {
                let entry = entry?;
                if entry.file_type()?.is_file() {
                    let fname = entry.file_name().to_string_lossy().into_owned();
                    if !fname.ends_with(".tmp") {
                        let full_hex = format!("{shard_name}{fname}");
                        if let Ok(id) = ObjectId::from_hex(&full_hex) {
                            out.push((id, entry.path()));
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    fn cleanup_empty_shard_dirs(&self) -> Result<()> {
        if !self.root.exists() {
            return Ok(());
        }
        for shard in fs::read_dir(&self.root)? {
            let shard = shard?;
            if shard.file_type()?.is_dir() {
                let name = shard.file_name().to_string_lossy().into_owned();
                if name.len() == 2
                    && name.chars().all(|c| c.is_ascii_hexdigit())
                    && fs::read_dir(shard.path())?.next().is_none()
                {
                    let _ = fs::remove_dir(shard.path());
                }
            }
        }
        Ok(())
    }

    fn list_pack_pairs(&self) -> Result<Vec<(PathBuf, PathBuf)>> {
        let dir = self.pack_dir();
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut pairs = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("idx") {
                let pack_path = path.with_extension("dspk");
                if pack_path.is_file() {
                    pairs.push((path, pack_path));
                }
            }
        }
        Ok(pairs)
    }

    fn cached_pack_index(&self, idx_path: &Path) -> Result<Arc<PackIndexEntries>> {
        if let Ok(cache) = self.pack_index_cache.read()
            && let Some(entries) = cache.get(idx_path)
        {
            return Ok(Arc::clone(entries));
        }
        let parsed = Arc::new(read_pack_index(idx_path)?);
        if let Ok(mut cache) = self.pack_index_cache.write() {
            cache.insert(idx_path.to_path_buf(), Arc::clone(&parsed));
        }
        Ok(parsed)
    }

    fn find_in_packs(&self, id: ObjectId) -> Result<Option<(PathBuf, u64, u64)>> {
        for (idx_path, pack_path) in self.list_pack_pairs()? {
            if let Ok(entries) = self.cached_pack_index(&idx_path)
                && let Ok(pos) = entries.binary_search_by_key(&id, |e| e.0)
            {
                let (_, offset, len) = entries[pos];
                return Ok(Some((pack_path, offset, len)));
            }
        }
        Ok(None)
    }

    /// Stream sorted objects one-by-one into a packfile (`pack-<hash>.dspk` + `pack-<hash>.idx`)
    /// without buffering the entire repository in memory.
    fn write_packfile_streaming(&self, sorted_ids: &[ObjectId]) -> Result<String> {
        let dir = self.pack_dir();
        fs::create_dir_all(&dir)?;

        let count_u32 = u32::try_from(sorted_ids.len())
            .map_err(|_| DeltascribeError::Delta("packfile object count exceeds u32::MAX".into()))?;
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_pack = dir.join(format!(".pack.{seq}.dspk.tmp"));
        let tmp_idx = dir.join(format!(".pack.{seq}.idx.tmp"));

        let mut hasher = blake3::Hasher::new();
        let mut idx_buf = Vec::with_capacity(IDX_HEADER_LEN + sorted_ids.len() * IDX_ENTRY_LEN);
        idx_buf.extend_from_slice(IDX_MAGIC);
        idx_buf.extend_from_slice(&PACK_VERSION.to_le_bytes());
        idx_buf.extend_from_slice(&count_u32.to_le_bytes());

        let mut offset: u64 = 0;
        {
            let mut writer = BufWriter::new(File::create(&tmp_pack)?);
            let mut hdr = Vec::with_capacity(12);
            hdr.extend_from_slice(PACK_MAGIC);
            hdr.extend_from_slice(&PACK_VERSION.to_le_bytes());
            hdr.extend_from_slice(&count_u32.to_le_bytes());
            writer.write_all(&hdr)?;
            hasher.update(&hdr);
            offset += hdr.len() as u64;

            for &id in sorted_ids {
                let payload = self.read_raw_object(id)?;
                let len = payload.len() as u64;
                writer.write_all(&payload)?;
                hasher.update(&payload);

                idx_buf.extend_from_slice(id.as_bytes());
                idx_buf.extend_from_slice(&offset.to_le_bytes());
                idx_buf.extend_from_slice(&len.to_le_bytes());
                offset = offset
                    .checked_add(len)
                    .ok_or_else(|| DeltascribeError::Delta("packfile offset overflow".into()))?;
            }
            writer.flush()?;
        }

        let pack_hash = ObjectId::from_raw(*hasher.finalize().as_bytes());
        let stem = format!("pack-{}", pack_hash.short_hex());
        let pack_path = dir.join(format!("{stem}.dspk"));
        let idx_path = dir.join(format!("{stem}.idx"));

        {
            let mut f = File::create(&tmp_idx)?;
            f.write_all(&idx_buf)?;
        }
        if !pack_path.exists() {
            fs::rename(&tmp_pack, &pack_path)?;
        } else {
            let _ = fs::remove_file(&tmp_pack);
        }
        if !idx_path.exists() {
            fs::rename(&tmp_idx, &idx_path)?;
        } else {
            let _ = fs::remove_file(&tmp_idx);
        }

        Ok(stem)
    }
}

fn read_pack_index(idx_path: &Path) -> Result<Vec<(ObjectId, u64, u64)>> {
    let bytes = fs::read(idx_path)?;
    if bytes.len() < IDX_HEADER_LEN || &bytes[..4] != IDX_MAGIC {
        return Err(DeltascribeError::Delta("invalid pack index header".into()));
    }
    let count = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if bytes.len() < IDX_HEADER_LEN + count * IDX_ENTRY_LEN {
        return Err(DeltascribeError::Delta("truncated pack index".into()));
    }
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let base = IDX_HEADER_LEN + i * IDX_ENTRY_LEN;
        let mut id_bytes = [0u8; 32];
        id_bytes.copy_from_slice(&bytes[base..base + 32]);
        let offset = u64::from_le_bytes(bytes[base + 32..base + 40].try_into().unwrap());
        let len = u64::from_le_bytes(bytes[base + 40..base + 48].try_into().unwrap());
        entries.push((ObjectId::from_raw(id_bytes), offset, len));
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn store_put_get_delta_chain_and_pack() {
        let tmp = TempDir::new().unwrap();
        let store = ObjectStore::new(tmp.path().join("objects"));
        store.init().unwrap();

        let v1 = b"The quick brown fox jumps over the lazy dog. ".repeat(200);
        let mut v2 = v1.clone();
        v2.splice(500..510, b"DELTA_EDIT".iter().copied());
        let mut v3 = v2.clone();
        v3.splice(1000..1010, b"SECOND_MOD".iter().copied());
        let orphan = b"Unreachable orphan payload".repeat(50);

        let id1 = store.put_blob(&v1, None).unwrap();
        let id2 = store.put_blob(&v2, Some(id1)).unwrap();
        let id3 = store.put_blob(&v3, Some(id2)).unwrap();
        let id_orphan = store.put_blob(&orphan, None).unwrap();

        // Deduplicating put returns same id
        assert_eq!(store.put_blob(&v1, None).unwrap(), id1);
        assert!(store.exists(id1));
        assert_eq!(store.get_blob(id1).unwrap(), v1);
        assert_eq!(store.get_blob(id2).unwrap(), v2);
        assert_eq!(store.get_blob(id3).unwrap(), v3);
        assert_eq!(store.delta_base(id2).unwrap(), Some(id1));

        // Prefix lookup
        let found = store.find_by_prefix(&id3.short_hex()).unwrap();
        assert_eq!(found, vec![id3]);

        // Missing object errors cleanly
        let missing = ObjectId::from_bytes(b"does-not-exist");
        assert!(!store.exists(missing));
        assert!(store.get_blob(missing).is_err());

        // Compact into packfile, pruning orphan
        let reachable: HashSet<ObjectId> = [id1, id2, id3].into_iter().collect();
        let report = store.compact_and_prune(&reachable, true).unwrap();
        assert_eq!(report.pruned_objects, 1);
        assert_eq!(report.packed_objects, 3);
        assert!(!store.exists(id_orphan));

        // Verify all 3 objects (including delta chain) still read cleanly from packfile
        assert_eq!(store.get_blob(id1).unwrap(), v1);
        assert_eq!(store.get_blob(id2).unwrap(), v2);
        assert_eq!(store.get_blob(id3).unwrap(), v3);
        assert_eq!(store.find_by_prefix(&id2.short_hex()).unwrap(), vec![id2]);

        // Prune without packing (pack = false)
        let id4 = store.put_blob(b"temp-loose", None).unwrap();
        let report2 = store.compact_and_prune(&reachable, false).unwrap();
        assert_eq!(report2.pruned_objects, 1);
        assert!(!store.exists(id4));
    }
}
