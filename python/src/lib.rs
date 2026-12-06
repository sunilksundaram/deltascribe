use std::collections::BTreeMap;
use std::sync::Arc;

use pyo3::exceptions::{
    PyFileExistsError, PyFileNotFoundError, PyKeyError, PyPermissionError, PyRuntimeError,
    PyValueError,
};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};
use serde_json::Value;

use deltascribe::{
    diff_documents_in_memory, inspect_file_safety, AccessLevel, ChangeCategory, ChangeKind,
    ChangeQuery, DeltascribeError, DiffRenderFormat, DocumentFormat, FileQuery, GcOptions,
    IngestOptions, IngestProgress, MergeStrategy, NoopMetadataStore, PostgresStore,
    Repository as CoreRepository, SqliteStore, UserRole,
};

fn to_py_err(e: DeltascribeError) -> PyErr {
    let msg = e.to_string();
    match e {
        DeltascribeError::FileNotFound { .. }
        | DeltascribeError::RepoNotFound(_)
        | DeltascribeError::FileNotInRevision { .. } => PyFileNotFoundError::new_err(msg),
        DeltascribeError::RepoAlreadyExists(_) | DeltascribeError::RefAlreadyExists(_) => {
            PyFileExistsError::new_err(msg)
        }
        DeltascribeError::InvalidRevision(_)
        | DeltascribeError::InvalidObjectId(_)
        | DeltascribeError::PathOutsideRepo { .. }
        | DeltascribeError::NothingToCommit => PyValueError::new_err(msg),
        DeltascribeError::RefNotFound(_) | DeltascribeError::ObjectNotFound(_) => {
            PyKeyError::new_err(msg)
        }
        DeltascribeError::AccessDenied { .. } => PyPermissionError::new_err(msg),
        _ => PyRuntimeError::new_err(msg),
    }
}

/// Convert any `serde_json::Value` into native Python objects (`dict`, `list`, `str`, `int`, `float`, `bool`, `None`).
fn json_to_py(py: Python<'_>, value: &Value) -> PyResult<Py<PyAny>> {
    match value {
        Value::Null => Ok(py.None()),
        Value::Bool(b) => Ok(b.into_pyobject(py)?.to_owned().into_any().unbind()),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i.into_pyobject(py)?.into_any().unbind())
            } else if let Some(u) = n.as_u64() {
                Ok(u.into_pyobject(py)?.into_any().unbind())
            } else if let Some(f) = n.as_f64() {
                Ok(f.into_pyobject(py)?.into_any().unbind())
            } else {
                Ok(py.None())
            }
        }
        Value::String(s) => Ok(s.into_pyobject(py)?.into_any().unbind()),
        Value::Array(arr) => {
            let list = PyList::empty(py);
            for item in arr {
                list.append(json_to_py(py, item)?)?;
            }
            Ok(list.into_any().unbind())
        }
        Value::Object(map) => {
            let dict = PyDict::new(py);
            for (k, v) in map {
                dict.set_item(k, json_to_py(py, v)?)?;
            }
            Ok(dict.into_any().unbind())
        }
    }
}

fn serialize_to_py<T: serde::Serialize>(py: Python<'_>, value: &T) -> PyResult<Py<PyAny>> {
    let json = serde_json::to_value(value).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
    json_to_py(py, &json)
}

/// A Git-like, format-aware, 100% bit-exact lossless document versioning repository.
#[pyclass]
pub struct Repository {
    inner: CoreRepository,
}

#[pymethods]
impl Repository {
    /// Initialize a new `.deltascribe/` repository at `path`.
    #[staticmethod]
    pub fn init(path: &str) -> PyResult<Self> {
        let inner = CoreRepository::init(path).map_err(to_py_err)?;
        Ok(Self { inner })
    }

    /// Open an existing `.deltascribe/` repository at `path`.
    #[staticmethod]
    pub fn open(path: &str) -> PyResult<Self> {
        let inner = CoreRepository::open(path).map_err(to_py_err)?;
        Ok(Self { inner })
    }

    /// Stage a file from the working directory.
    pub fn stage_file(&self, py: Python<'_>, path: &str) -> PyResult<Py<PyAny>> {
        let entry = self.inner.stage_file(path).map_err(to_py_err)?;
        serialize_to_py(py, &entry)
    }

    /// Stage raw document bytes under `repo_path` (e.g. `"docs/spec.docx"`).
    pub fn stage_bytes(&self, py: Python<'_>, repo_path: &str, data: &[u8]) -> PyResult<Py<PyAny>> {
        let entry = self.inner.stage_bytes(repo_path, data).map_err(to_py_err)?;
        serialize_to_py(py, &entry)
    }

    /// Remove a tracked file from the staging index.
    pub fn remove_file(&self, repo_path: &str) -> PyResult<()> {
        self.inner.remove_file(repo_path).map_err(to_py_err)
    }

    /// Commit staged changes and return the new commit hash.
    pub fn commit(&self, author: &str, message: &str) -> PyResult<String> {
        let id = self.inner.commit(author, message).map_err(to_py_err)?;
        Ok(id.to_hex())
    }

