use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::error::{DeltascribeError, Result};
use crate::hash::ObjectId;
use crate::model::{DocumentFormat, DocumentSnapshot, Tree, TreeEntry};
use crate::repo::Repository;

/// Options controlling parallel bulk ingestion from a directory or byte streams.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestOptions {
    /// Commit author name/email.
    pub author: String,
    /// Optional commit message (auto-generated if `None`).
    pub message: Option<String>,
    /// Automatically commit after parallel staging (default: `true`).
    pub commit: bool,
    /// Optional repo-level tag applied to the commit (e.g. `"v0.0.1"`).
    pub tag: Option<String>,
    /// Optional file-specific / subset tags: `tag_name -> list of repo paths`.
    #[serde(default)]
    pub file_tags: BTreeMap<String, Vec<String>>,
    /// Optional path prefix inside the repository (e.g. `"imports/batch1"`).
    pub prefix: Option<String>,
    /// Maximum parallel worker threads (`None` = use all available CPU cores).
    pub max_workers: Option<usize>,
    /// Recurse into subdirectories when ingesting a folder (default: `true`).
    pub recursive: bool,
    /// Stop and return an error on the first failed file instead of collecting errors (default: `false`).
    pub fail_fast: bool,
}

impl Default for IngestOptions {
    fn default() -> Self {
        Self {
            author: "deltascribe".into(),
            message: None,
            commit: true,
            tag: None,
            file_tags: BTreeMap::new(),
            prefix: None,
            max_workers: None,
            recursive: true,
            fail_fast: false,
        }
    }
}

/// Real-time progress snapshot emitted during parallel ingestion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IngestProgress {
    pub total_files: usize,
    pub processed_files: usize,
    pub succeeded_files: usize,
    pub skipped_unchanged: usize,
    pub failed_files: usize,
    pub total_bytes_read: u64,
    pub current_file: String,
    pub percent: f64,
    pub elapsed_ms: u64,
}

/// Non-fatal per-file error recorded during bulk ingestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestError {
    pub path: String,
    pub message: String,
}

/// Comprehensive summary and statistics returned after parallel ingestion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IngestReport {
    /// Resulting commit ID if `commit == true` and changes were committed.
    pub commit_id: Option<ObjectId>,
    pub total_files: usize,
    pub succeeded_files: usize,
    pub skipped_unchanged: usize,
    pub failed_files: usize,
    /// Total uncompressed input bytes processed across all files.
    pub total_input_bytes: u64,
    /// Net new compressed/deduplicated bytes written to the object store during this ingest.
    pub stored_bytes_delta: u64,
    /// Total object store size on disk after ingestion.
    pub total_stored_bytes: u64,
    /// Space savings ratio for this batch (`1.0 - stored_bytes_delta / total_input_bytes`).
    pub dedup_savings_ratio: f64,
    pub elapsed_ms: u64,
    pub throughput_mb_per_sec: f64,
    /// All repo-level and file-level tags created during this ingest.
    pub tags_created: Vec<String>,
    /// Per-file errors encountered (empty if all files succeeded).
    pub errors: Vec<IngestError>,
}

/// A single target inside a file-level tag (`.deltascribe/refs/file_tags/<tag>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTagTarget {
    pub path: String,
    pub commit_id: ObjectId,
    pub snapshot_id: ObjectId,
    pub file_hash: ObjectId,
    pub file_size: u64,
    pub format: DocumentFormat,
}

/// A named file-level tag pointing to one or more specific files at specific commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTag {
    pub name: String,
    pub created_at: u64,
    pub targets: Vec<FileTagTarget>,
}

/// A single available version of a document (similar to an entry in Linux `update-alternatives`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileVersionAlternative {
    /// 1-based selection index (1 = newest version).
    pub selection: usize,
    pub commit_id: ObjectId,
    pub short_id: String,
    /// `true` if this commit's version matches the currently checked-out `HEAD`.
    pub is_current: bool,
    pub author: String,
    pub timestamp: u64,
    pub message: String,
    pub file_hash: ObjectId,
    pub file_size: u64,
    /// Commit-level tags pointing to this version (e.g. `v0.0.1`).
    pub repo_tags: Vec<String>,
    /// File-specific tags pointing to this file at this commit (e.g. `legal-approved`).
    pub file_tags: Vec<String>,
}

