# deltascribe

[![CI](https://github.com/sunilksundaram/deltascribe/actions/workflows/ci.yaml/badge.svg)](https://github.com/sunilksundaram/deltascribe/actions/workflows/ci.yaml)
[![Crates.io](https://img.shields.io/crates/v/deltascribe.svg)](https://crates.io/crates/deltascribe)
[![PyPI](https://img.shields.io/pypi/v/deltascribe.svg)](https://pypi.org/project/deltascribe/)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

**Format-aware, 100% bit-exact lossless document delta & Git-like versioning library in Rust — with native Python bindings.**

`deltascribe` understands the internal structure of binary and office documents (PDF, Word, Excel, PowerPoint, OpenDocument, Images, 2D CAD/Vector, and 3D Meshes), stores only compact deltas and deduplicated segments, tracks *what* changed (sections, page numbers, tables, cells, slides, images, pixel regions, layers, and 3D meshes), and lets you jump to or pull **any** historical version **bit-for-bit identically** without losing a single byte of data, formatting, metadata, or digital signature.

---

## Why deltascribe?

Standard Git treats compressed documents (`.docx`, `.xlsx`, `.pptx`, `.odt`, `.pdf`, `.png`, `.glb`) as opaque binary blobs: a one-word edit changes almost every byte of a ZIP-compressed `.docx` file, bloating history and yielding unreadable `Binary files differ` outputs.

| Capability | Standard Git | `deltascribe` |
| :--- | :--- | :--- |
| **Storage on small `.docx`/`.pdf` edits** | Stores a full new copy of the file | Deduplicates unchanged images/fonts/streams to **0 bytes** & delta-compresses modified XML/objects |
| **Bit-exact checkout (SHA-256 / BLAKE3 match)** | Yes | **Yes — 100% bit-exact**, verified by BLAKE3 hash on every restore |
| **Semantic "what changed" diff** | `Binary files differ` | Sections, page numbers, tables, cells, slides, images, pixel edit regions, layers, 3D meshes |
| **Persisted structured changelog** | Commit message only | Automatic per-commit `CommitChangeLog` + per-file `history_of(path)` |
| **Embeddable in Rust & Python apps** | External CLI / libgit2 | Native **Rust crate** (`crates.io`) + native **Python library** (`PyPI`, PyO3/abi3) |

---

## Supported Formats & Semantic Change Tracking

| Category | Formats | Bit-Exact Storage & Deduplication | Semantic Diff & Persisted ChangeLog |
| :--- | :--- | :--- | :--- |
| **Microsoft Office (OOXML)** | `.docx`, `.xlsx`, `.pptx` | Exact ZIP framing + per-entry deduplication + uncompressed XML delta compression | **Word**: sections/headings (`Heading1`–`6`), page breaks, lines under each section, `<w:tbl>` tables & cell edits, metadata, embedded images<br>**Excel**: worksheets & exact cell value/formula diffs (`Sales!B4`)<br>**PowerPoint**: slide-by-slide text & media diffs |
| **OpenDocument (ODF)** | `.odt`, `.ods`, `.odp` | Exact ZIP framing + per-entry deduplication + uncompressed XML delta compression | **Writer**: `<text:h>` sections, paragraphs, metadata, `Pictures/*`<br>**Calc**: sheets & cell/formula diffs<br>**Impress**: slide-by-slide diffs |
| **PDF** | `.pdf` | Exact `N G obj ... endobj` & `stream ... endstream` splitting (unchanged images/fonts deduplicate even when offsets shift) | Walks `/Pages` → `/Kids` & `/Contents` for **exact 1-based page numbers**, `FlateDecode` text hunks, `/Info` metadata, images & annotations |
| **Images** | `.png`, `.jpg`/`.jpeg`, `.webp` | PNG chunk, JPEG marker/scan, and WebP RIFF splitting (EXIF/XMP edits deduplicate pixel bitstreams to 0 bytes) | Dimensions, EXIF/XMP/ICC/tEXt metadata, 64×64 pixel-tile diffing, and **8-connected spatial edit regions** with bounding boxes & quadrant labels (`top-left`, `center`, `bottom-right`) |
| **2D Vector & CAD** | `.svg`, `.dxf` | XML delta compression (SVG) & `SECTION`-boundary splitting (DXF) | **SVG**: canvas/viewBox, named element `#id`s, tag counts, XML hunks<br>**DXF**: `LAYER` table diffs, entity counts (`LINE`, `CIRCLE`, `ARC`, etc.), source hunks |
| **3D Meshes** | `.gltf`, `.glb`, `.obj`, `.stl` | GLB `JSON`/`BIN` chunk splitting (FastCDC on large buffers), OBJ `o`/`g` splitting, 50-byte triangle-aligned Binary STL | **glTF/GLB**: scenes, nodes, meshes, materials, textures, animations<br>**OBJ**: vertex/normal/UV/face counts, sub-meshes, materials, 3D bounding box<br>**STL**: Binary & ASCII triangle/facet counts, modified triangles, 3D bounding box |
| **Any Other Format** | Any binary/text | FastCDC content-defined chunking + zstd delta compression | UTF-8 line hunks (if text) or chunk reuse summary (if binary) |

> **Extensible by design:** Implement the `DocumentCodec` trait and register it on `CodecRegistry` to add first-class support for any proprietary or domain-specific format (e.g., PSD, STEP, IFC, Parquet, audio/video).

---

## Use Cases

- **AI / RAG Pipelines & Vector Databases**: Surgical, incremental re-embedding — detect the exact modified section, table, slide, or PDF page so you only delete and re-embed affected chunks instead of re-indexing entire documents; skip Vision-LLM re-embedding when only image metadata (EXIF/XMP) changed; serve bit-exact original citations for point-in-time RAG.
- **Legal, Healthcare & Financial Compliance (SOX / HIPAA / ISO / FDA)**: Immutable, BLAKE3-verified version histories for signed PDFs, contracts, and SOPs — preserving digital signatures bit-for-bit while logging exactly which section, table cell, or page changed.
- **Automated Contract Redline & Approval Gates**: Programmatically inspect vendor-returned `.docx`/`.pdf` revisions in backend workflows and trigger alerts when sensitive sections (e.g., `"Liability"`, `"Pricing"`) or table cells are modified.
- **Financial Model & Spreadsheet Governance**: Track `.xlsx`/`.ods` revisions with cell-level formula vs. value diffs (catching accidental hardcoded overrides of formulas).
- **Cloud Storage & DMS Cost Optimization**: Replace 50 full copies of a 25 MB `.pptx`/`.pdf` (1.25 GB) with 1 base + 49 deduplicated deltas (~30 MB) while guaranteeing 100% bit-exact downloads.
- **Design, CAD, 3D & Visual Regression QA**: Use PNG/WebP 64×64 tile & spatial edit-region clustering for screenshot/UI QA, DXF/SVG layer & entity diffs for architecture/CAD review, and `.glb`/`.obj`/`.stl` triangle, material, and 3D bounding-box diffs for 3D printing and game-asset pipelines.
- **Offline-First Desktop & SaaS Apps**: Embed directly inside Rust (Axum/Tauri) or Python (FastAPI/Django) apps via `stage_bytes` and `read_file_at` to deliver built-in Google-Docs-style version history with zero external `git` CLI dependency.

---

## Using deltascribe in RAG & Vector Pipelines

In standard RAG pipelines, editing a single paragraph in a 150-page `.docx` or Page 42 of a PDF triggers full document re-parsing and re-embedding of hundreds of unchanged chunks — wasting embedding API costs and risking stale "ghost vectors" when sections are deleted.

With `deltascribe`, your ingestion pipeline queries `repo.changelog(new_rev)` and updates **only** the affected chunks in your vector database (Qdrant, pgvector, Pinecone, Weaviate, Milvus, etc.):

```python
import deltascribe

repo = deltascribe.Repository.open("./knowledge-base")
new_rev = repo.commit_file("handbook.docx", "ingestion-bot", "Sync from SharePoint")

for file_entry in repo.changelog(new_rev)["files"]:
    path = file_entry["path"]

    if file_entry["kind"] == "removed":
        # Remove all vectors for deleted documents (no ghost citations)
        vector_db.delete(filter={"doc_path": path})

    elif file_entry["kind"] == "modified":
        for ch in file_entry["document_diff"]["changes"]:
            # Skip expensive Vision-LLM re-embedding if only image metadata changed
            if ch["category"] == "metadata":
                continue

            # Surgically re-embed ONLY changed sections, pages, tables, slides, or cells
            if ch["category"] in ("section", "text", "table", "page", "slide", "cell"):
                vector_db.delete(filter={
                    "doc_path": path,
                    "section": ch.get("section"),
                    "page": ch.get("page"),
                })
                if ch["kind"] != "removed":
                    upsert_chunk_vectors(path, ch, rev=new_rev)
```

**Additional RAG benefits:**
- **Auditable Citations & Time-Travel RAG**: Store `rev` (commit hash or tag) in vector metadata and call `repo.read_file_at(rev, path)` to serve the exact bit-for-bit document that produced a citation.
- **Change-Aware Q&A**: Feed `repo.diff_file("v1", "v2", "policy.docx")` or `repo.history_of("budget.xlsx")` directly into an LLM prompt to answer *"What changed between Q2 and Q3?"* without stuffing two full documents into the context window.
- **Branchable Knowledge Bases**: Stage incoming document updates on a branch (`create_branch("staging-eval")`), benchmark retrieval quality, and roll back cleanly (`checkout("main")`) if accuracy regresses.

---

## Pluggable Database Backends (SQLite3, PostgreSQL & Custom)

Alongside the `.deltascribe/objects/` binary store, `deltascribe` maintains an indexed metadata database (`ds_commits`, `ds_document_versions`, `ds_semantic_changes`, `ds_refs`) so you can run fast queries across thousands of commits and documents (e.g., *"all table or section edits by Alice"*, *"every commit touching Page 4"*):

- **SQLite3 (Default)**: Enabled out of the box (`sqlite` feature, bundled SQLite) at `.deltascribe/metadata.db` — zero configuration.
- **PostgreSQL**: Enable Cargo feature `postgres` (`deltascribe = { version = "0.1", features = ["postgres"] }`) or call `repo.use_postgres("postgres://...")` in Python.
- **Any Other Database**: Implement the `MetadataStore` trait (MySQL, DuckDB, ClickHouse, MongoDB, DynamoDB, BigQuery, etc.) and attach it via `repo.with_metadata_store(Arc::new(my_db))`, then call `repo.reindex_metadata()` to sync existing history.

```rust
use std::sync::Arc;
use deltascribe::{ChangeCategory, ChangeQuery, Repository};

let repo = Repository::open("./my-docs")?; // SQLite3 at .deltascribe/metadata.db by default

// Query indexed semantic changes across the entire repository history
let results = repo.query_changes(&ChangeQuery {
    category: Some(ChangeCategory::Table),
    author: Some("Bob".into()),
    text_contains: Some("$14k".into()),
    ..Default::default()
})?;

// Or attach PostgreSQL (with `features = ["postgres"]`):
// let pg = deltascribe::PostgresStore::connect("postgres://user:pass@localhost:5432/deltascribe")?;
// let repo = repo.with_metadata_store(Arc::new(pg))?;
// repo.reindex_metadata()?;
```

```python
import deltascribe

repo = deltascribe.Repository.open("./my-docs")
print(repo.metadata_backend())  # "sqlite3" by default

# Switch to PostgreSQL (or custom SQLite path / ":memory:")
# repo.use_postgres("postgres://user:pass@localhost:5432/deltascribe")
# repo.reindex_metadata()

# Query indexed semantic changes across all commits
rows = repo.query_changes(category="table", author="Bob", text_contains="$14k")
```

---

## How It Works

```text
.deltascribe/
├── config.json          # Repository metadata (hash: blake3)
├── HEAD                 # "ref: refs/heads/main" or detached commit hash
├── index.json           # Staging tree
├── metadata.db          # Default SQLite3 index (commits, versions, semantic changes, refs)
├── refs/
│   ├── heads/           # Local branches (main, review, ...)
│   └── tags/            # Lightweight tags (v1.0, ...)
└── objects/
    ├── ab/cdef...       # Loose content-addressed objects (zstd raw or zstd delta, max depth 16)
    └── pack/
        ├── pack-*.dspk  # Compacted packfile created by `gc(pack=true)`
        └── pack-*.idx   # Sorted O(log N) binary-search index
```

1. **Decompose**: The format codec splits the incoming document into logical segments (ZIP entries, PDF objects/streams, PNG chunks, GLB chunks, DXF sections, STL triangle blocks, or FastCDC chunks).
2. **Deduplicate & Delta**: Each segment is hashed with BLAKE3. Identical segments take **0 bytes**; changed segments are delta-compressed against the previous version (bounded to `MAX_DELTA_CHAIN_DEPTH = 16` for fast random-access checkout).
3. **Record ChangeLog & Index to DB**: On `commit()`, `deltascribe` persists a `CommitChangeLog` in the object store and indexes the commit, document versions, and semantic changes into the active database (`SQLite3` by default, `PostgreSQL`, or any custom `MetadataStore`).
4. **Bit-Exact Restore**: `read_file_at`, `extract_file`, and `checkout` reassemble segments in order and verify that the reconstructed file's BLAKE3 hash matches `original_hash`.

---

## Installation

### Rust (`crates.io`)

Add `deltascribe` to your project's `Cargo.toml` (SQLite3 metadata indexing is enabled by default):

```toml
[dependencies]
# Default: includes bundled SQLite3 metadata backend
deltascribe = "0.1"

# With PostgreSQL support as well:
# deltascribe = { version = "0.1", features = ["sqlite", "postgres"] }

# Pure filesystem mode (no database dependency):
# deltascribe = { version = "0.1", default-features = false }
```

Or via `cargo add`:

```bash
cargo add deltascribe
# Optional PostgreSQL backend:
cargo add deltascribe --features postgres
```

### Python (`PyPI`)

Prebuilt `abi3` wheels support **Python 3.9+** (Linux, macOS, Windows) with full PEP 561 type stubs:

```bash
pip install deltascribe
```

#### Building the Python library locally from source

```bash
git clone https://github.com/sunilksundaram/deltascribe.git
cd deltascribe
pip install maturin
maturin develop --manifest-path python/Cargo.toml --release
```

---

## Using deltascribe in Your Projects

### 1. Rust Project Walkthrough

#### Basic Versioning, Semantic Diff, ChangeLog & Bit-Exact Restore

```rust
use deltascribe::{GcOptions, Repository};

fn main() -> deltascribe::Result<()> {
    // Step 1: Initialize (or open) a repository
    let repo = Repository::init("./my-docs")?;
    // For an existing repo: let repo = Repository::open("./my-docs")?;

    // Step 2: Commit v1 from disk (or use `stage_bytes` for in-memory buffers)
    let v1 = repo.commit_file("proposal.docx", "Alice", "Initial draft")?;
    repo.create_tag("v1.0", None)?;

    // Step 3: After editing proposal.docx, commit v2 (only the delta is stored)
    let v2 = repo.commit_file("proposal.docx", "Bob", "Added Risk Analysis & updated budget")?;

    // Step 4: Inspect what changed from the persisted CommitChangeLog
    let changelog = repo.changelog(&v2.to_hex())?;
    for file in &changelog.files {
        if let Some(doc_diff) = &file.document_diff {
            for ch in &doc_diff.changes {
                println!(
                    "[{:?}] {} (section={:?}, page={:?}): {}",
                    ch.category, ch.location, ch.section, ch.page, ch.summary
                );
            }
        }
    }

    // Step 5: Query the full timeline of a single document
    for entry in repo.history_of("proposal.docx", None, None)? {
        println!("{} by {}: {} ({:?})", entry.commit_id.short_hex(), entry.author, entry.message, entry.kind);
    }

    // Step 6: Pull ANY historical version bit-for-bit without changing your workspace
    repo.extract_file("v1.0", "proposal.docx", "./exports/proposal_v1.docx")?;
    let exact_bytes: Vec<u8> = repo.read_file_at("HEAD~1", "proposal.docx")?;
    println!("Restored {} exact bytes", exact_bytes.len());

    // Step 7: Branching & full workspace checkout
    repo.create_branch("legal-review", Some("v1.0"))?;
    repo.checkout("legal-review")?;
    repo.checkout("main")?;
    repo.delete_branch("legal-review")?;

    // Step 8: Compact into an indexed packfile & prune orphaned objects
    let gc = repo.gc(GcOptions { pack: true })?;
    println!(
        "GC: {} packed, {} pruned ({} -> {} bytes)",
        gc.packed_objects, gc.pruned_objects, gc.bytes_before, gc.bytes_after
    );

    Ok(())
}
```

#### Extending with a Custom Format Codec (Rust)

```rust
use std::sync::Arc;
use deltascribe::{CodecRegistry, DocumentCodec, Repository};

// Implement `DocumentCodec` for your custom format (e.g., PSD, STEP, Parquet),
// then register it on a `CodecRegistry`:
let mut registry = CodecRegistry::with_builtins();
// registry.register(Arc::new(MyCustomCodec));
let repo = Repository::open("./my-docs")?.with_registry(registry);
```

---

### 2. Python Project Walkthrough

Everything runs in compiled Rust under the hood and returns native Python `dict`, `list`, and `bytes` objects:

```python
import deltascribe

# Step 1: Initialize or open a repository
repo = deltascribe.Repository.init("./my-docs")

# Step 2: Version files from disk or directly from in-memory bytes
v1 = repo.commit_file("proposal.docx", "Alice", "Initial draft")
repo.create_tag("v1.0")

# Stage in-memory bytes (ideal for FastAPI / Django / ETL pipelines)
repo.stage_bytes("budget.xlsx", xlsx_bytes_v2)
repo.stage_bytes("diagram.png", png_bytes_v2)
v2 = repo.commit("Bob", "Updated Q2 budget and architecture diagram")

# Step 3: Read the persisted structured changelog for any commit
changelog = repo.changelog(v2)
for file_entry in changelog["files"]:
    print("File:", file_entry["path"], file_entry["kind"])
    doc_diff = file_entry.get("document_diff")
    if doc_diff:
        for ch in doc_diff["changes"]:
            print(f"  [{ch['category']}] {ch['location']}: {ch['summary']}")

# Step 4: Inspect full version history of a single document
for rev in repo.history_of("proposal.docx"):
    print(rev["commit_id"][:12], rev["author"], rev["message"], rev["kind"])

# Step 5: Pull any version bit-for-bit identical (bytes or file on disk)
raw_v1: bytes = repo.read_file_at("v1.0", "proposal.docx")
repo.extract_file("HEAD~1", "proposal.docx", "./proposal_v1.docx")

# Step 6: Branch, checkout, inspect storage stats, and run packfile GC
repo.create_branch("review")
repo.checkout("review")
print(repo.stats())
print(repo.gc(pack=True))

# Step 7: Standalone in-memory semantic diff (no repository needed)
diff = deltascribe.diff_documents("pdf", pdf_v1_bytes, pdf_v2_bytes)
print(diff["changes"])
```

---

## API Quick Reference

| Operation | Rust (`deltascribe::Repository`) | Python (`deltascribe.Repository`) |
| :--- | :--- | :--- |
| Init / Open | `Repository::init(path)` / `Repository::open(path)` | `Repository.init(path)` / `Repository.open(path)` |
| Stage file / bytes | `stage_file(path)` / `stage_bytes(repo_path, bytes)` | `stage_file(path)` / `stage_bytes(repo_path, data)` |
| Remove tracked file | `remove_file(repo_path)` | `remove_file(repo_path)` |
| Commit | `commit(author, msg)` / `commit_file(path, author, msg)` | `commit(author, msg)` / `commit_file(path, author, msg)` |
| Pull any version | `read_file_at(rev, path)` / `extract_file(rev, path, dest)` | `read_file_at(rev, path)` / `extract_file(rev, path, dest)` |
| Checkout workspace | `checkout(rev)` | `checkout(rev)` |
| Semantic diff | `diff_file(from, to, path)` / `diff_revisions(from, to)` | `diff_file(from, to, path)` / `diff_revisions(from, to)` |
| Persisted changelog | `changelog(rev)` / `history_of(path, start, limit)` | `changelog(rev)` / `history_of(path, start_rev, limit)` |
| History & Status | `log(start, limit)` / `status()` / `list_files_at(rev)` | `log(start_rev, limit)` / `status()` / `list_files_at(rev)` |
| Branches & Tags | `create_branch`, `delete_branch`, `create_tag`, `delete_tag` | `create_branch`, `delete_branch`, `create_tag`, `delete_tag` |
| 3-Way Merge | `merge(rev, author, msg, MergeStrategy)` | `merge(rev, author, message=None, strategy="abort")` |
| Storage & GC | `stats()` / `gc(GcOptions { pack: true })` | `stats()` / `gc(pack=True)` |
| Blob storage backend | `with_blob_backend(Arc<dyn BlobBackend>)` / `blob_backend_name()` | Local filesystem + packfiles (default) |
| Database backend | `with_metadata_store(...)` / `metadata_backend_name()` | `use_sqlite(path)` / `use_postgres(url)` / `disable_database()` / `metadata_backend()` |
| Search changes & when | `query_changes(&ChangeQuery)` / `find_first_occurrence(&ChangeQuery)` | `query_changes(...)` / `find_first_occurrence(...)` |
| Search files & fingerprints | `search_files(&FileQuery)` / `find_by_fingerprint(hex)` / `fingerprint_file(path)` | `search_files(...)` / `find_by_fingerprint(hex)` / `fingerprint_file(path)` |
| Parallel bulk ingest | `ingest_directory(dir, &opts, cb)` / `ingest_streams(items, &opts, cb)` | `ingest_directory(dir, ..., on_progress=cb)` / `ingest_streams(streams, ...)` |
| File-specific tags | `tag_file` / `tag_files` / `list_file_tags` / `read_file_by_file_tag` | `tag_file` / `tag_files` / `list_file_tags` / `read_file_by_file_tag` |
| List versions (alternatives) | `list_versions(paths, sub)` / `format_alternatives_table()` | `list_versions(paths, path_contains)` / `format_versions_table(...)` |
| Visual & multi-format diff | `render_file_diff` / `render_revisions_diff` (`Text`, `Markdown`, `Html`, `Json`) | `render_file_diff(from, to, path, "html"\|"markdown"\|"text"\|"json")` |
| Dedup upload & shared updates | `check_or_claim_by_fingerprint`, `upload_bytes_for_user`, `allow_updates`, `read_file_for_user` | `check_or_claim_by_fingerprint`, `upload_bytes_for_user`, `allow_updates`, `read_file_for_user` |
| Encrypted users, roles & API keys | `create_user`, `set_user_role`, `verify_password`, `create_api_key_with_ttl`, `authenticate_api_key` | `create_user`, `set_user_role`, `verify_password`, `create_api_key(..., ttl_secs=...)`, `authenticate_api_key` |
| Reindex DB | `reindex_metadata()` | `reindex_metadata()` |
| In-memory diff | `diff_documents_in_memory(format, old, new)` | `deltascribe.diff_documents(ext, old, new)` |

---

## Enhanced Features

### 1. Visual & Multi-Format Version Diffs (`html`, `markdown`, `text`, `json`)
Compare any two versions — commit hashes, `HEAD~1`, branches, repo tags, or **file-specific tags** (`file:<tag>`) — in four formats:
- **`html`**: Self-contained interactive visual diff page with dark/light theme toggle, KPI cards, color-coded hunks, and dynamic category filter dropdown.
- **`markdown`**: GitHub-flavored Markdown with summary table and fenced ```` ```diff ```` blocks.
- **`text`**: Clean Git-style unified diff (`---` / `+++`, byte delta, section/page badges).
- **`json`**: Structured machine-readable envelope (`from_rev`, `to_rev`, `size_delta`, `change_count`, `changes`).

```python
with deltascribe.Repository.open("./my-docs") as repo:
    html = repo.render_file_diff("file:draft-1", "file:approved-2", "docs/budget.docx", "html")
    md   = repo.render_revisions_diff("HEAD~1", "HEAD", "markdown")
    js   = repo.render_file_diff("v0.1.0", "v0.2.0", "docs/budget.docx", "json")
```

### 2. Zero-Reupload Multi-User Deduplication & Owner-Controlled Updates
When User B uploads a file whose BLAKE3 fingerprint already exists under User A:
- **0 bytes re-uploaded or stored**: `check_or_claim_by_fingerprint(user, blake3_hex)` or `upload_bytes_for_user(...)` skips storing duplicates and automatically grants User B **`pinned`** read access to that exact version (cryptographic proof of possession).
- **Owner-controlled upgrades**: User A (the `owner`) can later call `allow_updates("alice", "bob", "docs/spec.docx", allow_write=False)` (`follow_updates` for read-only live updates, or `allow_write=True` for `read_write` collaboration), pin back, or revoke access at any time.
- Permission-enforced reads, version listings, and diffs via `read_file_for_user`, `list_user_files`, `list_versions_for_user`, and `diff_file_for_user`.

### 3. Encrypted User Store, Roles (`none` / `read` / `edit`), & Expiring API Keys
- Persisted encrypted at rest in `.deltascribe/users.enc` using **Encrypt-then-MAC** (BLAKE3-XOF stream cipher with 24-byte CSPRNG nonce + 256-bit keyed BLAKE3 MAC verified in constant time).
- Passwords hashed with salted, 100,000-round iterated BLAKE3 KDF; API keys (`ds_live_...`, 256-bit CSPRNG entropy) support optional `ttl_secs` expiration and instant revocation.
- Coarse repository roles enforced on all user-scoped operations:
  - **`none`**: Cannot access any file at all.
  - **`read`**: Read-only access to authorized files; blocked from editing/uploading.
  - **`edit`**: Full read + write (subject to per-file `owner`/`read_write` grants).

---

## Production Readiness & Security Hardening

| Category | Built-in Safeguards |
| --- | --- |
| **Concurrency & Atomicity** | Cross-process `File::lock()` on `.deltascribe/repo.lock`, atomic temp-file + rename writes (`index.json`, `HEAD`, refs, `access.json`, `users.enc`), SQLite WAL mode with `PRAGMA busy_timeout = 5000`, and isolated single-file commits in `upload_bytes_for_user`. |
| **Memory & Performance** | In-memory `RwLock` packfile `.idx` cache (O(log N) lookups), streaming `gc(pack=true)` (O(largest object) RAM instead of 2× repo size), streaming `fingerprint_file` (`blake3::Hasher::update_reader`), single-pass `list_user_files`, and lazy `history_of`. |
| **Parser & Bomb Defense** | Hard decompression caps on Zstd deltas (`256 MiB`), ZIP/OOXML/ODF entries (`128 MiB`), PDF `FlateDecode` streams (`64 MiB`), and image decoding (`16384×16384`, `128 MiB` via `image::Limits`); `quick-xml` does not expand DTD entities. |
| **Injection & Traversal Defense** | Parameterized SQL queries with escaped `LIKE` wildcards (`ESCAPE '\'`), lexical path traversal rejection (`..`, drive prefixes, ref-name validation), UTF-8 char-boundary safe slicing, commit-graph cycle detection, and constant-time credential verification. |
| **Actionable Diagnostics** | Every user-facing error includes a `Hint:` explaining the cause and remediation, mapped to idiomatic Python exceptions (`FileNotFoundError`, `PermissionError`, `ValueError`, `KeyError`, `FileExistsError`). |

---

## Agent Skill & Reference Servers (`deltascriber`)

- **Agent Skill** ([`skills/deltascribe/SKILL.md`](skills/deltascribe/SKILL.md)): Drop-in Agent Skill (compatible with Antigravity, Claude Code, Codex, Cursor, Gemini CLI) for document versioning, semantic diffing, first-occurrence search, multi-user dedup, and incremental RAG sync.
- **Reference Servers & Web UI (`deltascriber`)**: Standalone polyglot server implementations (Python **FastAPI + FastMCP**, Rust **Axum + MCP**, Java **Spring Boot + JNA**, Node.js **Fastify + `@modelcontextprotocol/sdk` + `koffi`**, shared `ffi/` C-ABI bridge, Docker/Kubernetes manifests, and a **React + Vite** console UI) live in the companion **`deltascriber`** repository (`../deltascriber`).

---

## Development, Testing & Publishing Instructions

### Local Verification

```bash
# Lint, audit dependencies, & run Rust unit, integration, and doc tests (all features)
cargo clippy --all-targets --all-features -- -D warnings
cargo audit
cargo audit --file python/Cargo.lock
cargo test --all-features

# Measure code coverage (requires cargo-llvm-cov + llvm-tools-preview)
rustup component add llvm-tools-preview
cargo install cargo-llvm-cov
cargo llvm-cov --all-targets --fail-under-lines 50

# Verify crates.io package tarball
cargo package --allow-dirty

# Build & test Python bindings locally
pip install maturin
maturin develop --manifest-path python/Cargo.toml --release
python -m unittest discover -s python/tests -v
```

### Publishing a New Release (crates.io + PyPI)

1. **One-time GitHub repository setup**:
   - Add a `CARGO_REGISTRY_TOKEN` secret in **Settings → Secrets and variables → Actions** (from your [crates.io API tokens](https://crates.io/settings/tokens)).
   - Configure a [PyPI Trusted Publisher](https://docs.pypi.org/trusted-publishers/) for the `pypi` GitHub Actions environment pointing to `.github/workflows/release.yaml`.
2. **Bump version** in `Cargo.toml`, `python/Cargo.toml`, `python/pyproject.toml`, and `python/python/deltascribe/__init__.py`.
3. **Tag and push** to trigger automated crates.io + multi-platform PyPI publishing:
   ```bash
   git add .
   git commit -m "Release v0.1.0"
   git tag v0.1.0
   git push origin main --tags
   ```

### GitHub Actions Workflows

- **[`.github/workflows/ci.yaml`](.github/workflows/ci.yaml)** *(runs on `push` to `main` & pull requests)*:
  - Rust build (`--all-features`), Clippy (`-D warnings`), unit tests, and **≥ 50% line coverage** (`cargo-llvm-cov`).
  - Cross-platform regression tests (`ubuntu-latest`, `windows-latest`, `macos-latest`) for both Rust and Python bindings.
  - Security scanning (`cargo-audit` for RustSec advisories + `Trivy` vulnerability/secret/misconfig scan).
  - SAST (**GitHub CodeQL** for Rust & Python + **Semgrep**).
- **[`.github/workflows/release.yaml`](.github/workflows/release.yaml)** *(runs on `v*` tags or `workflow_dispatch`)*:
  - Packages and publishes the Rust crate to **crates.io** (`CARGO_REGISTRY_TOKEN`).
  - Builds multi-platform `abi3` wheels (Linux, macOS, Windows) + sdist via `PyO3/maturin-action` and publishes to **PyPI** (Trusted Publishing OIDC).

---

## License

Dual-licensed under either the [MIT License](LICENSE-MIT) or [Apache License, Version 2.0](LICENSE-APACHE), at your option.