    /// Stage a single file and immediately commit it, returning the commit hash.
    pub fn commit_file(&self, path: &str, author: &str, message: &str) -> PyResult<String> {
        let id = self
            .inner
            .commit_file(path, author, message)
            .map_err(to_py_err)?;
        Ok(id.to_hex())
    }

    /// Pull the exact original bytes of `repo_path` at any revision (`HEAD`, `HEAD~1`, branch, tag, hash).
    pub fn read_file_at<'py>(
        &self,
        py: Python<'py>,
        rev: &str,
        repo_path: &str,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let bytes = self.inner.read_file_at(rev, repo_path).map_err(to_py_err)?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// Extract any historical version of `repo_path` directly to `dest` on disk (bit-exact).
    pub fn extract_file(&self, rev: &str, repo_path: &str, dest: &str) -> PyResult<()> {
        self.inner
            .extract_file(rev, repo_path, dest)
            .map_err(to_py_err)
    }

    /// Checkout a branch, tag, or commit into the working directory (bit-exact).
    pub fn checkout(&self, rev: &str) -> PyResult<String> {
        let id = self.inner.checkout(rev).map_err(to_py_err)?;
        Ok(id.to_hex())
    }

    /// Return commit history as a list of dicts.
    #[pyo3(signature = (start_rev=None, limit=None))]
    pub fn log(
        &self,
        py: Python<'_>,
        start_rev: Option<&str>,
        limit: Option<usize>,
    ) -> PyResult<Py<PyAny>> {
        let commits = self.inner.log(start_rev, limit).map_err(to_py_err)?;
        let list = PyList::empty(py);
        for (id, commit) in commits {
            let dict = PyDict::new(py);
            dict.set_item("id", id.to_hex())?;
            dict.set_item("short_id", id.short_hex())?;
            dict.set_item("tree_id", commit.tree_id.to_hex())?;
            dict.set_item(
                "parents",
                commit.parents.iter().map(|p| p.to_hex()).collect::<Vec<_>>(),
            )?;
            dict.set_item("author", commit.author)?;
            dict.set_item("timestamp", commit.timestamp)?;
            dict.set_item("message", commit.message)?;
            list.append(dict)?;
        }
        Ok(list.into_any().unbind())
    }

    /// Return working tree and staging area status.
    pub fn status(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let st = self.inner.status().map_err(to_py_err)?;
        serialize_to_py(py, &st)
    }

    /// Compute format-aware semantic diffs for all changed files between two revisions.
    pub fn diff_revisions(
        &self,
        py: Python<'_>,
        from_rev: &str,
        to_rev: &str,
    ) -> PyResult<Py<PyAny>> {
        let diffs = self
            .inner
            .diff_revisions(from_rev, to_rev)
            .map_err(to_py_err)?;
        serialize_to_py(py, &diffs)
    }

    /// Compute a format-aware semantic diff for a single document between two revisions.
    pub fn diff_file(
        &self,
        py: Python<'_>,
        from_rev: &str,
        to_rev: &str,
        repo_path: &str,
    ) -> PyResult<Py<PyAny>> {
        let diff = self
            .inner
            .diff_file(from_rev, to_rev, repo_path)
            .map_err(to_py_err)?;
        serialize_to_py(py, &diff)
    }

    /// Return the persisted structured changelog for any revision (`HEAD`, branch, tag, hash).
    pub fn changelog(&self, py: Python<'_>, rev: &str) -> PyResult<Py<PyAny>> {
        let log = self.inner.changelog(rev).map_err(to_py_err)?;
        serialize_to_py(py, &log)
    }

    /// Return the chronological change history (newest first) of a single document path.
    #[pyo3(signature = (repo_path, start_rev=None, limit=None))]
    pub fn history_of(
        &self,
        py: Python<'_>,
        repo_path: &str,
        start_rev: Option<&str>,
        limit: Option<usize>,
    ) -> PyResult<Py<PyAny>> {
        let hist = self
            .inner
            .history_of(repo_path, start_rev, limit)
            .map_err(to_py_err)?;
        serialize_to_py(py, &hist)
    }

    /// Create a new branch pointing to `start_rev` (or `HEAD`).
    #[pyo3(signature = (name, start_rev=None))]
    pub fn create_branch(&self, name: &str, start_rev: Option<&str>) -> PyResult<String> {
        let id = self
            .inner
            .create_branch(name, start_rev)
            .map_err(to_py_err)?;
        Ok(id.to_hex())
    }

    /// Delete a local branch.
    pub fn delete_branch(&self, name: &str) -> PyResult<()> {
        self.inner.delete_branch(name).map_err(to_py_err)
    }

    /// List all local branches.
    pub fn list_branches(&self) -> PyResult<Vec<String>> {
        self.inner.list_branches().map_err(to_py_err)
    }

    /// Return the current branch name, or `None` if HEAD is detached.
    pub fn current_branch(&self) -> PyResult<Option<String>> {
        self.inner.current_branch().map_err(to_py_err)
    }

    /// Create a lightweight tag pointing to `target_rev` (or `HEAD`).
    #[pyo3(signature = (name, target_rev=None))]
    pub fn create_tag(&self, name: &str, target_rev: Option<&str>) -> PyResult<String> {
        let id = self.inner.create_tag(name, target_rev).map_err(to_py_err)?;
        Ok(id.to_hex())
    }

