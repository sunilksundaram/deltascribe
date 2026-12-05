use std::sync::Arc;

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};
use serde_json::Value;

use deltascribe::{
    diff_documents_in_memory, ChangeCategory, ChangeKind, ChangeQuery, DocumentFormat, GcOptions,
    NoopMetadataStore, PostgresStore, Repository as CoreRepository, SqliteStore,
};

fn to_py_err(e: deltascribe::DeltascribeError) -> PyErr {
    PyRuntimeError::new_err(e.to_string())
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

    /// Re-index all reachable commits, branches, and tags into the active database backend.
    pub fn reindex_metadata(&self) -> PyResult<usize> {
        self.inner.reindex_metadata().map_err(to_py_err)
    }

    /// Query indexed semantic changes across commits and documents using the active database.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (path=None, category=None, kind=None, section=None, page=None, author=None, text_contains=None, limit=None))]
    pub fn query_changes(
        &self,
        py: Python<'_>,
        path: Option<String>,
        category: Option<String>,
        kind: Option<String>,
        section: Option<String>,
        page: Option<usize>,
        author: Option<String>,
        text_contains: Option<String>,
        limit: Option<usize>,
    ) -> PyResult<Py<PyAny>> {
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
        let filter = ChangeQuery {
            path,
            category: parsed_cat,
            kind: parsed_kind,
            section,
            page,
            author,
            text_contains,
            limit,
        };
        let rows = self.inner.query_changes(&filter).map_err(to_py_err)?;
        serialize_to_py(py, &rows)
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
