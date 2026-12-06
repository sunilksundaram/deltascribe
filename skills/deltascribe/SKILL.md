---
name: deltascribe
description: Use deltascribe to version, deduplicate, semantically diff, search, fingerprint, and bit-exact restore documents (PDF, Word, Excel, PowerPoint, ODF, PNG/JPEG/WebP images, SVG/DXF 2D, glTF/OBJ/STL 3D, or any binary) via Python, Rust, FastAPI REST, or FastMCP tools. Activate when a user asks to track document versions, compare document revisions, find when a change first happened, bulk-ingest folders/streams, tag files, or build incremental RAG document pipelines.
---

# deltascribe Agent Skill

`deltascribe` is a format-aware, **100% bit-exact lossless** document delta and Git-like versioning library (Rust core + native Python bindings + FastAPI + FastMCP).

## When to Use This Skill
- Versioning binary/office documents (`.docx`, `.xlsx`, `.pptx`, `.odt`, `.ods`, `.odp`, `.pdf`, `.png`, `.jpg`, `.webp`, `.svg`, `.dxf`, `.glb`, `.gltf`, `.obj`, `.stl`) with tiny deltas and guaranteed bit-exact checkout.
- Understanding **what changed** between document versions (sections/headings, page numbers, tables & cells, slides, images, 64×64 pixel edit regions, SVG/DXF layers, 3D meshes/materials/bounding boxes).
- Answering **"when did this particular change first happen?"** (`find_first_occurrence`) or **"have we ever seen this exact file fingerprint?"** (`find_by_fingerprint`).
- Bulk-ingesting large folders or streams in parallel across CPU cores with progress tracking, repo-level tags (`v0.0.1`), and file-specific tags (`legal-approved`).
- Building **incremental RAG / vector indexing pipelines** that only re-embed changed sections/pages/tables.

## Choosing the Right Interface

| Environment | Recommended Interface |
| :--- | :--- |
| MCP-connected agent | Use the **FastMCP** tools (`deltascribe_server.mcp_server`) |
| HTTP / microservice / UI client | Call the **FastAPI** REST API (`deltascribe_server.api`, docs at `/docs`) |
| Python scripts / RAG pipelines | `import deltascribe` (`pip install deltascribe`) |
| Rust applications | `deltascribe` crate (`cargo add deltascribe`) |

## Core Python Patterns

Always open `Repository` with a `with` context manager (ensures SQLite/Postgres handles close cleanly, especially on Windows):

```python
import deltascribe

with deltascribe.Repository.init("./my-docs") as repo:
    # 1. Parallel bulk upload from a folder with live progress & tags
    report = repo.ingest_directory(
        "./incoming",
        author="agent",
        tag="v0.0.1",
        file_tags={"priority": ["contracts/msa.docx"]},
        on_progress=lambda p: print(f"{p['percent']:.0f}% {p['current_file']}"),
    )

    # 2. Inspect persisted structured changelog
    changelog = repo.changelog("HEAD")

    # 3. Search when a particular change FIRST happened
    first = repo.find_first_occurrence(path="contracts/msa.docx", text_contains="Liability Cap")

    # 4. Lookup any external file by its BLAKE3 fingerprint
    fp = deltascribe.Repository.fingerprint_file("./suspect_copy.pdf")
    matches = repo.find_by_fingerprint(fp[:12])

    # 5. List available versions & tags (Linux update-alternatives style)
    print(repo.format_versions_table(paths=["contracts/msa.docx"]))

    # 6. Pull any historical version bit-for-bit identical
    repo.extract_file("v0.0.1", "contracts/msa.docx", "./restored.docx")
    # Or pull via file-specific tag:
    raw_bytes = repo.read_file_by_file_tag("priority", "contracts/msa.docx")
```

## Database & Storage Guidelines
- **Default metadata DB**: SQLite3 at `.deltascribe/metadata.db` (zero config).
- **PostgreSQL**: Call `repo.use_postgres("postgres://user:pass@host:5432/deltascribe")` followed by `repo.reindex_metadata()` if attaching to an existing repo.
- **Compaction & GC**: After deleting temporary branches/tags, run `repo.gc(pack=True)` to prune orphaned objects & DB rows and compact reachable blobs into an indexed `.dspk`/`.idx` packfile.

## Incremental RAG Pipeline Rule
When syncing documents to a vector database:
1. Commit/ingest the updated documents.
2. Read `repo.changelog(new_rev)["files"]`.
3. Skip entries where only `category == "metadata"` changed (avoids redundant Vision-LLM / text embedding calls).
4. Delete & re-embed **only** vectors matching `(doc_path, section, page)` for `modified`/`removed` entries, and tag each vector with `commit_id` for bit-exact citation retrieval via `repo.read_file_at(commit_id, path)`.

## Multi-User Deduplicated Uploads & Shared Updates
When multiple users upload the same file:
1. Run a **0-byte pre-flight check** with `repo.check_or_claim_by_fingerprint(user, blake3_hex)` (or `POST /dedup/check`). If the file already exists, `skipped_upload` is `True` and the user is automatically granted `pinned` access to that exact version without re-uploading.
2. Otherwise upload once with `repo.upload_bytes_for_user(user, path, data)` / `repo.upload_file_for_user(user, local_path)` (or `POST /dedup/upload`). The first uploader becomes `owner`.
3. The owner can later allow another user to receive all future updates/upgrades:
   - Read-only live updates: `repo.allow_updates(owner, target_user, canonical_path, allow_write=False)` (`follow_updates`)
   - Read + write updates: `repo.allow_updates(owner, target_user, canonical_path, allow_write=True)` (`read_write`)
   - Pin back / revoke: `repo.set_file_access(owner, target_user, canonical_path, "pinned")` or `repo.revoke_file_access(...)`
4. Read/list enforcing permissions with `repo.read_file_for_user(user, path)`, `repo.list_user_files(user)`, and `repo.list_versions_for_user(user, path)`.

## References
- See [references/api-reference.md](references/api-reference.md) for the complete Python, REST, and MCP tool reference.