    /// Delete a tag.
    pub fn delete_tag(&self, name: &str) -> PyResult<()> {
        self.inner.delete_tag(name).map_err(to_py_err)
    }

    /// Merge `rev` into `HEAD` using 3-way merge (`strategy`: `"abort"`, `"ours"`, or `"theirs"`).
    #[pyo3(signature = (rev, author, message=None, strategy="abort"))]
    pub fn merge(
        &self,
        py: Python<'_>,
        rev: &str,
        author: &str,
        message: Option<String>,
        strategy: &str,
    ) -> PyResult<Py<PyAny>> {
        let strat = match strategy.to_ascii_lowercase().as_str() {
            "ours" => MergeStrategy::Ours,
            "theirs" => MergeStrategy::Theirs,
            _ => MergeStrategy::AbortOnConflict,
        };
        let outcome = self
            .inner
            .merge(rev, author, message, strat)
            .map_err(to_py_err)?;
        serialize_to_py(py, &outcome)
    }

    /// List all tags.
    pub fn list_tags(&self) -> PyResult<Vec<String>> {
        self.inner.list_tags().map_err(to_py_err)
    }

    /// Resolve a revision string (`HEAD`, `HEAD~N`, branch, tag, full or short hash).
    pub fn resolve_rev(&self, rev: &str) -> PyResult<String> {
        let id = self.inner.resolve_rev(rev).map_err(to_py_err)?;
        Ok(id.to_hex())
    }

    /// List all tracked file paths at revision `rev`.
    pub fn list_files_at(&self, rev: &str) -> PyResult<Vec<String>> {
        self.inner.list_files_at(rev).map_err(to_py_err)
    }

    /// Return repository storage and deduplication statistics.
    pub fn stats(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let stats = self.inner.stats().map_err(to_py_err)?;
        serialize_to_py(py, &stats)
    }

    /// Run garbage collection and optional packfile compaction.
    #[pyo3(signature = (pack=true))]
    pub fn gc(&self, py: Python<'_>, pack: bool) -> PyResult<Py<PyAny>> {
        let report = self.inner.gc(GcOptions { pack }).map_err(to_py_err)?;
        serialize_to_py(py, &report)
    }

    /// Return the active metadata database backend name (`"sqlite3"`, `"postgres"`, or `"none"`).
    pub fn metadata_backend(&self) -> String {
        self.inner.metadata_backend_name().to_string()
    }

    /// Switch the metadata database to a SQLite3 database at `db_path` (or `":memory:"`).
    pub fn use_sqlite(&mut self, db_path: &str) -> PyResult<()> {
        let store = if db_path == ":memory:" {
            SqliteStore::in_memory().map_err(to_py_err)?
        } else {
            SqliteStore::open(db_path).map_err(to_py_err)?
        };
        self.inner
            .set_metadata_store(Arc::new(store))
            .map_err(to_py_err)
    }

    /// Switch the metadata database to PostgreSQL using a standard connection URL
    /// (e.g. `"postgres://user:pass@localhost:5432/deltascribe"`).
    pub fn use_postgres(&mut self, connection_url: &str) -> PyResult<()> {
        let store = PostgresStore::connect(connection_url).map_err(to_py_err)?;
        self.inner
            .set_metadata_store(Arc::new(store))
            .map_err(to_py_err)
    }

    /// Disable external metadata database indexing (pure `.deltascribe/` filesystem mode).
    pub fn disable_database(&mut self) -> PyResult<()> {
        self.inner
            .set_metadata_store(Arc::new(NoopMetadataStore))
            .map_err(to_py_err)
    }

    /// Close any open metadata database connection (releasing file locks on Windows).
    pub fn close(&mut self) -> PyResult<()> {
        self.disable_database()
    }

    /// Context manager entry (`with Repository.init(path) as repo:`).
    pub fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// Context manager exit: closes any open database handle cleanly.
    #[pyo3(signature = (_exc_type=None, _exc_value=None, _traceback=None))]
    pub fn __exit__(
        &mut self,
        _exc_type: Option<Bound<'_, PyAny>>,
        _exc_value: Option<Bound<'_, PyAny>>,
        _traceback: Option<Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        self.close()?;
        Ok(false)
    }

    /// Re-index all reachable commits, branches, and tags into the active database backend.
    pub fn reindex_metadata(&self) -> PyResult<usize> {
        self.inner.reindex_metadata().map_err(to_py_err)
    }

    /// Query indexed semantic changes across commits and documents using the active database.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (path=None, path_contains=None, category=None, kind=None, section=None, page=None, author=None, text_contains=None, since=None, until=None, ascending=false, limit=None))]
    pub fn query_changes(
        &self,
        py: Python<'_>,
        path: Option<String>,
        path_contains: Option<String>,
        category: Option<String>,
        kind: Option<String>,
        section: Option<String>,
        page: Option<usize>,
        author: Option<String>,
        text_contains: Option<String>,
        since: Option<u64>,
        until: Option<u64>,
        ascending: bool,
        limit: Option<usize>,
    ) -> PyResult<Py<PyAny>> {
        let filter = build_change_query(
            path,
            path_contains,
            category,
            kind,
            section,
            page,
            author,
            text_contains,
            since,
            until,
            ascending,
            limit,
        );
        let rows = self.inner.query_changes(&filter).map_err(to_py_err)?;
        serialize_to_py(py, &rows)
    }