/// All available versions and tags for a single document (Linux `update-alternatives` style).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileVersionsView {
    pub path: String,
    pub format: DocumentFormat,
    pub current_commit: Option<ObjectId>,
    pub versions: Vec<FileVersionAlternative>,
}

impl FileVersionsView {
    /// Render a human-readable Linux `update-alternatives`-style table of all versions and tags.
    pub fn format_alternatives_table(&self) -> String {
        let mut out = format!("File: {} ({})\n", self.path, self.format.as_str());
        out.push_str(
            "  Sel  Commit        Size        Tags                          Author      Message\n",
        );
        out.push_str(
            "-------------------------------------------------------------------------------------------\n",
        );
        for v in &self.versions {
            let marker = if v.is_current { "*" } else { " " };
            let mut all_tags = v.repo_tags.clone();
            all_tags.extend(v.file_tags.iter().cloned());
            let tags_str = if all_tags.is_empty() {
                "-".to_string()
            } else {
                format!("[{}]", all_tags.join(", "))
            };
            out.push_str(&format!(
                "{marker} {:<3}  {:<12}  {:<10}  {:<28}  {:<10}  {}\n",
                v.selection,
                v.short_id,
                format_bytes(v.file_size),
                tags_str,
                v.author,
                v.message
            ));
        }
        out
    }
}

fn format_bytes(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MiB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{:.1} KiB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

/// Internal source unit for parallel ingestion (either a disk file or an in-memory byte stream).
pub(crate) enum IngestItem {
    File { repo_path: String, abs_path: PathBuf },
    Bytes { repo_path: String, data: Vec<u8> },
}

impl IngestItem {
    fn repo_path(&self) -> &str {
        match self {
            Self::File { repo_path, .. } => repo_path,
            Self::Bytes { repo_path, .. } => repo_path,
        }
    }
}

enum WorkerOutcome {
    Staged(TreeEntry, u64),
    SkippedUnchanged(u64),
    Failed(IngestError),
}

/// Recursively collect files from `source_dir`, skipping `.deltascribe` and `.git`.
pub(crate) fn collect_directory_items(
    source_dir: &Path,
    prefix: Option<&str>,
    recursive: bool,
) -> Result<Vec<IngestItem>> {
    if !source_dir.is_dir() {
        return Err(DeltascribeError::FileNotFound {
            path: source_dir.to_path_buf(),
            hint: "pass an existing local directory path to ingest_directory(...).".into(),
        });
    }
    let mut items = Vec::new();
    walk_dir_collect(source_dir, source_dir, prefix, recursive, &mut items)?;
    items.sort_by(|a, b| a.repo_path().cmp(b.repo_path()));
    Ok(items)
}

fn walk_dir_collect(
    root: &Path,
    current: &Path,
    prefix: Option<&str>,
    recursive: bool,
    out: &mut Vec<IngestItem>,
) -> Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".deltascribe" || name == ".git" {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_dir() {
            if recursive {
                walk_dir_collect(root, &path, prefix, recursive, out)?;
            }
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let repo_path = match prefix {
                Some(p) if !p.trim_matches('/').is_empty() => {
                    format!("{}/{}", p.trim_matches('/'), rel.trim_start_matches('/'))
                }
                _ => rel.trim_start_matches('/').to_string(),
            };
            out.push(IngestItem::File {
                repo_path,
                abs_path: path,
            });
        }
    }
    Ok(())
}

