# deltascribe (Python)

Format-aware, **100% bit-exact lossless** document delta & Git-like versioning library powered by Rust (PyO3 + Maturin).

Supports **PDF**, **Microsoft Office** (`.docx`, `.xlsx`, `.pptx`), **OpenDocument** (`.odt`, `.ods`, `.odp`), **Images** (`.png`, `.jpg`, `.webp` with 64×64 tile & edit-region diffing), **2D CAD/Vector** (`.svg`, `.dxf`), **3D Meshes** (`.gltf`/`.glb`, `.obj`, `.stl`), and any binary format (FastCDC fallback), with built-in **SQLite3** and **PostgreSQL** metadata indexing.

## Install

```bash
pip install deltascribe
```

## Quick Start

```python
import deltascribe

repo = deltascribe.Repository.init("./my-docs")
v1 = repo.commit_file("proposal.docx", "Alice", "Initial draft")
repo.create_tag("v1.0")

# After editing proposal.docx:
v2 = repo.commit_file("proposal.docx", "Bob", "Added Risk Analysis section")

# Persisted structured changelog (sections, pages, tables, cells, slides, regions)
print(repo.changelog(v2))

# Query indexed semantic changes via SQLite3 (default) or PostgreSQL
print(repo.query_changes(category="section", author="Bob"))

# Pull any historical version bit-for-bit identical
repo.extract_file("v1.0", "proposal.docx", "./proposal_v1.docx")
```

Full documentation: <https://github.com/sunilksundaram/deltascribe>