    /// Find the **earliest** commit where a particular change first happened.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (text_contains=None, path=None, path_contains=None, category=None, kind=None, section=None, page=None, author=None, since=None, until=None))]
    pub fn find_first_occurrence(
        &self,
        py: Python<'_>,
        text_contains: Option<String>,
        path: Option<String>,
        path_contains: Option<String>,
        category: Option<String>,
        kind: Option<String>,
        section: Option<String>,
        page: Option<usize>,
        author: Option<String>,
        since: Option<u64>,
        until: Option<u64>,
    ) -> PyResult<Py<PyAny>> {
        let filter = build_change_query(
            path,
            path_contains,
            category,
            kind,
            section,
            page,
            author,
            text_contains,
            since,
            until,
            true,
            Some(1),
        );
        let first = self
            .inner
            .find_first_occurrence(&filter)
            .map_err(to_py_err)?;
        match first {
            Some(row) => serialize_to_py(py, &row),
            None => Ok(py.None()),
        }
    }

    /// Search indexed document versions across history by path, format, fingerprint, author, or time range.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (path=None, path_contains=None, format_ext=None, file_hash=None, snapshot_id=None, author=None, since=None, until=None, ascending=false, limit=None))]
    pub fn search_files(
        &self,
        py: Python<'_>,
        path: Option<String>,
        path_contains: Option<String>,
        format_ext: Option<String>,
        file_hash: Option<String>,
        snapshot_id: Option<String>,
        author: Option<String>,
        since: Option<u64>,
        until: Option<u64>,
        ascending: bool,
        limit: Option<usize>,
    ) -> PyResult<Py<PyAny>> {
        let filter = FileQuery {
            path,
            path_contains,
            format: format_ext.map(|e| DocumentFormat::from_extension(&e)),
            file_hash,
            snapshot_id,
            author,
            since,
            until,
            ascending,
            limit,
        };
        let rows = self.inner.search_files(&filter).map_err(to_py_err)?;
        serialize_to_py(py, &rows)
    }

    /// Find every commit & path where a file with the given BLAKE3 fingerprint (hex or prefix) appeared.
    pub fn find_by_fingerprint(
        &self,
        py: Python<'_>,
        file_hash: &str,
    ) -> PyResult<Py<PyAny>> {
        let rows = self
            .inner
            .find_by_fingerprint(file_hash)
            .map_err(to_py_err)?;
        serialize_to_py(py, &rows)
    }

    /// Inspect raw file bytes against `path` for disguised executables, macros, PDF JS, or SVG scripts.
    #[staticmethod]
    pub fn inspect_bytes(py: Python<'_>, path: &str, data: &[u8]) -> PyResult<Py<PyAny>> {
        let report = inspect_file_safety(path, data);
        serialize_to_py(py, &report)
    }

    /// Compute the BLAKE3 hex fingerprint of raw bytes.
    #[staticmethod]
    pub fn fingerprint_bytes(data: &[u8]) -> String {
        CoreRepository::fingerprint_bytes(data).to_hex()
    }

    /// Compute the BLAKE3 hex fingerprint of a file on disk.
    #[staticmethod]
    pub fn fingerprint_file(path: &str) -> PyResult<String> {
        let id = CoreRepository::fingerprint_file(path).map_err(to_py_err)?;
        Ok(id.to_hex())
    }

    // ---- Parallel Bulk Ingestion (GIL-free Rayon parallelism) ----

    /// Ingest all files from `source_dir` in parallel across CPU cores.
    ///
    /// Releases the Python GIL during parallel hashing, decomposition, and compression.
    /// Pass `on_progress=callable` to receive live progress dicts during upload.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (source_dir, author="deltascribe", message=None, commit=true, tag=None, file_tags=None, prefix=None, max_workers=None, recursive=true, fail_fast=false, on_progress=None))]
    pub fn ingest_directory(
        &self,
        py: Python<'_>,
        source_dir: &str,
        author: &str,
        message: Option<String>,
        commit: bool,
        tag: Option<String>,
        file_tags: Option<BTreeMap<String, Vec<String>>>,
        prefix: Option<String>,
        max_workers: Option<usize>,
        recursive: bool,
        fail_fast: bool,
        on_progress: Option<Py<PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let opts = IngestOptions {
            author: author.to_string(),
            message,
            commit,
            tag,
            file_tags: file_tags.unwrap_or_default(),
            prefix,
            max_workers,
            recursive,
            fail_fast,
        };
        let cb_arc = on_progress.map(Arc::new);
        let progress_fn = move |p: &IngestProgress| {
            if let Some(ref cb) = cb_arc {
                Python::attach(|py| {
                    if let Ok(obj) = serialize_to_py(py, p) {
                        let _ = cb.call1(py, (obj,));
                    }
                });
            }
        };

        let report = py
            .detach(|| self.inner.ingest_directory(source_dir, &opts, Some(&progress_fn)))
            .map_err(to_py_err)?;
        serialize_to_py(py, &report)
    }

