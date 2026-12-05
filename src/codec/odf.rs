use std::collections::{BTreeMap, BTreeSet};

use quick_xml::events::Event;
use quick_xml::Reader;

use crate::codec::ooxml::{
    classify_part_category, diff_generic_entries, diff_xml_metadata, local_name, part_label,
};
use crate::codec::zip_container::{decompose_zip_document, load_zip_entries};
use crate::codec::DocumentCodec;
use crate::diff::{compute_text_hunks, ChangeCategory, ChangeKind, DocumentDiff, SemanticChange};
use crate::error::Result;
use crate::model::{DocumentFormat, DocumentSnapshot};
use crate::store::ObjectStore;

/// Codec for OpenDocument Format (ODF) documents:
/// - Writer (`.odt`)
/// - Calc (`.ods`)
/// - Impress (`.odp`)
pub struct OdfCodec;

impl DocumentCodec for OdfCodec {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Odt
    }

    fn supports(&self, format: &DocumentFormat) -> bool {
        matches!(
            format,
            DocumentFormat::Odt | DocumentFormat::Ods | DocumentFormat::Odp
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

        let mut changes = match new.format {
            DocumentFormat::Odt => diff_odt(&old_entries, &new_entries),
            DocumentFormat::Ods => diff_ods(&old_entries, &new_entries),
            DocumentFormat::Odp => diff_odp(&old_entries, &new_entries),
            _ => diff_generic_entries(&old_entries, &new_entries),
        };

        diff_xml_metadata(&old_entries, &new_entries, "meta.xml", &mut changes);

        let all_keys: BTreeSet<&String> = old_entries.keys().chain(new_entries.keys()).collect();
        for key in all_keys {
            if key == "content.xml" || key == "meta.xml" {
                continue;
            }
            let cat = classify_part_category(key);
            match (old_entries.get(key), new_entries.get(key)) {
                (None, Some(nb)) => changes.push(SemanticChange::new(
                    key.clone(),
                    ChangeKind::Added,
                    cat,
                    format!("Added ODF {} '{key}' ({} bytes)", part_label(key), nb.len()),
                    Vec::new(),
                )),
                (Some(ob), None) => changes.push(SemanticChange::new(
                    key.clone(),
                    ChangeKind::Removed,
                    cat,
                    format!("Removed ODF {} '{key}' ({} bytes)", part_label(key), ob.len()),
                    Vec::new(),
                )),
                (Some(ob), Some(nb)) if ob != nb => changes.push(SemanticChange::new(
                    key.clone(),
                    ChangeKind::Modified,
                    cat,
                    format!(
                        "Modified ODF {} '{key}' ({} -> {} bytes)",
                        part_label(key),
                        ob.len(),
                        nb.len()
                    ),
                    Vec::new(),
                )),
                _ => {}
            }
        }

        if changes.is_empty() {
            changes.extend(diff_generic_entries(&old_entries, &new_entries));
        }

        Ok(DocumentDiff {
            format: new.format.clone(),
            identical: false,
            old_size: old.original_size,
            new_size: new.original_size,
            changes,
        })
    }
}

const DEFAULT_ODT_SECTION: &str = "(Document Body)";

/// Semantic diff for ODF Writer (`.odt`): groups `<text:p>` under `<text:h>` headings.
fn diff_odt(
    old: &BTreeMap<String, Vec<u8>>,
    new: &BTreeMap<String, Vec<u8>>,
) -> Vec<SemanticChange> {
    let old_secs = old
        .get("content.xml")
        .map(|b| extract_odf_sections(b))
        .unwrap_or_default();
    let new_secs = new
        .get("content.xml")
        .map(|b| extract_odf_sections(b))
        .unwrap_or_default();

    let mut changes = Vec::new();
    let all_secs: BTreeSet<&String> = old_secs.keys().chain(new_secs.keys()).collect();
    for sec in all_secs {
        let is_default = sec == DEFAULT_ODT_SECTION;
        let loc = if is_default {
            "content.xml".to_string()
        } else {
            format!("section:{sec}")
        };
        let sec_opt = if is_default { None } else { Some(sec.clone()) };
        match (old_secs.get(sec), new_secs.get(sec)) {
            (None, Some(nl)) => {
                let text = nl.join("\n");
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
                        format!("Added new section '{sec}' ({} line(s))", nl.len()),
                        hunks,
                    )
                    .with_section(sec_opt),
                );
            }
            (Some(ol), None) => {
                let text = ol.join("\n");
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
                        format!("Removed section '{sec}'"),
                        hunks,
                    )
                    .with_section(sec_opt),
                );
            }
            (Some(ol), Some(nl)) if ol != nl => {
                let hunks = compute_text_hunks(&ol.join("\n"), &nl.join("\n"), 2);
                let summary = if is_default {
                    format!("Document text changed ({} hunk(s))", hunks.len())
                } else {
                    format!("Modified lines under section '{sec}' ({} hunk(s))", hunks.len())
                };
                changes.push(
                    SemanticChange::new(loc, ChangeKind::Modified, ChangeCategory::Text, summary, hunks)
                        .with_section(sec_opt),
                );
            }
            _ => {}
        }
    }
    changes
}

