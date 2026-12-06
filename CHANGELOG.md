# Changelog

All notable changes to `deltascribe` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0] - 2026-12-06

### Added
- **Parallel Bulk Ingestion & Live Progress**:
  - Rayon CPU-parallel `ingest_directory` and `ingest_streams` (`py.detach` GIL-free execution in Python) with configurable `max_workers`, `prefix`, `recursive`, `fail_fast`, live `IngestProgress` callbacks, and detailed `IngestReport` statistics (throughput MB/s, deduplication savings ratio, per-file errors).
- **File-Specific Tags & Alternatives Listing**:
  - Per-file / subset tagging (`tag_file`, `tag_files`, `get_file_tag`, `list_file_tags`, `delete_file_tag`, `read_file_by_file_tag`) alongside repository-wide tags.
  - Linux `update-alternatives`-style version tables via `list_versions` and `format_alternatives_table` (`format_versions_table` in Python).
- **Visual & Multi-Format Diff Rendering (`html`, `markdown`, `text`, `json`)**:
  - `render_file_diff`, `render_revisions_diff`, `diff_file_for_user`, and `render_file_diff_for_user` supporting commit hashes, `HEAD~N`, branches, repo tags, and `file:<tag>` references.
  - Self-contained interactive HTML visual diff viewer with dark/light theme toggle, KPI cards, color-coded hunks, and dynamic semantic category filtering.
- **Zero-Reupload Multi-User Deduplication & Owner-Controlled Updates**:
  - `check_or_claim_by_fingerprint` (0-byte pre-flight check), `upload_bytes_for_user`, and `upload_file_for_user` skip storing duplicate files and link users with `pinned` proof-of-possession access.
  - Owner-managed sharing levels (`owner`, `pinned`, `follow_updates`, `read_write`) via `allow_updates`, `set_file_access`, `revoke_file_access`, `list_file_grants`, `list_user_files`, `read_file_for_user`, and `list_versions_for_user`.
- **Encrypted User Store, Roles & Expiring API Keys**:
  - Encrypted-at-rest `.deltascribe/users.enc` using Encrypt-then-MAC (BLAKE3-XOF stream cipher + 256-bit keyed BLAKE3 MAC), salted 100,000-round iterated BLAKE3 password KDF, `none` / `read` / `edit` roles, and 256-bit CSPRNG API keys (`ds_live_...`) with optional `ttl_secs` (`expires_at`) expiration.
- **Search, Fingerprints & First-Occurrence Forensics**:
  - `find_first_occurrence`, `search_files` (`FileQuery`), `find_by_fingerprint`, `fingerprint_bytes`, streaming `fingerprint_file`, and deterministic `change_fingerprint` hashes.
- **Malicious & Active-Content File Safety Inspector**:
  - `inspect_file_safety` (`Repository.inspect_bytes` in Python) detecting disguised executables (`PE/MZ`, `ELF`, `Mach-O`, `#!` scripts), PDF `/Launch` and `/JavaScript` actions, Office VBA macros (`vbaProject.bin`), and SVG `<script>` / inline XSS handlers.
- **Agent Skill**:
  - Added `skills/deltascribe/SKILL.md` and API reference for AI coding and data agents.

### Performance
- **In-memory packfile `.idx` cache** (`RwLock<HashMap<...>>`) in `ObjectStore`, turning repeated packed-object lookups into O(log N) in-memory binary searches.
- **Streaming `gc(pack=true)`** (`write_packfile_streaming`) writing objects directly to `BufWriter<File>`, reducing peak GC memory from 2× repository size to O(largest single object).
- **Selective snapshot preloading** in bulk ingestion (loads previous snapshots only for paths in the incoming batch), **single-pass `list_user_files`**, **lazy `history_of`**, and **constant-memory streaming `fingerprint_file`**.

