use std::fmt::Write;

use serde::{Deserialize, Serialize};

use crate::diff::{ChangeCategory, ChangeKind, DiffLine, DocumentDiff, FileDiff, SemanticChange};
use crate::error::{DeltascribeError, Result};

/// Output format for human-readable, visual, or machine-readable diff rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffRenderFormat {
    /// Clean Git-style plain-text unified diff.
    Text,
    /// GitHub-flavored Markdown report with fenced `diff` blocks.
    Markdown,
    /// Self-contained interactive HTML visual diff (dark/light theme, category filters).
    Html,
    /// Pretty-printed structured JSON diff envelope.
    Json,
}

impl DiffRenderFormat {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "text" | "txt" | "plain" | "unified" => Ok(Self::Text),
            "markdown" | "md" => Ok(Self::Markdown),
            "html" | "web" | "visual" => Ok(Self::Html),
            "json" => Ok(Self::Json),
            other => Err(DeltascribeError::InvalidRevision(format!(
                "unknown diff output format '{other}'. Hint: use 'text', 'markdown', 'html', or 'json'."
            ))),
        }
    }
}

fn kind_badge(kind: &ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Added => "ADDED",
        ChangeKind::Removed => "REMOVED",
        ChangeKind::Modified => "MODIFIED",
    }
}

fn category_name(cat: &ChangeCategory) -> &'static str {
    match cat {
        ChangeCategory::Section => "section",
        ChangeCategory::Text => "text",
        ChangeCategory::Table => "table",
        ChangeCategory::Image => "image",
        ChangeCategory::Media => "media",
        ChangeCategory::Page => "page",
        ChangeCategory::Slide => "slide",
        ChangeCategory::Sheet => "sheet",
        ChangeCategory::Cell => "cell",
        ChangeCategory::Metadata => "metadata",
        ChangeCategory::Region => "region",
        ChangeCategory::Layer => "layer",
        ChangeCategory::Element => "element",
        ChangeCategory::Mesh => "mesh",
        ChangeCategory::Material => "material",
        ChangeCategory::Node => "node",
        ChangeCategory::Geometry => "geometry",
        ChangeCategory::Container => "container",
        ChangeCategory::Other => "other",
    }
}

fn format_signed_bytes(old_size: u64, new_size: u64) -> String {
    let delta = new_size as i128 - old_size as i128;
    if delta >= 0 {
        format!("+{delta} B")
    } else {
        format!("{delta} B")
    }
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render a single [`DocumentDiff`] as a clean plain-text unified diff.
pub fn render_document_diff_text(
    diff: &DocumentDiff,
    path: &str,
    from_rev: &str,
    to_rev: &str,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "--- {path} ({from_rev})");
    let _ = writeln!(out, "+++ {path} ({to_rev})");
    let _ = writeln!(
        out,
        "Format: {:?} | Size: {} B -> {} B ({}) | Changes: {}",
        diff.format,
        diff.old_size,
        diff.new_size,
        format_signed_bytes(diff.old_size, diff.new_size),
        diff.changes.len()
    );

    if diff.identical {
        let _ = writeln!(out, "\n(Documents are bit-for-bit identical)");
        return out;
    }

    for ch in &diff.changes {
        let _ = writeln!(out);
        let mut meta = format!("[{}] [{}] {}", kind_badge(&ch.kind), category_name(&ch.category), ch.location);
        if let Some(sec) = &ch.section {
            let _ = write!(meta, " | section: {sec}");
        }
        if let Some(p) = ch.page {
            let _ = write!(meta, " | page: {p}");
        }
        let _ = writeln!(out, "{meta}");
        let _ = writeln!(out, "  {}", ch.summary);
        for hunk in &ch.hunks {
            let _ = writeln!(out, "  @@ -{} +{} @@", hunk.old_start, hunk.new_start);
            for line in &hunk.lines {
                match line {
                    DiffLine::Context(t) => {
                        let _ = writeln!(out, "   {t}");
                    }
                    DiffLine::Added(t) => {
                        let _ = writeln!(out, "  +{t}");
                    }
                    DiffLine::Removed(t) => {
                        let _ = writeln!(out, "  -{t}");
                    }
                }
            }
        }
    }
    out
}

