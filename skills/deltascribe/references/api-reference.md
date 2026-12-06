# deltascribe API, REST & MCP Quick Reference

## Python (`deltascribe.Repository`)
- **Lifecycle**: `Repository.init(path)`, `Repository.open(path)`, `repo.close()`, `with Repository.open(path) as repo:`
- **Single-file versioning**: `stage_file(path)`, `stage_bytes(repo_path, data)`, `remove_file(repo_path)`, `commit(author, message)`, `commit_file(path, author, message)`
- **Parallel bulk ingest**: `ingest_directory(source_dir, author=..., tag=..., file_tags=..., max_workers=..., on_progress=...)`, `ingest_streams(streams, ...)`
- **Bit-exact restore**: `read_file_at(rev, repo_path) -> bytes`, `extract_file(rev, repo_path, dest)`, `read_file_by_file_tag(tag_name, repo_path) -> bytes`, `checkout(rev)`
- **Semantic diff & changelog**: `diff_file(from_rev, to_rev, repo_path)`, `diff_revisions(from_rev, to_rev)`, `changelog(rev)`, `history_of(repo_path, start_rev=None, limit=None)`, `deltascribe.diff_documents(ext, old_bytes, new_bytes)`
- **Search & fingerprints**: `query_changes(...)`, `find_first_occurrence(...)`, `search_files(...)`, `find_by_fingerprint(hex)`, `Repository.fingerprint_bytes(data)`, `Repository.fingerprint_file(path)`
- **Tags & versions**: `create_tag(name, rev)`, `tag_file(tag, path, rev)`, `tag_files(tag, paths, rev)`, `list_file_tags()`, `list_versions(paths=None, path_contains=None)`, `format_versions_table(...)`
- **Branching & merging**: `create_branch(name, start_rev)`, `delete_branch(name)`, `list_branches()`, `merge(rev, author, message=None, strategy="abort"|"ours"|"theirs")`
- **Database & GC**: `metadata_backend()`, `use_sqlite(path)`, `use_postgres(url)`, `disable_database()`, `reindex_metadata()`, `stats()`, `gc(pack=True)`

## FastAPI REST Endpoints (`server/deltascribe_server/api.py`)
- `GET /health` — Service & backend health
- `POST /upload` — Parallel multipart file upload (optional `tag`, `file_tags_json`, `prefix`, `author`, `message`)
- `POST /ingest/directory` — Start background parallel folder ingestion (returns `job_id`)
- `GET /jobs/{job_id}` — Poll live ingestion progress & final `IngestReport`
- `GET /files/download?rev=HEAD&path=...` — Download exact original file bytes (bit-exact)
- `GET /versions?path_contains=...&format=json|table` — Linux `update-alternatives`-style version listing
- `GET /diff?from_rev=...&to_rev=...&path=...` — Semantic diff for a file or full revision
- `GET /changelog/{rev}` — Persisted `CommitChangeLog`
- `GET /history?path=...` — Full per-file change history
- `GET /search/changes` — Search changes by path, category, section, page, author, text, time range
- `GET /search/first-occurrence` — Find the earliest commit where a change first happened
- `GET /search/files` — Search indexed file versions & BLAKE3 fingerprints
- `POST /fingerprint/lookup` — Upload a file to compute its BLAKE3 fingerprint and find all matching commits
- `POST /tags/files` / `GET /tags/files` — Create & list file-specific tags
- `POST /branches` / `POST /merge` — Branching & 3-way merge
- `GET /stats` / `POST /gc` — Storage statistics & packfile compaction

## FastMCP Tools (`server/deltascribe_server/mcp_server.py`)
- `ingest_directory`, `commit_text_document`, `list_versions`, `get_changelog`, `get_file_history`, `diff_file`, `query_changes`, `find_first_occurrence`, `search_files`, `find_by_fingerprint`, `tag_files`, `extract_file`, `create_branch`, `merge_branch`, `repo_stats`, `run_gc`