fn extract_odf_sections(xml: &[u8]) -> BTreeMap<String, Vec<String>> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut sections: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut current_sec = DEFAULT_ODT_SECTION.to_string();
    let mut current = String::new();
    let mut in_p = false;
    let mut in_h = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"h" {
                    in_h = true;
                    current.clear();
                } else if name == b"p" {
                    in_p = true;
                    current.clear();
                }
            }
            Ok(Event::Empty(ref e)) if in_p || in_h => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"s" {
                    current.push(' ');
                } else if name == b"tab" {
                    current.push('\t');
                } else if name == b"line-break" {
                    current.push('\n');
                }
            }
            Ok(Event::Text(ref e)) if in_p || in_h => {
                let t = e.xml_content(quick_xml::XmlVersion::default());
                current.push_str(&t);
            }
            Ok(Event::End(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"h" && in_h {
                    in_h = false;
                    let heading = current.trim().to_string();
                    if !heading.is_empty() {
                        current_sec = heading.clone();
                        sections.entry(heading).or_default();
                    }
                    current.clear();
                } else if name == b"p" && in_p {
                    in_p = false;
                    if !current.is_empty() {
                        sections.entry(current_sec.clone()).or_default().push(current.clone());
                    }
                    current.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    sections
}

/// Semantic diff for ODF Calc (`.ods`): sheet & cell-level diff.
fn diff_ods(
    old: &BTreeMap<String, Vec<u8>>,
    new: &BTreeMap<String, Vec<u8>>,
) -> Vec<SemanticChange> {
    let old_sheets = old
        .get("content.xml")
        .map(|b| parse_ods_sheets(b))
        .unwrap_or_default();
    let new_sheets = new
        .get("content.xml")
        .map(|b| parse_ods_sheets(b))
        .unwrap_or_default();

    let mut changes = Vec::new();
    let all_names: BTreeSet<&String> = old_sheets.keys().chain(new_sheets.keys()).collect();
    for sheet in all_names {
        match (old_sheets.get(sheet), new_sheets.get(sheet)) {
            (None, Some(nc)) => changes.push(
                SemanticChange::new(
                    format!("sheet:{sheet}"),
                    ChangeKind::Added,
                    ChangeCategory::Sheet,
                    format!("Added sheet '{sheet}' ({} cell(s))", nc.len()),
                    Vec::new(),
                )
                .with_section(Some(sheet.clone())),
            ),
            (Some(oc), None) => changes.push(
                SemanticChange::new(
                    format!("sheet:{sheet}"),
                    ChangeKind::Removed,
                    ChangeCategory::Sheet,
                    format!("Removed sheet '{sheet}' ({} cell(s))", oc.len()),
                    Vec::new(),
                )
                .with_section(Some(sheet.clone())),
            ),
            (Some(oc), Some(nc)) if oc != nc => {
                let all_cells: BTreeSet<&String> = oc.keys().chain(nc.keys()).collect();
                for cell_ref in all_cells {
                    match (oc.get(cell_ref), nc.get(cell_ref)) {
                        (None, Some(nv)) => changes.push(
                            SemanticChange::new(
                                format!("sheet:{sheet}!{cell_ref}"),
                                ChangeKind::Added,
                                ChangeCategory::Cell,
                                format!("Cell {sheet}!{cell_ref} added: '{nv}'"),
                                Vec::new(),
                            )
                            .with_section(Some(sheet.clone())),
                        ),
                        (Some(ov), None) => changes.push(
                            SemanticChange::new(
                                format!("sheet:{sheet}!{cell_ref}"),
                                ChangeKind::Removed,
                                ChangeCategory::Cell,
                                format!("Cell {sheet}!{cell_ref} cleared (was '{ov}')"),
                                Vec::new(),
                            )
                            .with_section(Some(sheet.clone())),
                        ),
                        (Some(ov), Some(nv)) if ov != nv => changes.push(
                            SemanticChange::new(
                                format!("sheet:{sheet}!{cell_ref}"),
                                ChangeKind::Modified,
                                ChangeCategory::Cell,
                                format!("Cell {sheet}!{cell_ref}: '{ov}' -> '{nv}'"),
                                Vec::new(),
                            )
                            .with_section(Some(sheet.clone())),
                        ),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    changes
}

fn parse_ods_sheets(xml: &[u8]) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut sheets: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();

    let mut current_sheet: Option<String> = None;
    let mut current_cells: BTreeMap<String, String> = BTreeMap::new();
    let mut row_idx = 0usize;
    let mut col_idx = 0usize;
    let mut cell_repeat = 1usize;
    let mut cell_formula = String::new();
    let mut cell_text = String::new();
    let mut in_cell = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"table" {
                    let mut sheet_name = format!("Sheet{}", sheets.len() + 1);
                    for attr in e.attributes().flatten() {
                        if local_name(attr.key.as_ref()) == b"name"
                            && let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::default())
                        {
                            sheet_name = v.into_owned();
                        }
                    }
                    current_sheet = Some(sheet_name);
                    current_cells.clear();
                    row_idx = 0;
                } else if name == b"table-row" {
                    row_idx += 1;
                    col_idx = 0;
                } else if name == b"table-cell" {
                    in_cell = true;
                    cell_repeat = 1;
                    cell_formula.clear();
                    cell_text.clear();
                    for attr in e.attributes().flatten() {
                        match local_name(attr.key.as_ref()) {
                            b"number-columns-repeated" => {
                                if let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::default()) {
                                    cell_repeat = v.parse::<usize>().unwrap_or(1).min(1024);
                                }
                            }
                            b"formula" => {
                                if let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::default()) {
                                    cell_formula = v.into_owned();
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::Empty(ref e)) => {
                if local_name(e.name().as_ref()) == b"table-cell" {
                    let mut rep = 1usize;
                    for attr in e.attributes().flatten() {
                        if local_name(attr.key.as_ref()) == b"number-columns-repeated"
                            && let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::default())
                        {
                            rep = v.parse::<usize>().unwrap_or(1).min(1024);
                        }
                    }
                    col_idx += rep;
                }
            }
            Ok(Event::Text(ref e)) if in_cell => {
                let t = e.xml_content(quick_xml::XmlVersion::default());
                cell_text.push_str(&t);
            }
            Ok(Event::End(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"table-cell" && in_cell {
                    in_cell = false;
                    let display = if !cell_formula.is_empty() {
                        if cell_text.is_empty() {
                            cell_formula.clone()
                        } else {
                            format!("{cell_formula} ({cell_text})")
                        }
                    } else {
                        cell_text.clone()
                    };
                    if !display.is_empty() {
                        for r in 0..cell_repeat {
                            let col_label = col_index_to_letters(col_idx + r);
                            current_cells.insert(format!("{col_label}{row_idx}"), display.clone());
                        }
                    }
                    col_idx += cell_repeat;
                } else if name == b"table"
                    && let Some(sname) = current_sheet.take()
                {
                    sheets.insert(sname, std::mem::take(&mut current_cells));
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    sheets
}

fn col_index_to_letters(mut col: usize) -> String {
    let mut chars = Vec::new();
    loop {
        chars.push((b'A' + (col % 26) as u8) as char);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    chars.into_iter().rev().collect()
}

/// Semantic diff for ODF Impress (`.odp`): slide-by-slide (`<draw:page>`).
fn diff_odp(
    old: &BTreeMap<String, Vec<u8>>,
    new: &BTreeMap<String, Vec<u8>>,
) -> Vec<SemanticChange> {
    let old_slides = old
        .get("content.xml")
        .map(|b| parse_odp_slides(b))
        .unwrap_or_default();
    let new_slides = new
        .get("content.xml")
        .map(|b| parse_odp_slides(b))
        .unwrap_or_default();

    let mut changes = Vec::new();
    let max_len = old_slides.len().max(new_slides.len());
    for i in 0..max_len {
        let slide_num = i + 1;
        match (old_slides.get(i), new_slides.get(i)) {
            (None, Some(nt)) => changes.push(
                SemanticChange::new(
                    format!("slide:{slide_num}"),
                    ChangeKind::Added,
                    ChangeCategory::Slide,
                    format!("Added slide {slide_num}"),
                    compute_text_hunks("", nt, 0),
                )
                .with_page(Some(slide_num)),
            ),
            (Some(ot), None) => changes.push(
                SemanticChange::new(
                    format!("slide:{slide_num}"),
                    ChangeKind::Removed,
                    ChangeCategory::Slide,
                    format!("Removed slide {slide_num}"),
                    compute_text_hunks(ot, "", 0),
                )
                .with_page(Some(slide_num)),
            ),
            (Some(ot), Some(nt)) if ot != nt => {
                let hunks = compute_text_hunks(ot, nt, 1);
                changes.push(
                    SemanticChange::new(
                        format!("slide:{slide_num}"),
                        ChangeKind::Modified,
                        ChangeCategory::Slide,
                        format!("Slide {slide_num} modified ({} hunk(s))", hunks.len()),
                        hunks,
                    )
                    .with_page(Some(slide_num)),
                );
            }
            _ => {}
        }
    }
    changes
}

fn parse_odp_slides(xml: &[u8]) -> Vec<String> {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut slides = Vec::new();
    let mut current_slide = Vec::new();
    let mut current_para = String::new();
    let mut in_page = false;
    let mut in_para = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"page" {
                    in_page = true;
                    current_slide.clear();
                } else if in_page && (name == b"p" || name == b"h") {
                    in_para = true;
                    current_para.clear();
                }
            }
            Ok(Event::Text(ref e)) if in_page && in_para => {
                let t = e.xml_content(quick_xml::XmlVersion::default());
                current_para.push_str(&t);
            }
            Ok(Event::End(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"page" && in_page {
                    in_page = false;
                    slides.push(current_slide.join("\n"));
                } else if (name == b"p" || name == b"h") && in_para {
                    in_para = false;
                    if !current_para.is_empty() {
                        current_slide.push(current_para.clone());
                    }
                    current_para.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    slides
}