    /// Ingest a batch of `(repo_path, bytes_or_file_like)` streams in parallel across CPU cores.
    ///
    /// Accepts any iterable of `(path, bytes)` or `(path, file_obj_with_read)`.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (streams, author="deltascribe", message=None, commit=true, tag=None, file_tags=None, prefix=None, max_workers=None, fail_fast=false, on_progress=None))]
    pub fn ingest_streams(
        &self,
        py: Python<'_>,
        streams: &Bound<'_, PyAny>,
        author: &str,
        message: Option<String>,
        commit: bool,
        tag: Option<String>,
        file_tags: Option<BTreeMap<String, Vec<String>>>,
        prefix: Option<String>,
        max_workers: Option<usize>,
        fail_fast: bool,
        on_progress: Option<Py<PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let mut items: Vec<(String, Vec<u8>)> = Vec::new();
        for pair in streams.try_iter()? {
            let pair = pair?;
            let path: String = pair.get_item(0)?.extract()?;
            let payload = pair.get_item(1)?;
            let bytes: Vec<u8> = if let Ok(b) = payload.extract::<Vec<u8>>() {
                b
            } else if payload.hasattr("read")? {
                payload.call_method0("read")?.extract::<Vec<u8>>()?
            } else {
                return Err(PyRuntimeError::new_err(format!(
                    "stream for '{path}' must be bytes or a file-like object with .read()"
                )));
            };
            items.push((path, bytes));
        }

        let opts = IngestOptions {
            author: author.to_string(),
            message,
            commit,
            tag,
            file_tags: file_tags.unwrap_or_default(),
            prefix,
            max_workers,
            recursive: false,
            fail_fast,
        };
        let cb_arc = on_progress.map(Arc::new);
        let progress_fn = move |p: &IngestProgress| {
            if let Some(ref cb) = cb_arc {
                Python::attach(|py| {
                    if let Ok(obj) = serialize_to_py(py, p) {
                        let _ = cb.call1(py, (obj,));
                    }
                });
            }
        };

        let report = py
            .detach(|| self.inner.ingest_streams(items, &opts, Some(&progress_fn)))
            .map_err(to_py_err)?;
        serialize_to_py(py, &report)
    }

    // ---- File-Level / Subset Tagging ----

    /// Tag a single file at `rev` (default `HEAD`) with a file-specific tag.
    #[pyo3(signature = (tag_name, repo_path, rev=None))]
    pub fn tag_file(
        &self,
        py: Python<'_>,
        tag_name: &str,
        repo_path: &str,
        rev: Option<&str>,
    ) -> PyResult<Py<PyAny>> {
        let ft = self
            .inner
            .tag_file(tag_name, repo_path, rev)
            .map_err(to_py_err)?;
        serialize_to_py(py, &ft)
    }

    /// Tag a specific set of files at `rev` (default `HEAD`) with a file-specific tag.
    #[pyo3(signature = (tag_name, repo_paths, rev=None))]
    pub fn tag_files(
        &self,
        py: Python<'_>,
        tag_name: &str,
        repo_paths: Vec<String>,
        rev: Option<&str>,
    ) -> PyResult<Py<PyAny>> {
        let refs: Vec<&str> = repo_paths.iter().map(|s| s.as_str()).collect();
        let ft = self
            .inner
            .tag_files(tag_name, &refs, rev)
            .map_err(to_py_err)?;
        serialize_to_py(py, &ft)
    }

    /// Load a file-level tag by name.
    pub fn get_file_tag(&self, py: Python<'_>, tag_name: &str) -> PyResult<Py<PyAny>> {
        let ft = self.inner.get_file_tag(tag_name).map_err(to_py_err)?;
        serialize_to_py(py, &ft)
    }

    /// List all file-level tags in the repository.
    pub fn list_file_tags(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let tags = self.inner.list_file_tags().map_err(to_py_err)?;
        serialize_to_py(py, &tags)
    }

    /// Delete a file-level tag.
    pub fn delete_file_tag(&self, tag_name: &str) -> PyResult<()> {
        self.inner.delete_file_tag(tag_name).map_err(to_py_err)
    }

