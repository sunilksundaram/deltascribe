# deltascribe

A fast, compact, format-aware, **100% bit-exact lossless** document delta and Git-like versioning library written in Rust — usable natively in both **Rust** (`crates.io`) and **Python** (`PyPI` via PyO3 + Maturin).

## Why deltascribe?

Standard Git treats compressed binary documents (`.docx`, `.xlsx`, `.pptx`, `.odt`, `.ods`, `.odp`, `.pdf`, images, 3D models) as opaque blobs — a one-word edit duplicates the entire file in history and produces unreadable binary diffs.

`deltascribe` solves both problems without losing a single byte of fidelity:

- **100% Bit-Exact Lossless Checkout**: Restored files always match the exact original BLAKE3 hash (preserving ZIP framing, styles, macros, PDF `xref` tables, and digital signatures).
- **Format-Aware Storage, Deduplication & Semantic Diffs**:
  - **Microsoft Office (OOXML)**: `.docx` (paragraphs, headers/footers, comments, metadata, media), `.xlsx` (sheet & cell-level value/formula diffs), `.pptx` (slide-by-slide & media diffs). Unchanged ZIP entries deduplicate to 0 bytes; modified XML is delta-compressed uncompressed.
  - **OpenDocument (ODF)**: `.odt` (paragraphs & metadata), `.ods` (sheet & cell-level diffs), `.odp` (slide-by-slide diffs).
  - **PDF (`.pdf`)**: Exact indirect-object (`N G obj ... endobj`) and binary `stream ... endstream` splitting (unchanged images/fonts deduplicate to 0 bytes even when byte offsets shift) + `FlateDecode` content text & `/Info` metadata diffs.
  - **Images (`.png`, `.jpg`/`.jpeg`, `.webp`)**: Chunk/marker/RIFF splitting (metadata edits deduplicate pixel bitstreams to 0 bytes) + 64×64 pixel-tile diffing with bounding box & channel delta.
  - **2D Vector & CAD (`.svg`, `.dxf`)**: DXF section splitting + SVG canvas/`id`/element diffs and DXF layer/entity diffs.
  - **3D Meshes (`.gltf`/`.glb`, `.obj`, `.stl`)**: GLB JSON/BIN chunk splitting, OBJ object/group splitting, triangle-aligned Binary STL & ASCII STL + scene/material/geometry/bounding-box diffs.
  - **Any other format**: FastCDC content-defined chunking + zstd delta fallback, plus an extensible `DocumentCodec` trait via `CodecRegistry`.
- **Git-like `.deltascribe/` Repository & Packfile GC**: Content-addressed BLAKE3 object store, commits, branches, tags, `HEAD~N` resolution, short hashes, `checkout`, direct single-file `extract_file` / `read_file_at`, and `gc(pack=True)` to prune orphaned branches and compact reachable objects into indexed `.dspk`/`.idx` packfiles.

---

## Installation

### Rust (`crates.io`)

```toml
[dependencies]
deltascribe = "0.1"
```

### Python (`PyPI`)

```bash
pip install deltascribe
```

**Install Python bindings locally from source:**

```bash
pip install maturin
maturin develop --manifest-path python/Cargo.toml --release
```

Prebuilt `abi3` wheels support Python **3.9+** with full PEP 561 type stubs (`deltascribe/__init__.pyi`).

---

## Usage

### Rust

```rust
use deltascribe::{GcOptions, Repository};

fn main() -> deltascribe::Result<()> {
    let repo = Repository::init("./my-docs")?;

    // Commit v1 from disk
    let v1 = repo.commit_file("proposal.docx", "Alice", "Initial draft")?;
    repo.create_tag("v1.0", None)?;

    // Edit proposal.docx, then commit v2 (tiny delta stored)
    let v2 = repo.commit_file("proposal.docx", "Bob", "Updated Q1 budget")?;

    // Inspect format-aware semantic differences
    let diff = repo.diff_file(&v1.to_hex(), &v2.to_hex(), "proposal.docx")?;
    for change in &diff.changes {
        println!("[{:?} @ {}] {}", change.category, change.location, change.summary);
    }

    // Read the persisted structured changelog for any commit (or a single file's full history)
    let changelog = repo.changelog("HEAD")?;
    let history = repo.history_of("proposal.docx", None, None)?;
    println!("Files in commit: {}, revisions of proposal.docx: {}", changelog.files.len(), history.len());

    // Pull any historical version directly without losing a single byte
    repo.extract_file("v1.0", "proposal.docx", "proposal_v1.docx")?;

    // Compact reachable objects into an indexed packfile and prune orphans
    let report = repo.gc(GcOptions { pack: true })?;
    println!("Packed {} objects, pruned {}", report.packed_objects, report.pruned_objects);
    Ok(())
}
```

### Python

Everything runs in compiled Rust under the hood with native Python `dict`/`list`/`bytes` return types:

```python
import deltascribe

# 1. Initialize or open a repository
repo = deltascribe.Repository.init("./my-docs")

# 2. Version files from disk or directly from in-memory bytes
v1 = repo.commit_file("report.docx", "Alice", "Initial draft")
repo.create_tag("v1.0")

# Stage in-memory bytes (ideal for FastAPI/Django/data pipelines)
repo.stage_bytes("sheet.xlsx", xlsx_bytes_v2)
v2 = repo.commit("Bob", "Updated Q2 forecast")

# 3. Format-aware semantic diff & persisted changelog (native Python dict/list)
diff = repo.diff_file(v1, v2, "report.docx")
for change in diff["changes"]:
    print(change["category"], change["location"], change["summary"])

changelog = repo.changelog("HEAD")
history = repo.history_of("report.docx")

# 4. Pull any version bit-for-bit identical (in-memory bytes or directly to disk)
raw_v1: bytes = repo.read_file_at("v1.0", "report.docx")
repo.extract_file("HEAD~1", "report.docx", "./restored_v1.docx")

# 5. Branches, history, stats, and packfile GC
repo.create_branch("review")
repo.checkout("review")
print(repo.log(limit=5))
print(repo.stats())
print(repo.gc(pack=True))

# 6. Standalone in-memory diff without creating a repo
mem_diff = deltascribe.diff_documents("pdf", pdf_v1_bytes, pdf_v2_bytes)
```

---

## Development, Testing & CI/CD

### Run Tests & Lints Locally

```bash
# Rust unit, integration, and doc tests
cargo clippy --all-targets -- -D warnings
cargo test

# Code coverage (requires cargo-llvm-cov + llvm-tools-preview)
cargo llvm-cov --all-targets --fail-under-lines 50

# Python tests (after `maturin develop`)
python -m unittest discover -s python/tests -v
```

### GitHub Actions Workflows

- **`.github/workflows/ci.yaml`** *(push to `main` & pull requests)*: Builds Rust & Python targets, runs Clippy, unit tests, ≥ 50% line coverage gate (`cargo-llvm-cov`), cross-platform regression tests (Linux/Windows/macOS), security audits (`cargo-audit` + `Trivy`), and SAST (`CodeQL` + `Semgrep`).
- **`.github/workflows/release.yaml`** *(on `v*` tags or `workflow_dispatch`)*: Packages and publishes the Rust crate to **crates.io** (`CARGO_REGISTRY_TOKEN`) and builds multi-platform `abi3` wheels + sdist to publish to **PyPI** (Trusted Publishing OIDC).

---

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
