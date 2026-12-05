use std::collections::{BTreeMap, BTreeSet};

use quick_xml::events::Event;
use quick_xml::Reader;

use crate::codec::zip_container::{decompose_zip_document, load_zip_entries};
use crate::codec::DocumentCodec;
use crate::diff::{compute_text_hunks, ChangeCategory, ChangeKind, DocumentDiff, SemanticChange};
use crate::error::Result;
use crate::model::{DocumentFormat, DocumentSnapshot};
use crate::store::ObjectStore;

/// Codec for Microsoft Office Open XML documents:
/// - Word (`.docx`)
/// - Excel (`.xlsx`)
/// - PowerPoint (`.pptx`)
pub struct OoxmlCodec;

impl DocumentCodec for OoxmlCodec {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Docx
    }

    fn supports(&self, format: &DocumentFormat) -> bool {
        matches!(
            format,
            DocumentFormat::Docx | DocumentFormat::Xlsx | DocumentFormat::Pptx
        )
    }

    fn decompose(
        &self,
        format: DocumentFormat,
        data: &[u8],
        store: &ObjectStore,
        previous: Option<&DocumentSnapshot>,
    ) -> Result<DocumentSnapshot> {
        decompose_zip_document(format, data, store, previous)
    }

    fn diff(
        &self,
        old: &DocumentSnapshot,
        new: &DocumentSnapshot,
        store: &ObjectStore,
    ) -> Result<DocumentDiff> {
        if old.original_hash == new.original_hash {
            return Ok(DocumentDiff::identical(new.format.clone(), new.original_size));
        }

        let old_entries = load_zip_entries(old, store)?;
        let new_entries = load_zip_entries(new, store)?;

        let changes = match new.format {
            DocumentFormat::Docx => diff_docx(&old_entries, &new_entries),
            DocumentFormat::Xlsx => diff_xlsx(&old_entries, &new_entries),
            DocumentFormat::Pptx => diff_pptx(&old_entries, &new_entries),
            _ => diff_generic_entries(&old_entries, &new_entries),
        };

        Ok(DocumentDiff {
            format: new.format.clone(),
            identical: false,
            old_size: old.original_size,
            new_size: new.original_size,
            changes,
        })
    }
}