/// Render a single [`DocumentDiff`] as GitHub-flavored Markdown.
pub fn render_document_diff_markdown(
    diff: &DocumentDiff,
    path: &str,
    from_rev: &str,
    to_rev: &str,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "## Diff: `{path}` (`{from_rev}` → `{to_rev}`)");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| Format | Old Size | New Size | Delta | Changes |"
    );
    let _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: |");
    let _ = writeln!(
        out,
        "| `{:?}` | {} B | {} B | {} | {} |",
        diff.format,
        diff.old_size,
        diff.new_size,
        format_signed_bytes(diff.old_size, diff.new_size),
        diff.changes.len()
    );
    let _ = writeln!(out);

    if diff.identical {
        let _ = writeln!(out, "_Documents are bit-for-bit identical._");
        return out;
    }

    for ch in &diff.changes {
        let mut heading = format!(
            "### `{}` `{}` — `{}`",
            kind_badge(&ch.kind),
            category_name(&ch.category),
            ch.location
        );
        if let Some(p) = ch.page {
            let _ = write!(heading, " (Page {p})");
        }
        let _ = writeln!(out, "{heading}");
        if let Some(sec) = &ch.section {
            let _ = writeln!(out, "- **Section**: {sec}");
        }
        let _ = writeln!(out, "- **Summary**: {}", ch.summary);
        if !ch.hunks.is_empty() {
            let _ = writeln!(out, "\n```diff");
            for hunk in &ch.hunks {
                let _ = writeln!(out, "@@ -{} +{} @@", hunk.old_start, hunk.new_start);
                for line in &hunk.lines {
                    match line {
                        DiffLine::Context(t) => {
                            let _ = writeln!(out, " {t}");
                        }
                        DiffLine::Added(t) => {
                            let _ = writeln!(out, "+{t}");
                        }
                        DiffLine::Removed(t) => {
                            let _ = writeln!(out, "-{t}");
                        }
                    }
                }
            }
            let _ = writeln!(out, "```");
        }
        let _ = writeln!(out);
    }
    out
}

/// Render a single [`DocumentDiff`] as a self-contained interactive HTML visual diff page.
pub fn render_document_diff_html(
    diff: &DocumentDiff,
    path: &str,
    from_rev: &str,
    to_rev: &str,
) -> String {
    let file_entry = FileDiff {
        path: path.to_string(),
        kind: ChangeKind::Modified,
        format: diff.format.clone(),
        old_size: Some(diff.old_size),
        new_size: Some(diff.new_size),
        document_diff: Some(diff.clone()),
    };
    render_revisions_diff_html(&[file_entry], from_rev, to_rev)
}

/// Render a single [`DocumentDiff`] as a pretty-printed structured JSON envelope.
pub fn render_document_diff_json(
    diff: &DocumentDiff,
    path: &str,
    from_rev: &str,
    to_rev: &str,
) -> Result<String> {
    let payload = serde_json::json!({
        "from_rev": from_rev,
        "to_rev": to_rev,
        "path": path,
        "format": diff.format,
        "identical": diff.identical,
        "old_size": diff.old_size,
        "new_size": diff.new_size,
        "size_delta": diff.new_size as i128 - diff.old_size as i128,
        "change_count": diff.changes.len(),
        "changes": diff.changes,
    });
    Ok(serde_json::to_string_pretty(&payload)?)
}

/// Render a multi-file revision diff (`Vec<FileDiff>`) as a pretty-printed structured JSON envelope.
pub fn render_revisions_diff_json(
    files: &[FileDiff],
    from_rev: &str,
    to_rev: &str,
) -> Result<String> {
    let payload = serde_json::json!({
        "from_rev": from_rev,
        "to_rev": to_rev,
        "file_count": files.len(),
        "files": files,
    });
    Ok(serde_json::to_string_pretty(&payload)?)
}

