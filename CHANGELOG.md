# Changelog

All notable changes to `deltascribe` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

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