### Security & Reliability
- **Parser & decompression bomb caps**: Bounded Zstd delta decoding (`256 MiB`), ZIP/OOXML/ODF inflation (`128 MiB`), PDF `FlateDecode` streams (`64 MiB`), and image decoding (`16384×16384`, `128 MiB` via `image::Limits`).
- **Concurrency & atomicity**: Cross-process `File::lock()` on `.deltascribe/repo.lock`, atomic temp-file + rename writes across repository state files, SQLite `PRAGMA busy_timeout = 5000`, and isolated single-file commits in `upload_bytes_for_user`.
- **Input & traversal hardening**: Lexical path-traversal rejection in `normalize_path` / `normalize_repo_path`, strict ref/tag validation, escaped SQL `LIKE` wildcards (`ESCAPE '\'`), UTF-8 char-boundary safe slicing, commit-graph cycle detection, and direct ref reads in `gc` (preventing branch/tag shadowing).
- **Actionable diagnostics & idiomatic Python exceptions**: Added `Hint:` guidance across `DeltascribeError` variants and mapped them to `FileNotFoundError`, `PermissionError`, `FileExistsError`, `ValueError`, and `KeyError`.

## [0.1.0] - 2026-12-05

### Added
- **Bit-exact lossless delta & versioning engine**: BLAKE3 content-addressed object store, O(N) copy/insert binary delta + zstd compression (bounded `MAX_DELTA_CHAIN_DEPTH = 16`), FastCDC content-defined chunking, and indexed `.dspk`/`.idx` packfile compaction + reachability garbage collection (`gc`).
- **Format-aware codecs**:
  - Microsoft Office OOXML (`.docx`, `.xlsx`, `.pptx`): exact ZIP entry deduplication, uncompressed XML deltas, section/heading & page-break tracking, table cell-level diffs, Excel cell/formula diffs, PowerPoint slide diffs.
  - OpenDocument ODF (`.odt`, `.ods`, `.odp`): exact ZIP deduplication, Writer sections, Calc sheets/cells, Impress slides.
  - PDF (`.pdf`): indirect-object (`N G obj ... endobj`) & `stream ... endstream` splitting, `/Pages`/`/Kids` 1-based page number mapping, `FlateDecode` text extraction, `/Info` metadata diffs.
  - Images (`.png`, `.jpg`/`.jpeg`, `.webp`): PNG chunk, JPEG marker/scan, and WebP RIFF splitting + 64×64 pixel-tile diffing & 8-connected spatial edit-region clustering.
  - 2D Vector/CAD (`.svg`, `.dxf`): canvas/ID/tag diffs and DXF section/layer/entity diffs.
  - 3D Meshes (`.gltf`/`.glb`, `.obj`, `.stl`): GLB JSON/BIN splitting, OBJ sub-mesh splitting, triangle-aligned Binary STL & ASCII STL + bounding-box/material/geometry diffs.
  - Generic binary fallback (`BinaryCodec`) + extensible `DocumentCodec` trait via `CodecRegistry`.
- **Git-like Repository API**: `init`, `open`, `stage_file`, `stage_bytes`, `remove_file`, `commit`, `commit_file`, `read_file_at`, `extract_file`, `checkout`, `log`, `status`, `diff_revisions`, `diff_file`, `create_branch`, `delete_branch`, `create_tag`, `delete_tag`, 3-way `merge` (`AbortOnConflict`, `Ours`, `Theirs`), `resolve_rev` (`HEAD`, `HEAD~N`, branches, tags, short hashes), `stats`, and `gc`.
- **Persisted structured changelogs**: Automatic per-commit `CommitChangeLog`, `changelog(rev)`, and per-file `history_of(path)`.
- **Pluggable metadata databases (`MetadataStore`)**: Built-in **SQLite3** (default at `.deltascribe/metadata.db`) and **PostgreSQL** (`postgres` feature), `query_changes(...)`, `reindex_metadata()`, plus trait support for any custom database.
- **Pluggable blob storage (`BlobBackend`)**: Default local filesystem + packfiles, built-in `MemoryBlobBackend`, and trait support for S3/GCS/Azure Blob/R2.
- **Native Python library (`PyPI`)**: PyO3 0.30 + Maturin `abi3-py39` wheels, PEP 561 type stubs (`__init__.pyi`), context manager (`with Repository.init(...) as repo:`), and full Rust API parity.
- **CI/CD**: GitHub Actions `ci.yaml` (build, Clippy, unit tests, ≥ 50% coverage, cross-platform regression tests, `cargo-audit`, Trivy, CodeQL, Semgrep) and `release.yaml` (automated crates.io + PyPI publishing).