#[derive(Debug, Default, Clone)]
struct DocSection {
    page: usize,
    lines: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct DocTable {
    section: String,
    page: usize,
    rows: Vec<Vec<String>>,
}

#[derive(Debug, Default)]
struct DocxStructure {
    sections: BTreeMap<String, DocSection>,
    section_order: Vec<String>,
    tables: Vec<DocTable>,
}

const DEFAULT_BODY_SECTION: &str = "(Document Body)";

/// Parse `word/document.xml` extracting headings/sections, explicit/rendered page breaks,
/// body paragraphs grouped by section, and tables (`<w:tbl>` -> `<w:tr>` -> `<w:tc>`).
fn parse_docx_structure(xml: &[u8]) -> DocxStructure {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut doc = DocxStructure::default();

    let mut current_page = 1usize;
    let mut current_section = DEFAULT_BODY_SECTION.to_string();

    let mut in_p = false;
    let mut in_t = false;
    let mut is_heading = false;
    let mut current_para = String::new();

    let mut in_tbl = false;
    let mut current_table: Option<DocTable> = None;
    let mut current_row: Vec<String> = Vec::new();
    let mut in_tc = false;
    let mut current_cell_paras: Vec<String> = Vec::new();

    let ensure_section = |doc: &mut DocxStructure, name: &str, page: usize| {
        if !doc.sections.contains_key(name) {
            doc.section_order.push(name.to_string());
            doc.sections.insert(
                name.to_string(),
                DocSection {
                    page,
                    lines: Vec::new(),
                },
            );
        }
    };

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                match name {
                    b"tbl" => {
                        in_tbl = true;
                        current_table = Some(DocTable {
                            section: current_section.clone(),
                            page: current_page,
                            rows: Vec::new(),
                        });
                    }
                    b"tr" if in_tbl => {
                        current_row.clear();
                    }
                    b"tc" if in_tbl => {
                        in_tc = true;
                        current_cell_paras.clear();
                    }
                    b"p" => {
                        in_p = true;
                        is_heading = false;
                        current_para.clear();
                    }
                    b"pStyle" if in_p => {
                        if is_heading_style_attr(e) {
                            is_heading = true;
                        }
                    }
                    b"t" if in_p => {
                        in_t = true;
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                match name {
                    b"pStyle" if in_p => {
                        if is_heading_style_attr(e) {
                            is_heading = true;
                        }
                    }
                    b"lastRenderedPageBreak" => {
                        current_page += 1;
                    }
                    b"br" => {
                        let mut is_page_break = false;
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == b"type"
                                && let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::default())
                                && v.eq_ignore_ascii_case("page")
                            {
                                is_page_break = true;
                            }
                        }
                        if is_page_break {
                            current_page += 1;
                        } else if in_p {
                            current_para.push('\n');
                        }
                    }
                    b"tab" if in_p => {
                        current_para.push('\t');
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(ref e)) if in_t => {
                let t = e.xml_content(quick_xml::XmlVersion::default());
                current_para.push_str(&t);
            }
            Ok(Event::End(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                match name {
                    b"t" => in_t = false,
                    b"p" if in_p => {
                        in_p = false;
                        if in_tc {
                            current_cell_paras.push(current_para.clone());
                        } else if is_heading && !current_para.trim().is_empty() {
                            current_section = current_para.trim().to_string();
                            ensure_section(&mut doc, &current_section, current_page);
                        } else if !current_para.is_empty() {
                            ensure_section(&mut doc, &current_section, current_page);
                            if let Some(sec) = doc.sections.get_mut(&current_section) {
                                sec.lines.push(current_para.clone());
                            }
                        }
                        current_para.clear();
                    }
                    b"tc" if in_tc => {
                        in_tc = false;
                        current_row.push(current_cell_paras.join(" ").trim().to_string());
                        current_cell_paras.clear();
                    }
                    b"tr" if in_tbl => {
                        if let Some(tbl) = current_table.as_mut() {
                            tbl.rows.push(std::mem::take(&mut current_row));
                        }
                    }
                    b"tbl" if in_tbl => {
                        in_tbl = false;
                        if let Some(tbl) = current_table.take() {
                            doc.tables.push(tbl);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    doc
}

fn is_heading_style_attr(e: &quick_xml::events::BytesStart<'_>) -> bool {
    for attr in e.attributes().flatten() {
        if local_name(attr.key.as_ref()) == b"val"
            && let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::default())
        {
            let lower = v.to_ascii_lowercase();
            if lower.starts_with("heading") || lower == "title" || lower == "subtitle" {
                return true;
            }
        }
    }
    false
}

/// Semantic diff for Word (`.docx`) documents: tracks sections/headings, page numbers,
/// line hunks under each section, tables & cell edits, metadata, and embedded images.
fn diff_docx(
    old: &BTreeMap<String, Vec<u8>>,
    new: &BTreeMap<String, Vec<u8>>,
) -> Vec<SemanticChange> {
    let mut changes = Vec::new();

    // 1. Structured body diff (sections, pages, lines, tables)
    let old_doc = old
        .get("word/document.xml")
        .map(|b| parse_docx_structure(b))
        .unwrap_or_default();
    let new_doc = new
        .get("word/document.xml")
        .map(|b| parse_docx_structure(b))
        .unwrap_or_default();

    let mut ordered_sections: Vec<String> = Vec::new();
    for s in old_doc.section_order.iter().chain(new_doc.section_order.iter()) {
        if !ordered_sections.contains(s) {
            ordered_sections.push(s.clone());
        }
    }

    for sec_name in ordered_sections {
        let is_default = sec_name == DEFAULT_BODY_SECTION;
        let loc = if is_default {
            "word/document.xml".to_string()
        } else {
            format!("section:{sec_name}")
        };
        let sec_opt = if is_default { None } else { Some(sec_name.clone()) };

        match (old_doc.sections.get(&sec_name), new_doc.sections.get(&sec_name)) {
            (None, Some(ns)) => {
                let text = ns.lines.join("\n");
                let hunks = if text.is_empty() {
                    Vec::new()
                } else {
                    compute_text_hunks("", &text, 0)
                };
                changes.push(
                    SemanticChange::new(
                        loc,
                        ChangeKind::Added,
                        if is_default {
                            ChangeCategory::Text
                        } else {
                            ChangeCategory::Section
                        },
                        format!(
                            "Added new section '{sec_name}' (page {}, {} line(s))",
                            ns.page,
                            ns.lines.len()
                        ),
                        hunks,
                    )
                    .with_section(sec_opt)
                    .with_page(Some(ns.page)),
                );
            }
            (Some(os), None) => {
                let text = os.lines.join("\n");
                let hunks = if text.is_empty() {
                    Vec::new()
                } else {
                    compute_text_hunks(&text, "", 0)
                };
                changes.push(
                    SemanticChange::new(
                        loc,
                        ChangeKind::Removed,
                        if is_default {
                            ChangeCategory::Text
                        } else {
                            ChangeCategory::Section
                        },
                        format!("Removed section '{sec_name}' (page {})", os.page),
                        hunks,
                    )
                    .with_section(sec_opt)
                    .with_page(Some(os.page)),
                );
            }
            (Some(os), Some(ns)) if os.lines != ns.lines => {
                let old_text = os.lines.join("\n");
                let new_text = ns.lines.join("\n");
                let hunks = compute_text_hunks(&old_text, &new_text, 2);
                let summary = if is_default {
                    format!(
                        "Document text changed on page {} ({} hunk(s))",
                        ns.page,
                        hunks.len()
                    )
                } else {
                    format!(
                        "Modified lines under section '{sec_name}' (page {}, {} hunk(s))",
                        ns.page,
                        hunks.len()
                    )
                };
                changes.push(
                    SemanticChange::new(loc, ChangeKind::Modified, ChangeCategory::Text, summary, hunks)
                        .with_section(sec_opt)
                        .with_page(Some(ns.page)),
                );
            }
            _ => {}
        }
    }

    // 2. Table diffs
    diff_tables(&old_doc.tables, &new_doc.tables, &mut changes);

    // 3. Metadata (docProps/core.xml)
    diff_xml_metadata(old, new, "docProps/core.xml", &mut changes);

    // 4. Headers, footers, comments, and embedded images/media
    let all_keys: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    for key in all_keys {
        if key == "word/document.xml" || key == "docProps/core.xml" {
            continue;
        }
        let cat = classify_part_category(key);
        match (old.get(key), new.get(key)) {
            (None, Some(nb)) => {
                changes.push(SemanticChange::new(
                    key.clone(),
                    ChangeKind::Added,
                    cat,
                    format!("Added {} '{key}' ({} bytes)", part_label(key), nb.len()),
                    Vec::new(),
                ));
            }
            (Some(ob), None) => {
                changes.push(SemanticChange::new(
                    key.clone(),
                    ChangeKind::Removed,
                    cat,
                    format!("Removed {} '{key}' ({} bytes)", part_label(key), ob.len()),
                    Vec::new(),
                ));
            }
            (Some(ob), Some(nb)) if ob != nb => {
                let hunks = if key.starts_with("word/header")
                    || key.starts_with("word/footer")
                    || key == "word/comments.xml"
                {
                    compute_text_hunks(
                        &extract_docx_paragraphs(ob),
                        &extract_docx_paragraphs(nb),
                        1,
                    )
                } else {
                    Vec::new()
                };
                changes.push(SemanticChange::new(
                    key.clone(),
                    ChangeKind::Modified,
                    cat,
                    format!(
                        "Modified {} '{key}' ({} -> {} bytes)",
                        part_label(key),
                        ob.len(),
                        nb.len()
                    ),
                    hunks,
                ));
            }
            _ => {}
        }
    }

    changes
}

fn diff_tables(
    old_tables: &[DocTable],
    new_tables: &[DocTable],
    changes: &mut Vec<SemanticChange>,
) {
    let max_t = old_tables.len().max(new_tables.len());
    for i in 0..max_t {
        let tnum = i + 1;
        match (old_tables.get(i), new_tables.get(i)) {
            (None, Some(nt)) => {
                let rows = nt.rows.len();
                let cols = nt.rows.first().map(|r| r.len()).unwrap_or(0);
                let sec = if nt.section == DEFAULT_BODY_SECTION {
                    None
                } else {
                    Some(nt.section.clone())
                };
                changes.push(
                    SemanticChange::new(
                        format!("table:{tnum}"),
                        ChangeKind::Added,
                        ChangeCategory::Table,
                        format!(
                            "Added table #{tnum} ({rows}x{cols}) under '{}' (page {})",
                            nt.section, nt.page
                        ),
                        Vec::new(),
                    )
                    .with_section(sec)
                    .with_page(Some(nt.page)),
                );
            }
            (Some(ot), None) => {
                let rows = ot.rows.len();
                let cols = ot.rows.first().map(|r| r.len()).unwrap_or(0);
                let sec = if ot.section == DEFAULT_BODY_SECTION {
                    None
                } else {
                    Some(ot.section.clone())
                };
                changes.push(
                    SemanticChange::new(
                        format!("table:{tnum}"),
                        ChangeKind::Removed,
                        ChangeCategory::Table,
                        format!(
                            "Removed table #{tnum} ({rows}x{cols}) from '{}' (page {})",
                            ot.section, ot.page
                        ),
                        Vec::new(),
                    )
                    .with_section(sec)
                    .with_page(Some(ot.page)),
                );
            }
            (Some(ot), Some(nt)) if ot.rows != nt.rows => {
                let sec = if nt.section == DEFAULT_BODY_SECTION {
                    None
                } else {
                    Some(nt.section.clone())
                };
                let max_r = ot.rows.len().max(nt.rows.len());
                let mut cell_edits = 0usize;
                for r in 0..max_r {
                    let orow = ot.rows.get(r);
                    let nrow = nt.rows.get(r);
                    let max_c = orow.map(|x| x.len()).unwrap_or(0).max(nrow.map(|x| x.len()).unwrap_or(0));
                    for c in 0..max_c {
                        let ov = orow.and_then(|x| x.get(c)).map(|s| s.as_str()).unwrap_or("");
                        let nv = nrow.and_then(|x| x.get(c)).map(|s| s.as_str()).unwrap_or("");
                        if ov != nv {
                            cell_edits += 1;
                            if cell_edits <= 20 {
                                changes.push(
                                    SemanticChange::new(
                                        format!("table:{tnum}!R{}C{}", r + 1, c + 1),
                                        ChangeKind::Modified,
                                        ChangeCategory::Table,
                                        format!(
                                            "Table #{tnum} row {}, col {}: '{ov}' -> '{nv}'",
                                            r + 1,
                                            c + 1
                                        ),
                                        Vec::new(),
                                    )
                                    .with_section(sec.clone())
                                    .with_page(Some(nt.page)),
                                );
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn classify_part_category(path: &str) -> ChangeCategory {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".gif")
        || lower.ends_with(".svg")
    {
        ChangeCategory::Image
    } else if lower.contains("/media/") || lower.starts_with("pictures/") {
        ChangeCategory::Media
    } else {
        ChangeCategory::Container
    }
}

pub(crate) fn part_label(path: &str) -> &'static str {
    match classify_part_category(path) {
        ChangeCategory::Image => "image",
        ChangeCategory::Media => "media",
        _ => "part",
    }
}

/// Extract paragraphs from OOXML WordprocessingML (`<w:p>` / `<w:t>`).
fn extract_docx_paragraphs(xml: &[u8]) -> String {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut paragraphs = Vec::new();
    let mut current_para = String::new();
    let mut in_text = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"t" {
                    in_text = true;
                } else if name == b"p" {
                    current_para.clear();
                }
            }
            Ok(Event::Empty(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"tab" {
                    current_para.push('\t');
                } else if name == b"br" {
                    current_para.push('\n');
                }
            }
            Ok(Event::Text(ref e)) if in_text => {
                let t = e.xml_content(quick_xml::XmlVersion::default());
                current_para.push_str(&t);
            }
            Ok(Event::End(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"t" {
                    in_text = false;
                } else if name == b"p" {
                    paragraphs.push(current_para.clone());
                    current_para.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    paragraphs.join("\n")
}

/// Semantic diff for Excel (`.xlsx`) workbooks (sheet-level & cell-level).
fn diff_xlsx(
    old: &BTreeMap<String, Vec<u8>>,
    new: &BTreeMap<String, Vec<u8>>,
) -> Vec<SemanticChange> {
    let mut changes = Vec::new();

    let old_ss = old
        .get("xl/sharedStrings.xml")
        .map(|b| parse_xlsx_shared_strings(b))
        .unwrap_or_default();
    let new_ss = new
        .get("xl/sharedStrings.xml")
        .map(|b| parse_xlsx_shared_strings(b))
        .unwrap_or_default();

    let old_sheets = collect_xlsx_sheets(old, &old_ss);
    let new_sheets = collect_xlsx_sheets(new, &new_ss);

    let all_sheet_names: BTreeSet<&String> = old_sheets.keys().chain(new_sheets.keys()).collect();
    for sheet_name in all_sheet_names {
        match (old_sheets.get(sheet_name), new_sheets.get(sheet_name)) {
            (None, Some(ncells)) => {
                changes.push(
                    SemanticChange::new(
                        format!("sheet:{sheet_name}"),
                        ChangeKind::Added,
                        ChangeCategory::Sheet,
                        format!("Added worksheet '{sheet_name}' ({} cell(s))", ncells.len()),
                        Vec::new(),
                    )
                    .with_section(Some(sheet_name.clone())),
                );
            }
            (Some(ocells), None) => {
                changes.push(
                    SemanticChange::new(
                        format!("sheet:{sheet_name}"),
                        ChangeKind::Removed,
                        ChangeCategory::Sheet,
                        format!("Removed worksheet '{sheet_name}' ({} cell(s))", ocells.len()),
                        Vec::new(),
                    )
                    .with_section(Some(sheet_name.clone())),
                );
            }
            (Some(ocells), Some(ncells)) if ocells != ncells => {
                let all_refs: BTreeSet<&String> = ocells.keys().chain(ncells.keys()).collect();
                for cell_ref in all_refs {
                    match (ocells.get(cell_ref), ncells.get(cell_ref)) {
                        (None, Some(nv)) => {
                            changes.push(
                                SemanticChange::new(
                                    format!("sheet:{sheet_name}!{cell_ref}"),
                                    ChangeKind::Added,
                                    ChangeCategory::Cell,
                                    format!("Cell {sheet_name}!{cell_ref} added: '{nv}'"),
                                    Vec::new(),
                                )
                                .with_section(Some(sheet_name.clone())),
                            );
                        }
                        (Some(ov), None) => {
                            changes.push(
                                SemanticChange::new(
                                    format!("sheet:{sheet_name}!{cell_ref}"),
                                    ChangeKind::Removed,
                                    ChangeCategory::Cell,
                                    format!("Cell {sheet_name}!{cell_ref} cleared (was '{ov}')"),
                                    Vec::new(),
                                )
                                .with_section(Some(sheet_name.clone())),
                            );
                        }
                        (Some(ov), Some(nv)) if ov != nv => {
                            changes.push(
                                SemanticChange::new(
                                    format!("sheet:{sheet_name}!{cell_ref}"),
                                    ChangeKind::Modified,
                                    ChangeCategory::Cell,
                                    format!("Cell {sheet_name}!{cell_ref}: '{ov}' -> '{nv}'"),
                                    Vec::new(),
                                )
                                .with_section(Some(sheet_name.clone())),
                            );
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    diff_xml_metadata(old, new, "docProps/core.xml", &mut changes);

    if changes.is_empty() {
        changes.extend(diff_generic_entries(old, new));
    }

    changes
}

fn parse_xlsx_shared_strings(xml: &[u8]) -> Vec<String> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut strings = Vec::new();
    let mut current = String::new();
    let mut in_si = false;
    let mut in_t = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"si" {
                    in_si = true;
                    current.clear();
                } else if name == b"t" && in_si {
                    in_t = true;
                }
            }
            Ok(Event::Text(ref e)) if in_t => {
                let t = e.xml_content(quick_xml::XmlVersion::default());
                current.push_str(&t);
            }
            Ok(Event::End(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"t" {
                    in_t = false;
                } else if name == b"si" {
                    in_si = false;
                    strings.push(current.clone());
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    strings
}

fn collect_xlsx_sheets(
    entries: &BTreeMap<String, Vec<u8>>,
    shared_strings: &[String],
) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut sheet_names = Vec::new();
    if let Some(wb_xml) = entries.get("xl/workbook.xml") {
        let mut reader = Reader::from_reader(wb_xml.as_slice());
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Empty(ref e)) | Ok(Event::Start(ref e)) => {
                    if local_name(e.name().as_ref()) == b"sheet" {
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == b"name"
                                && let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::default())
                            {
                                sheet_names.push(val.into_owned());
                            }
                        }
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    let mut sheet_files: Vec<(usize, &String, &Vec<u8>)> = entries
        .iter()
        .filter_map(|(k, v)| {
            let rest = k.strip_prefix("xl/worksheets/sheet")?.strip_suffix(".xml")?;
            let idx = rest.parse::<usize>().ok()?;
            Some((idx, k, v))
        })
        .collect();
    sheet_files.sort_by_key(|(idx, _, _)| *idx);

    let mut result = BTreeMap::new();
    for (idx, _path, xml) in sheet_files {
        let name = sheet_names
            .get(idx.saturating_sub(1))
            .cloned()
            .unwrap_or_else(|| format!("Sheet{idx}"));
        result.insert(name, parse_xlsx_worksheet(xml, shared_strings));
    }
    result
}

fn parse_xlsx_worksheet(xml: &[u8], shared_strings: &[String]) -> BTreeMap<String, String> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut cells = BTreeMap::new();

    let mut cell_ref = String::new();
    let mut cell_type = String::new();
    let mut formula = String::new();
    let mut value = String::new();
    let mut in_v = false;
    let mut in_f = false;
    let mut in_t = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"c" {
                    cell_ref.clear();
                    cell_type.clear();
                    formula.clear();
                    value.clear();
                    for attr in e.attributes().flatten() {
                        match local_name(attr.key.as_ref()) {
                            b"r" => {
                                if let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::default()) {
                                    cell_ref = v.into_owned();
                                }
                            }
                            b"t" => {
                                if let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::default()) {
                                    cell_type = v.into_owned();
                                }
                            }
                            _ => {}
                        }
                    }
                } else if name == b"v" {
                    in_v = true;
                } else if name == b"f" {
                    in_f = true;
                } else if name == b"t" {
                    in_t = true;
                }
            }
            Ok(Event::Text(ref e)) => {
                let t = e.xml_content(quick_xml::XmlVersion::default());
                if in_v || in_t {
                    value.push_str(&t);
                } else if in_f {
                    formula.push_str(&t);
                }
            }
            Ok(Event::End(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"v" {
                    in_v = false;
                } else if name == b"f" {
                    in_f = false;
                } else if name == b"t" {
                    in_t = false;
                } else if name == b"c" && !cell_ref.is_empty() {
                    let resolved = if cell_type == "s" {
                        value
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| shared_strings.get(i))
                            .cloned()
                            .unwrap_or_else(|| value.clone())
                    } else {
                        value.clone()
                    };
                    let display = if !formula.is_empty() {
                        if resolved.is_empty() {
                            format!("={formula}")
                        } else {
                            format!("={formula} ({resolved})")
                        }
                    } else {
                        resolved
                    };
                    if !display.is_empty() {
                        cells.insert(cell_ref.clone(), display);
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    cells
}

/// Semantic diff for PowerPoint (`.pptx`) presentations (slide-by-slide).
fn diff_pptx(
    old: &BTreeMap<String, Vec<u8>>,
    new: &BTreeMap<String, Vec<u8>>,
) -> Vec<SemanticChange> {
    let mut changes = Vec::new();

    let old_slides = collect_pptx_slides(old);
    let new_slides = collect_pptx_slides(new);

    let all_nums: BTreeSet<usize> = old_slides.keys().chain(new_slides.keys()).copied().collect();
    for num in all_nums {
        match (old_slides.get(&num), new_slides.get(&num)) {
            (None, Some(ntext)) => {
                changes.push(
                    SemanticChange::new(
                        format!("slide:{num}"),
                        ChangeKind::Added,
                        ChangeCategory::Slide,
                        format!("Added slide {num}"),
                        compute_text_hunks("", ntext, 0),
                    )
                    .with_page(Some(num)),
                );
            }
            (Some(otext), None) => {
                changes.push(
                    SemanticChange::new(
                        format!("slide:{num}"),
                        ChangeKind::Removed,
                        ChangeCategory::Slide,
                        format!("Removed slide {num}"),
                        compute_text_hunks(otext, "", 0),
                    )
                    .with_page(Some(num)),
                );
            }
            (Some(otext), Some(ntext)) if otext != ntext => {
                let hunks = compute_text_hunks(otext, ntext, 1);
                changes.push(
                    SemanticChange::new(
                        format!("slide:{num}"),
                        ChangeKind::Modified,
                        ChangeCategory::Slide,
                        format!("Slide {num} text modified ({} hunk(s))", hunks.len()),
                        hunks,
                    )
                    .with_page(Some(num)),
                );
            }
            _ => {}
        }
    }

    let all_media: BTreeSet<&String> = old
        .keys()
        .chain(new.keys())
        .filter(|k| k.starts_with("ppt/media/"))
        .collect();
    for key in all_media {
        let cat = classify_part_category(key);
        match (old.get(key), new.get(key)) {
            (None, Some(nb)) => changes.push(SemanticChange::new(
                key.clone(),
                ChangeKind::Added,
                cat,
                format!("Added {} '{key}' ({} bytes)", part_label(key), nb.len()),
                Vec::new(),
            )),
            (Some(ob), None) => changes.push(SemanticChange::new(
                key.clone(),
                ChangeKind::Removed,
                cat,
                format!("Removed {} '{key}' ({} bytes)", part_label(key), ob.len()),
                Vec::new(),
            )),
            (Some(ob), Some(nb)) if ob != nb => changes.push(SemanticChange::new(
                key.clone(),
                ChangeKind::Modified,
                cat,
                format!(
                    "Modified {} '{key}' ({} -> {} bytes)",
                    part_label(key),
                    ob.len(),
                    nb.len()
                ),
                Vec::new(),
            )),
            _ => {}
        }
    }

    diff_xml_metadata(old, new, "docProps/core.xml", &mut changes);

    if changes.is_empty() {
        changes.extend(diff_generic_entries(old, new));
    }

    changes
}

fn collect_pptx_slides(entries: &BTreeMap<String, Vec<u8>>) -> BTreeMap<usize, String> {
    let mut slides = BTreeMap::new();
    for (k, v) in entries {
        if let Some(num) = k
            .strip_prefix("ppt/slides/slide")
            .and_then(|s| s.strip_suffix(".xml"))
            .and_then(|s| s.parse::<usize>().ok())
        {
            slides.insert(num, extract_drawingml_text(v));
        }
    }
    slides
}

/// Extract paragraphs from DrawingML (`<a:p>` / `<a:t>`).
fn extract_drawingml_text(xml: &[u8]) -> String {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut paras = Vec::new();
    let mut current = String::new();
    let mut in_t = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"t" {
                    in_t = true;
                } else if name == b"p" {
                    current.clear();
                }
            }
            Ok(Event::Text(ref e)) if in_t => {
                let t = e.xml_content(quick_xml::XmlVersion::default());
                current.push_str(&t);
            }
            Ok(Event::End(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"t" {
                    in_t = false;
                } else if name == b"p" {
                    if !current.is_empty() {
                        paras.push(current.clone());
                    }
                    current.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    paras.join("\n")
}

pub(crate) fn diff_xml_metadata(
    old: &BTreeMap<String, Vec<u8>>,
    new: &BTreeMap<String, Vec<u8>>,
    part: &str,
    changes: &mut Vec<SemanticChange>,
) {
    let old_meta = old.get(part).map(|b| parse_flat_xml_fields(b)).unwrap_or_default();
    let new_meta = new.get(part).map(|b| parse_flat_xml_fields(b)).unwrap_or_default();
    let all_fields: BTreeSet<&String> = old_meta.keys().chain(new_meta.keys()).collect();
    for field in all_fields {
        match (old_meta.get(field), new_meta.get(field)) {
            (None, Some(nv)) => changes.push(SemanticChange::new(
                format!("metadata:{field}"),
                ChangeKind::Added,
                ChangeCategory::Metadata,
                format!("Metadata '{field}' set to '{nv}'"),
                Vec::new(),
            )),
            (Some(ov), None) => changes.push(SemanticChange::new(
                format!("metadata:{field}"),
                ChangeKind::Removed,
                ChangeCategory::Metadata,
                format!("Metadata '{field}' removed (was '{ov}')"),
                Vec::new(),
            )),
            (Some(ov), Some(nv)) if ov != nv => changes.push(SemanticChange::new(
                format!("metadata:{field}"),
                ChangeKind::Modified,
                ChangeCategory::Metadata,
                format!("Metadata '{field}': '{ov}' -> '{nv}'"),
                Vec::new(),
            )),
            _ => {}
        }
    }
}

fn parse_flat_xml_fields(xml: &[u8]) -> BTreeMap<String, String> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut fields = BTreeMap::new();
    let mut current_tag = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                current_tag = String::from_utf8_lossy(local_name(e.name().as_ref())).into_owned();
            }
            Ok(Event::Text(ref e)) if !current_tag.is_empty() => {
                let t = e.xml_content(quick_xml::XmlVersion::default());
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    fields.insert(current_tag.clone(), trimmed.to_string());
                }
            }
            Ok(Event::End(_)) => {
                current_tag.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    fields
}

pub(crate) fn diff_generic_entries(
    old: &BTreeMap<String, Vec<u8>>,
    new: &BTreeMap<String, Vec<u8>>,
) -> Vec<SemanticChange> {
    let mut changes = Vec::new();
    let all_keys: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    for key in all_keys {
        let cat = classify_part_category(key);
        match (old.get(key), new.get(key)) {
            (None, Some(nb)) => changes.push(SemanticChange::new(
                key.clone(),
                ChangeKind::Added,
                cat,
                format!("Added '{key}' ({} bytes)", nb.len()),
                Vec::new(),
            )),
            (Some(ob), None) => changes.push(SemanticChange::new(
                key.clone(),
                ChangeKind::Removed,
                cat,
                format!("Removed '{key}' ({} bytes)", ob.len()),
                Vec::new(),
            )),
            (Some(ob), Some(nb)) if ob != nb => changes.push(SemanticChange::new(
                key.clone(),
                ChangeKind::Modified,
                cat,
                format!("Modified '{key}' ({} -> {} bytes)", ob.len(), nb.len()),
                Vec::new(),
            )),
            _ => {}
        }
    }
    changes
}

#[inline]
pub(crate) fn local_name(full: &str) -> &[u8] {
    let bytes = full.as_bytes();
    match bytes.iter().rposition(|&b| b == b':') {
        Some(pos) => &bytes[pos + 1..],
        None => bytes,
    }
}