/// Render a multi-file revision diff (`Vec<FileDiff>`) in plain text.
pub fn render_revisions_diff_text(files: &[FileDiff], from_rev: &str, to_rev: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== Revision Diff: {from_rev} -> {to_rev} ({} file(s) changed) ===\n",
        files.len()
    );
    if files.is_empty() {
        let _ = writeln!(out, "(No differences between revisions)");
        return out;
    }
    for f in files {
        let _ = writeln!(
            out,
            "[{}] {} ({:?})",
            kind_badge(&f.kind),
            f.path,
            f.format
        );
        if let Some(doc_diff) = &f.document_diff {
            let _ = writeln!(
                out,
                "{}",
                render_document_diff_text(doc_diff, &f.path, from_rev, to_rev)
            );
        } else {
            let _ = writeln!(
                out,
                "  Size: {} B -> {} B\n",
                f.old_size.unwrap_or(0),
                f.new_size.unwrap_or(0)
            );
        }
    }
    out
}

/// Render a multi-file revision diff (`Vec<FileDiff>`) in GitHub-flavored Markdown.
pub fn render_revisions_diff_markdown(files: &[FileDiff], from_rev: &str, to_rev: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Revision Diff: `{from_rev}` → `{to_rev}` ({} file(s))\n",
        files.len()
    );
    if files.is_empty() {
        let _ = writeln!(out, "_No differences between `{from_rev}` and `{to_rev}`._");
        return out;
    }
    for f in files {
        if let Some(doc_diff) = &f.document_diff {
            let _ = writeln!(
                out,
                "{}",
                render_document_diff_markdown(doc_diff, &f.path, from_rev, to_rev)
            );
        } else {
            let _ = writeln!(
                out,
                "## `{}` `{}` (`{:?}`)\n- Old size: {} B → New size: {} B\n",
                kind_badge(&f.kind),
                f.path,
                f.format,
                f.old_size.unwrap_or(0),
                f.new_size.unwrap_or(0)
            );
        }
    }
    out
}