/// Execute parallel ingestion of `items` into `repo` across all CPU cores (or `max_workers`).
pub(crate) fn run_parallel_ingest<F>(
    repo: &Repository,
    items: Vec<IngestItem>,
    options: &IngestOptions,
    on_progress: Option<&F>,
) -> Result<IngestReport>
where
    F: Fn(&IngestProgress) + Send + Sync,
{
    let start = Instant::now();
    let (_, stored_before) = repo.store().disk_usage()?;
    let total_files = items.len();

    // Preload current index and ONLY previous snapshots for paths in this batch.
    let mut index = repo.load_index_for_ingest()?;
    let prev_map = preload_previous_snapshots(repo, &index, &items);

    let processed = Arc::new(AtomicUsize::new(0));
    let succeeded = Arc::new(AtomicUsize::new(0));
    let skipped = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let bytes_read = Arc::new(AtomicU64::new(0));

    let store = repo.store().clone();
    let registry = repo.registry().clone();

    let process_one = |item: IngestItem| -> WorkerOutcome {
        let repo_path = item.repo_path().to_string();
        let data_res = match item {
            IngestItem::File { abs_path, .. } => fs::read(&abs_path).map_err(DeltascribeError::Io),
            IngestItem::Bytes { data, .. } => Ok(data),
        };

        let outcome = match data_res {
            Err(e) => WorkerOutcome::Failed(IngestError {
                path: repo_path.clone(),
                message: e.to_string(),
            }),
            Ok(data) => {
                let len = data.len() as u64;
                let file_hash = ObjectId::from_bytes(&data);
                if let Some((existing_hash, _)) = prev_map.get(&repo_path)
                    && *existing_hash == file_hash
                {
                    WorkerOutcome::SkippedUnchanged(len)
                } else {
                    let prev_snap = prev_map.get(&repo_path).and_then(|(_, s)| s.as_ref());
                    let format =
                        registry.detect_format(Path::new(&repo_path), &data[..data.len().min(64)]);
                    let codec = registry.codec_for(&format);
                    match codec
                        .decompose(format.clone(), &data, &store, prev_snap)
                        .and_then(|snap| {
                            let snapshot_id = store.put_json(&snap)?;
                            Ok(TreeEntry {
                                path: repo_path.clone(),
                                snapshot_id,
                                file_hash,
                                file_size: len,
                                format,
                            })
                        }) {
                        Ok(entry) => WorkerOutcome::Staged(entry, len),
                        Err(e) => WorkerOutcome::Failed(IngestError {
                            path: repo_path.clone(),
                            message: e.to_string(),
                        }),
                    }
                }
            }
        };

        let p = processed.fetch_add(1, Ordering::Relaxed) + 1;
        let (s, sk, f, br) = match &outcome {
            WorkerOutcome::Staged(_, len) => (
                succeeded.fetch_add(1, Ordering::Relaxed) + 1,
                skipped.load(Ordering::Relaxed),
                failed.load(Ordering::Relaxed),
                bytes_read.fetch_add(*len, Ordering::Relaxed) + *len,
            ),
            WorkerOutcome::SkippedUnchanged(len) => (
                succeeded.load(Ordering::Relaxed),
                skipped.fetch_add(1, Ordering::Relaxed) + 1,
                failed.load(Ordering::Relaxed),
                bytes_read.fetch_add(*len, Ordering::Relaxed) + *len,
            ),
            WorkerOutcome::Failed(_) => (
                succeeded.load(Ordering::Relaxed),
                skipped.load(Ordering::Relaxed),
                failed.fetch_add(1, Ordering::Relaxed) + 1,
                bytes_read.load(Ordering::Relaxed),
            ),
        };

        if let Some(cb) = on_progress {
            let pct = if total_files > 0 {
                (p as f64 / total_files as f64) * 100.0
            } else {
                100.0
            };
            cb(&IngestProgress {
                total_files,
                processed_files: p,
                succeeded_files: s,
                skipped_unchanged: sk,
                failed_files: f,
                total_bytes_read: br,
                current_file: repo_path,
                percent: pct,
                elapsed_ms: start.elapsed().as_millis() as u64,
            });
        }

        outcome
    };

    let outcomes: Vec<WorkerOutcome> = if let Some(workers) = options.max_workers {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers.max(1))
            .build()
            .map_err(|e| DeltascribeError::Delta(format!("thread pool error: {e}")))?;
        pool.install(|| items.into_par_iter().map(process_one).collect())
    } else {
        items.into_par_iter().map(process_one).collect()
    };

    let mut errors = Vec::new();
    let mut staged_count = 0usize;
    let mut skipped_count = 0usize;
    let mut total_input_bytes = 0u64;

    for outcome in outcomes {
        match outcome {
            WorkerOutcome::Staged(entry, len) => {
                total_input_bytes += len;
                staged_count += 1;
                index.entries.insert(entry.path.clone(), entry);
            }
            WorkerOutcome::SkippedUnchanged(len) => {
                total_input_bytes += len;
                skipped_count += 1;
            }
            WorkerOutcome::Failed(err) => {
                if options.fail_fast {
                    return Err(DeltascribeError::Codec {
                        codec: "ingest".into(),
                        message: format!("{}: {}", err.path, err.message),
                    });
                }
                errors.push(err);
            }
        }
    }

    if staged_count > 0 {
        repo.save_index_for_ingest(&index)?;
    }

    let mut commit_id = None;
    if options.commit {
        let msg = options.message.clone().unwrap_or_else(|| {
            format!(
                "Ingest {staged_count} file(s) ({skipped_count} unchanged, {} error(s))",
                errors.len()
            )
        });
        match repo.commit(&options.author, msg) {
            Ok(cid) => commit_id = Some(cid),
            Err(DeltascribeError::NothingToCommit) => {
                commit_id = repo.resolve_rev("HEAD").ok();
            }
            Err(e) => return Err(e),
        }
    }

    let mut tags_created = Vec::new();
    if let Some(tag_name) = &options.tag {
        let target_hex = commit_id.map(|c| c.to_hex());
        repo.create_tag(tag_name, target_hex.as_deref())?;
        tags_created.push(tag_name.clone());
    }

    let tag_rev = commit_id
        .map(|c| c.to_hex())
        .unwrap_or_else(|| "HEAD".to_string());
    for (tag_name, paths) in &options.file_tags {
        if !paths.is_empty() {
            let path_refs: Vec<&str> = paths.iter().map(|s| s.as_str()).collect();
            repo.tag_files(tag_name, &path_refs, Some(&tag_rev))?;
            tags_created.push(format!("file:{tag_name}"));
        }
    }

    let (_, total_stored_bytes) = repo.store().disk_usage()?;
    let stored_bytes_delta = total_stored_bytes.saturating_sub(stored_before);
    let elapsed_ms = start.elapsed().as_millis() as u64;
    let dedup_savings_ratio = if total_input_bytes > 0 {
        1.0 - (stored_bytes_delta as f64 / total_input_bytes as f64)
    } else {
        0.0
    };
    let throughput_mb_per_sec = if elapsed_ms > 0 {
        (total_input_bytes as f64 / (1024.0 * 1024.0)) / (elapsed_ms as f64 / 1000.0)
    } else {
        0.0
    };

    Ok(IngestReport {
        commit_id,
        total_files,
        succeeded_files: staged_count,
        skipped_unchanged: skipped_count,
        failed_files: errors.len(),
        total_input_bytes,
        stored_bytes_delta,
        total_stored_bytes,
        dedup_savings_ratio,
        elapsed_ms,
        throughput_mb_per_sec,
        tags_created,
        errors,
    })
}

fn preload_previous_snapshots(
    repo: &Repository,
    index: &Tree,
    items: &[IngestItem],
) -> HashMap<String, (ObjectId, Option<DocumentSnapshot>)> {
    let mut map = HashMap::with_capacity(items.len());
    for item in items {
        let path = item.repo_path();
        if map.contains_key(path) {
            continue;
        }
        if let Some(entry) = index.entries.get(path) {
            let snap = repo.store().get_json::<DocumentSnapshot>(entry.snapshot_id).ok();
            map.insert(path.to_string(), (entry.file_hash, snap));
        }
    }
    map
}