    /// Read exact bytes of `repo_path` referenced by a file-level tag.
    pub fn read_file_by_file_tag<'py>(
        &self,
        py: Python<'py>,
        tag_name: &str,
        repo_path: &str,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let bytes = self
            .inner
            .read_file_by_file_tag(tag_name, repo_path)
            .map_err(to_py_err)?;
        Ok(PyBytes::new(py, &bytes))
    }

    // ---- Linux `update-alternatives`-Style Version Listing ----

    /// List all available versions (with repo & file tags and active `*` marker) for
    /// specific `paths`, paths matching `path_contains`, or all tracked files.
    #[pyo3(signature = (paths=None, path_contains=None))]
    pub fn list_versions(
        &self,
        py: Python<'_>,
        paths: Option<Vec<String>>,
        path_contains: Option<&str>,
    ) -> PyResult<Py<PyAny>> {
        let refs_owned;
        let path_refs = match &paths {
            Some(v) => {
                refs_owned = v.iter().map(|s| s.as_str()).collect::<Vec<_>>();
                Some(refs_owned.as_slice())
            }
            None => None,
        };
        let views = self
            .inner
            .list_versions(path_refs, path_contains)
            .map_err(to_py_err)?;
        serialize_to_py(py, &views)
    }

    /// Format a human-readable Linux `update-alternatives`-style table of available versions & tags.
    #[pyo3(signature = (paths=None, path_contains=None))]
    pub fn format_versions_table(
        &self,
        paths: Option<Vec<String>>,
        path_contains: Option<&str>,
    ) -> PyResult<String> {
        let refs_owned;
        let path_refs = match &paths {
            Some(v) => {
                refs_owned = v.iter().map(|s| s.as_str()).collect::<Vec<_>>();
                Some(refs_owned.as_slice())
            }
            None => None,
        };
        let views = self
            .inner
            .list_versions(path_refs, path_contains)
            .map_err(to_py_err)?;
        let formatted: Vec<String> = views
            .iter()
            .map(|v| v.format_alternatives_table())
            .collect();
        Ok(formatted.join("\n"))
    }

    // ---- Deduplicated Multi-User Upload & Shared Access Control ----

    /// Pre-flight BLAKE3 fingerprint check (0 bytes uploaded).
    /// If the file already exists, links `user` with `pinned` access without re-uploading.
    pub fn check_or_claim_by_fingerprint(
        &self,
        py: Python<'_>,
        user: &str,
        file_hash_hex: &str,
    ) -> PyResult<Py<PyAny>> {
        let res = self
            .inner
            .check_or_claim_by_fingerprint(user, file_hash_hex)
            .map_err(to_py_err)?;
        serialize_to_py(py, &res)
    }

    /// Deduplicated upload of bytes on behalf of `user`.
    /// Never stores duplicates; auto-links `user` with `pinned` access if bytes already exist.
    #[pyo3(signature = (user, repo_path, data, message=None))]
    pub fn upload_bytes_for_user(
        &self,
        py: Python<'_>,
        user: &str,
        repo_path: &str,
        data: &[u8],
        message: Option<&str>,
    ) -> PyResult<Py<PyAny>> {
        let res = self
            .inner
            .upload_bytes_for_user(user, repo_path, data, message)
            .map_err(to_py_err)?;
        serialize_to_py(py, &res)
    }

    /// Deduplicated upload of a local file on behalf of `user`.
    #[pyo3(signature = (user, source_path, repo_path=None, message=None))]
    pub fn upload_file_for_user(
        &self,
        py: Python<'_>,
        user: &str,
        source_path: &str,
        repo_path: Option<&str>,
        message: Option<&str>,
    ) -> PyResult<Py<PyAny>> {
        let res = self
            .inner
            .upload_file_for_user(user, source_path, repo_path, message)
            .map_err(to_py_err)?;
        serialize_to_py(py, &res)
    }

    /// Set `target_user`'s access level on `canonical_path` (`"owner"`, `"pinned"`, `"follow_updates"`, `"read_write"`).
    pub fn set_file_access(
        &self,
        py: Python<'_>,
        owner: &str,
        target_user: &str,
        canonical_path: &str,
        level: &str,
    ) -> PyResult<Py<PyAny>> {
        let parsed = AccessLevel::parse(level).map_err(to_py_err)?;
        let grant = self
            .inner
            .set_file_access(owner, target_user, canonical_path, parsed)
            .map_err(to_py_err)?;
        serialize_to_py(py, &grant)
    }

    /// Owner helper to allow `target_user` to receive all future updates/upgrades (`allow_write=False` -> `follow_updates`, `True` -> `read_write`).
    #[pyo3(signature = (owner, target_user, canonical_path, allow_write=false))]
    pub fn allow_updates(
        &self,
        py: Python<'_>,
        owner: &str,
        target_user: &str,
        canonical_path: &str,
        allow_write: bool,
    ) -> PyResult<Py<PyAny>> {
        let grant = self
            .inner
            .allow_updates(owner, target_user, canonical_path, allow_write)
            .map_err(to_py_err)?;
        serialize_to_py(py, &grant)
    }

    /// Revoke `target_user`'s access to `canonical_path` (owner only).
    pub fn revoke_file_access(
        &self,
        owner: &str,
        target_user: &str,
        canonical_path: &str,
    ) -> PyResult<()> {
        self.inner
            .revoke_file_access(owner, target_user, canonical_path)
            .map_err(to_py_err)
    }

    /// List all access grants for `canonical_path`.
    pub fn list_file_grants(&self, py: Python<'_>, canonical_path: &str) -> PyResult<Py<PyAny>> {
        let grants = self
            .inner
            .list_file_grants(canonical_path)
            .map_err(to_py_err)?;
        serialize_to_py(py, &grants)
    }

    /// List all files accessible to `user`, including access level and whether newer updates exist.
    pub fn list_user_files(&self, py: Python<'_>, user: &str) -> PyResult<Py<PyAny>> {
        let entries = self.inner.list_user_files(user).map_err(to_py_err)?;
        serialize_to_py(py, &entries)
    }

    /// Read `canonical_path` on behalf of `user`, enforcing pinned vs. live-update access.
    #[pyo3(signature = (user, canonical_path, rev=None))]
    pub fn read_file_for_user<'py>(
        &self,
        py: Python<'py>,
        user: &str,
        canonical_path: &str,
        rev: Option<&str>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let bytes = self
            .inner
            .read_file_for_user(user, canonical_path, rev)
            .map_err(to_py_err)?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// List versions of `canonical_path` visible to `user`.
    pub fn list_versions_for_user(
        &self,
        py: Python<'_>,
        user: &str,
        canonical_path: &str,
    ) -> PyResult<Py<PyAny>> {
        let view = self
            .inner
            .list_versions_for_user(user, canonical_path)
            .map_err(to_py_err)?;
        serialize_to_py(py, &view)
    }

    // ---- Encrypted User Store, Roles & API Keys ----

    /// Set the master encryption key (passphrase or 64-char hex) for `.deltascribe/users.enc`.
    pub fn set_auth_master_key(&mut self, secret: &str) {
        self.inner.set_auth_master_key(secret);
    }

    /// Create a user in the encrypted user store (`role`: `"none"`, `"read"`, or `"edit"`).
    #[pyo3(signature = (user_id, username, password, role="none", is_admin=false))]
    pub fn create_user(
        &self,
        py: Python<'_>,
        user_id: &str,
        username: &str,
        password: &str,
        role: &str,
        is_admin: bool,
    ) -> PyResult<Py<PyAny>> {
        let parsed = UserRole::parse(role).map_err(to_py_err)?;
        let info = self
            .inner
            .create_user(user_id, username, password, parsed, is_admin)
            .map_err(to_py_err)?;
        serialize_to_py(py, &info)
    }

    /// Get public profile & role for `user_id`.
    pub fn get_user(&self, py: Python<'_>, user_id: &str) -> PyResult<Py<PyAny>> {
        let info = self.inner.get_user(user_id).map_err(to_py_err)?;
        serialize_to_py(py, &info)
    }

    /// List all registered users (without secrets).
    pub fn list_users(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let users = self.inner.list_users().map_err(to_py_err)?;
        serialize_to_py(py, &users)
    }

    /// Update a user's role (`"none"`, `"read"`, or `"edit"`).
    pub fn set_user_role(
        &self,
        py: Python<'_>,
        user_id: &str,
        role: &str,
    ) -> PyResult<Py<PyAny>> {
        let parsed = UserRole::parse(role).map_err(to_py_err)?;
        let info = self
            .inner
            .set_user_role(user_id, parsed)
            .map_err(to_py_err)?;
        serialize_to_py(py, &info)
    }

    /// Update a user's password (hashed & encrypted at rest).
    pub fn set_user_password(&self, user_id: &str, new_password: &str) -> PyResult<()> {
        self.inner
            .set_user_password(user_id, new_password)
            .map_err(to_py_err)
    }

    /// Enable or disable a user account.
    pub fn set_user_disabled(
        &self,
        py: Python<'_>,
        user_id: &str,
        disabled: bool,
    ) -> PyResult<Py<PyAny>> {
        let info = self
            .inner
            .set_user_disabled(user_id, disabled)
            .map_err(to_py_err)?;
        serialize_to_py(py, &info)
    }

    /// Delete a user from the encrypted user store.
    pub fn delete_user(&self, user_id: &str) -> PyResult<()> {
        self.inner.delete_user(user_id).map_err(to_py_err)
    }

    /// Verify a user's password (returns user profile or raises `PermissionError`).
    pub fn verify_password(
        &self,
        py: Python<'_>,
        user_id: &str,
        password: &str,
    ) -> PyResult<Py<PyAny>> {
        let info = self
            .inner
            .verify_password(user_id, password)
            .map_err(to_py_err)?;
        serialize_to_py(py, &info)
    }

    /// Create a new API key for `user_id` with optional `ttl_secs` expiration (plaintext `api_key` returned once).
    #[pyo3(signature = (user_id, label="default", ttl_secs=None))]
    pub fn create_api_key(
        &self,
        py: Python<'_>,
        user_id: &str,
        label: &str,
        ttl_secs: Option<u64>,
    ) -> PyResult<Py<PyAny>> {
        let created = self
            .inner
            .create_api_key_with_ttl(user_id, label, ttl_secs)
            .map_err(to_py_err)?;
        serialize_to_py(py, &created)
    }

    /// Revoke a user's API key by `key_id`.
    pub fn revoke_api_key(&self, user_id: &str, key_id: &str) -> PyResult<()> {
        self.inner
            .revoke_api_key(user_id, key_id)
            .map_err(to_py_err)
    }

    /// Authenticate `(user_id, api_key)` in constant time (raises `PermissionError` if invalid).
    pub fn authenticate_api_key(
        &self,
        py: Python<'_>,
        user_id: &str,
        api_key: &str,
    ) -> PyResult<Py<PyAny>> {
        let info = self
            .inner
            .authenticate_api_key(user_id, api_key)
            .map_err(to_py_err)?;
        serialize_to_py(py, &info)
    }

    // ---- Human-Readable & Visual Diff Rendering ----

    /// Render the semantic differences of a single file between `from_rev` and `to_rev`
    /// as `"text"`, `"markdown"`, or interactive `"html"`.
    #[pyo3(signature = (from_rev, to_rev, path, output_format="text"))]
    pub fn render_file_diff(
        &self,
        from_rev: &str,
        to_rev: &str,
        path: &str,
        output_format: &str,
    ) -> PyResult<String> {
        let fmt = DiffRenderFormat::parse(output_format).map_err(to_py_err)?;
        self.inner
            .render_file_diff(from_rev, to_rev, path, fmt)
            .map_err(to_py_err)
    }

    /// Render all file differences between two revisions as `"text"`, `"markdown"`, or interactive `"html"`.
    #[pyo3(signature = (from_rev, to_rev, output_format="text"))]
    pub fn render_revisions_diff(
        &self,
        from_rev: &str,
        to_rev: &str,
        output_format: &str,
    ) -> PyResult<String> {
        let fmt = DiffRenderFormat::parse(output_format).map_err(to_py_err)?;
        self.inner
            .render_revisions_diff(from_rev, to_rev, fmt)
            .map_err(to_py_err)
    }

    /// Compute a semantic diff between two versions of `path` on behalf of `user` (enforces roles & access).
    pub fn diff_file_for_user(
        &self,
        py: Python<'_>,
        user: &str,
        from_rev: &str,
        to_rev: &str,
        path: &str,
    ) -> PyResult<Py<PyAny>> {
        let diff = self
            .inner
            .diff_file_for_user(user, from_rev, to_rev, path)
            .map_err(to_py_err)?;
        serialize_to_py(py, &diff)
    }

    /// Render a visual/text/markdown diff of `path` between `from_rev` and `to_rev` on behalf of `user`.
    #[pyo3(signature = (user, from_rev, to_rev, path, output_format="text"))]
    pub fn render_file_diff_for_user(
        &self,
        user: &str,
        from_rev: &str,
        to_rev: &str,
        path: &str,
        output_format: &str,
    ) -> PyResult<String> {
        let fmt = DiffRenderFormat::parse(output_format).map_err(to_py_err)?;
        self.inner
            .render_file_diff_for_user(user, from_rev, to_rev, path, fmt)
            .map_err(to_py_err)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_change_query(
    path: Option<String>,
    path_contains: Option<String>,
    category: Option<String>,
    kind: Option<String>,
    section: Option<String>,
    page: Option<usize>,
    author: Option<String>,
    text_contains: Option<String>,
    since: Option<u64>,
    until: Option<u64>,
    ascending: bool,
    limit: Option<usize>,
) -> ChangeQuery {
    let parsed_cat = category.map(|c| match c.to_ascii_lowercase().as_str() {
        "section" => ChangeCategory::Section,
        "text" => ChangeCategory::Text,
        "table" => ChangeCategory::Table,
        "image" => ChangeCategory::Image,
        "media" => ChangeCategory::Media,
        "page" => ChangeCategory::Page,
        "slide" => ChangeCategory::Slide,
        "sheet" => ChangeCategory::Sheet,
        "cell" => ChangeCategory::Cell,
        "metadata" => ChangeCategory::Metadata,
        "region" => ChangeCategory::Region,
        "layer" => ChangeCategory::Layer,
        "element" => ChangeCategory::Element,
        "mesh" => ChangeCategory::Mesh,
        "material" => ChangeCategory::Material,
        "node" => ChangeCategory::Node,
        "geometry" => ChangeCategory::Geometry,
        "container" => ChangeCategory::Container,
        _ => ChangeCategory::Other,
    });
    let parsed_kind = kind.map(|k| match k.to_ascii_lowercase().as_str() {
        "added" => ChangeKind::Added,
        "removed" => ChangeKind::Removed,
        _ => ChangeKind::Modified,
    });
    ChangeQuery {
        path,
        path_contains,
        category: parsed_cat,
        kind: parsed_kind,
        section,
        page,
        author,
        text_contains,
        since,
        until,
        ascending,
        limit,
    }
}

/// Compute a format-aware semantic diff between two in-memory document byte buffers.
///
/// `format_ext` is a file extension such as `"docx"`, `"xlsx"`, `"pptx"`, `"odt"`,
/// `"ods"`, `"odp"`, `"pdf"`, `"png"`, `"jpg"`, `"webp"`, `"svg"`, `"dxf"`, `"glb"`, `"obj"`, `"stl"`.
#[pyfunction]
pub fn diff_documents(
    py: Python<'_>,
    format_ext: &str,
    old_bytes: &[u8],
    new_bytes: &[u8],
) -> PyResult<Py<PyAny>> {
    let format = DocumentFormat::from_extension(format_ext);
    let diff = diff_documents_in_memory(format, old_bytes, new_bytes).map_err(to_py_err)?;
    serialize_to_py(py, &diff)
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Repository>()?;
    m.add_function(wrap_pyfunction!(diff_documents, m)?)?;
    Ok(())
}