/// Render one or more [`FileDiff`] entries as a standalone interactive HTML visual diff.
pub fn render_revisions_diff_html(files: &[FileDiff], from_rev: &str, to_rev: &str) -> String {
    let mut total_changes = 0usize;
    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;
    let mut sections_html = String::new();

    for f in files {
        let old_sz = f.old_size.unwrap_or(0);
        let new_sz = f.new_size.unwrap_or(0);
        let badge_cls = match f.kind {
            ChangeKind::Added => "badge-added",
            ChangeKind::Removed => "badge-removed",
            ChangeKind::Modified => "badge-modified",
        };
        let _ = writeln!(
            sections_html,
            "<section class=\"file-card\"><div class=\"file-header\"><div><span class=\"badge {badge_cls}\">{}</span> <strong>{}</strong> <span class=\"muted\">({:?})</span></div><div class=\"muted\">{} B → {} B ({})</div></div>",
            kind_badge(&f.kind),
            escape_html(&f.path),
            f.format,
            old_sz,
            new_sz,
            format_signed_bytes(old_sz, new_sz)
        );

        if let Some(doc_diff) = &f.document_diff {
            if doc_diff.identical {
                let _ = writeln!(
                    sections_html,
                    "<div class=\"empty\">Documents are bit-for-bit identical.</div>"
                );
            } else {
                for ch in &doc_diff.changes {
                    total_changes += 1;
                    render_change_html(&mut sections_html, ch, &mut added_lines, &mut removed_lines);
                }
            }
        }
        let _ = writeln!(sections_html, "</section>");
    }

    if files.is_empty() {
        sections_html.push_str("<div class=\"file-card\"><div class=\"empty\">No differences between revisions.</div></div>");
    }

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width, initial-scale=1"/>
<title>deltascribe diff: {from_esc} → {to_esc}</title>
<style>
  :root {{ --bg:#0d1117; --card:#161b22; --border:#30363d; --text:#e6edf3; --muted:#8b949e; --add-bg:#12261e; --add-fg:#3fb950; --del-bg:#2d1619; --del-fg:#f85149; --mod-bg:#2a2211; --mod-fg:#d29922; --accent:#58a6ff; }}
  body.light {{ --bg:#f6f8fa; --card:#ffffff; --border:#d0d7de; --text:#1f2328; --muted:#656d76; --add-bg:#dafbe1; --add-fg:#1a7f37; --del-bg:#ffebe9; --del-fg:#cf222e; --mod-bg:#fff8c5; --mod-fg:#9a6700; --accent:#0969da; }}
  body {{ margin:0; font-family:ui-sans-serif,system-ui,-apple-system,Segoe UI,Roboto,sans-serif; background:var(--bg); color:var(--text); line-height:1.5; }}
  header {{ padding:18px 24px; border-bottom:1px solid var(--border); display:flex; flex-wrap:wrap; justify-content:space-between; align-items:center; gap:12px; background:var(--card); }}
  header h1 {{ margin:0; font-size:18px; }}
  .controls {{ display:flex; gap:8px; align-items:center; flex-wrap:wrap; }}
  button, select {{ background:var(--bg); color:var(--text); border:1px solid var(--border); border-radius:6px; padding:6px 10px; font-size:13px; cursor:pointer; }}
  main {{ max-width:1200px; margin:20px auto; padding:0 16px 40px; }}
  .kpis {{ display:grid; grid-template-columns:repeat(auto-fit,minmax(160px,1fr)); gap:12px; margin-bottom:20px; }}
  .kpi {{ background:var(--card); border:1px solid var(--border); border-radius:8px; padding:12px 14px; }}
  .kpi .label {{ font-size:12px; color:var(--muted); text-transform:uppercase; letter-spacing:.04em; }}
  .kpi .val {{ font-size:20px; font-weight:700; margin-top:4px; }}
  .file-card {{ background:var(--card); border:1px solid var(--border); border-radius:10px; margin-bottom:18px; overflow:hidden; }}
  .file-header {{ padding:12px 16px; border-bottom:1px solid var(--border); display:flex; justify-content:space-between; flex-wrap:wrap; gap:8px; }}
  .change {{ padding:12px 16px; border-bottom:1px solid var(--border); }}
  .change:last-child {{ border-bottom:none; }}
  .change-meta {{ display:flex; flex-wrap:wrap; gap:8px; align-items:center; margin-bottom:6px; font-size:13px; }}
  .summary {{ margin:0 0 8px; font-size:14px; }}
  .badge {{ display:inline-block; padding:2px 7px; border-radius:999px; font-size:11px; font-weight:700; }}
  .badge-added {{ background:var(--add-bg); color:var(--add-fg); }}
  .badge-removed {{ background:var(--del-bg); color:var(--del-fg); }}
  .badge-modified {{ background:var(--mod-bg); color:var(--mod-fg); }}
  .cat {{ background:var(--bg); border:1px solid var(--border); padding:2px 7px; border-radius:6px; font-size:11px; color:var(--accent); }}
  .muted {{ color:var(--muted); font-size:13px; }}
  .empty {{ padding:24px; text-align:center; color:var(--muted); }}
  pre.hunk {{ margin:6px 0 0; background:var(--bg); border:1px solid var(--border); border-radius:6px; overflow-x:auto; font-family:ui-monospace,SFMono-Regular,Consolas,monospace; font-size:12.5px; }}
  .hunk-hdr {{ padding:4px 10px; color:var(--muted); border-bottom:1px solid var(--border); font-size:11.5px; }}
  .line {{ padding:1px 10px; white-space:pre-wrap; word-break:break-word; }}
  .line-add {{ background:var(--add-bg); color:var(--add-fg); }}
  .line-del {{ background:var(--del-bg); color:var(--del-fg); }}
  .line-ctx {{ color:var(--muted); }}
</style>
</head>
<body>
<header>
  <h1>deltascribe diff: <code>{from_esc}</code> → <code>{to_esc}</code></h1>
  <div class="controls">
    <select id="catFilter" onchange="filterChanges()">
      <option value="all">All categories</option>
      <option value="section">section</option>
      <option value="table">table</option>
      <option value="text">text</option>
      <option value="page">page</option>
      <option value="cell">cell</option>
      <option value="image">image</option>
      <option value="region">region</option>
      <option value="metadata">metadata</option>
    </select>
    <button onclick="document.body.classList.toggle('light')">Toggle Theme</button>
  </div>
</header>
<main>
  <div class="kpis">
    <div class="kpi"><div class="label">Files</div><div class="val">{file_count}</div></div>
    <div class="kpi"><div class="label">Semantic Changes</div><div class="val">{total_changes}</div></div>
    <div class="kpi"><div class="label">Added Lines</div><div class="val" style="color:var(--add-fg)">+{added_lines}</div></div>
    <div class="kpi"><div class="label">Removed Lines</div><div class="val" style="color:var(--del-fg)">-{removed_lines}</div></div>
  </div>
  {sections_html}
</main>
<script>
function filterChanges() {{
  const cat = document.getElementById('catFilter').value;
  document.querySelectorAll('.change').forEach(el => {{
    el.style.display = (cat === 'all' || el.dataset.category === cat) ? '' : 'none';
  }});
}}
</script>
</body>
</html>"#,
        from_esc = escape_html(from_rev),
        to_esc = escape_html(to_rev),
        file_count = files.len(),
        total_changes = total_changes,
        added_lines = added_lines,
        removed_lines = removed_lines,
        sections_html = sections_html,
    )
}

fn render_change_html(
    out: &mut String,
    ch: &SemanticChange,
    added_lines: &mut usize,
    removed_lines: &mut usize,
) {
    let cat = category_name(&ch.category);
    let badge_cls = match ch.kind {
        ChangeKind::Added => "badge-added",
        ChangeKind::Removed => "badge-removed",
        ChangeKind::Modified => "badge-modified",
    };
    let _ = writeln!(out, "<div class=\"change\" data-category=\"{cat}\">");
    let _ = write!(
        out,
        "<div class=\"change-meta\"><span class=\"badge {badge_cls}\">{}</span><span class=\"cat\">{cat}</span><code>{}</code>",
        kind_badge(&ch.kind),
        escape_html(&ch.location)
    );
    if let Some(sec) = &ch.section {
        let _ = write!(out, "<span class=\"muted\">Section: {}</span>", escape_html(sec));
    }
    if let Some(p) = ch.page {
        let _ = write!(out, "<span class=\"muted\">Page {p}</span>");
    }
    let _ = writeln!(out, "</div>");
    let _ = writeln!(out, "<p class=\"summary\">{}</p>", escape_html(&ch.summary));

    for hunk in &ch.hunks {
        let _ = writeln!(
            out,
            "<pre class=\"hunk\"><div class=\"hunk-hdr\">@@ -{} +{} @@</div>",
            hunk.old_start, hunk.new_start
        );
        for line in &hunk.lines {
            match line {
                DiffLine::Context(t) => {
                    let _ = writeln!(out, "<div class=\"line line-ctx\"> {}</div>", escape_html(t));
                }
                DiffLine::Added(t) => {
                    *added_lines += 1;
                    let _ = writeln!(out, "<div class=\"line line-add\">+{}</div>", escape_html(t));
                }
                DiffLine::Removed(t) => {
                    *removed_lines += 1;
                    let _ = writeln!(out, "<div class=\"line line-del\">-{}</div>", escape_html(t));
                }
            }
        }
        let _ = writeln!(out, "</pre>");
    }
    let _ = writeln!(out, "</div>");
}
