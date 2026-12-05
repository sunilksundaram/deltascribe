use std::collections::{BTreeMap, BTreeSet};

use quick_xml::events::Event;
use quick_xml::Reader;

use crate::codec::ooxml::local_name;
use crate::codec::{previous_segment_hints, reconstruct_default, DocumentCodec};
use crate::diff::{compute_text_hunks, ChangeCategory, ChangeKind, DocumentDiff, SemanticChange};
use crate::error::Result;
use crate::hash::ObjectId;
use crate::model::{DocumentFormat, DocumentSegment, DocumentSnapshot, SegmentEncoding};
use crate::store::ObjectStore;

/// Bit-exact 2D vector & CAD codec for SVG (`.svg`) and AutoCAD DXF (`.dxf`).
pub struct Cad2dCodec;

impl DocumentCodec for Cad2dCodec {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Svg
    }

    fn supports(&self, format: &DocumentFormat) -> bool {
        matches!(format, DocumentFormat::Svg | DocumentFormat::Dxf)
    }

    fn decompose(
        &self,
        format: DocumentFormat,
        data: &[u8],
        store: &ObjectStore,
        previous: Option<&DocumentSnapshot>,
    ) -> Result<DocumentSnapshot> {
        let prev_hints = previous_segment_hints(previous);
        let mut segments = Vec::new();
        let mut metadata = BTreeMap::new();

        match format {
            DocumentFormat::Dxf => {
                let ranges = split_dxf_sections(data);
                metadata.insert("dxf_sections".into(), ranges.len().to_string());
                for (key, start, end) in ranges {
                    let slice = &data[start..end];
                    let hint = prev_hints.get(&key).and_then(|(r, _)| *r);
                    let blob_id = store.put_blob(slice, hint)?;
                    segments.push(DocumentSegment {
                        key,
                        raw_len: slice.len() as u64,
                        encoding: SegmentEncoding::Raw { blob_id },
                    });
                }
            }
            _ => {
                let key = "svg:document".to_string();
                let hint = prev_hints.get(&key).and_then(|(r, _)| *r);
                let blob_id = store.put_blob(data, hint)?;
                segments.push(DocumentSegment {
                    key,
                    raw_len: data.len() as u64,
                    encoding: SegmentEncoding::Raw { blob_id },
                });
            }
        }

        Ok(DocumentSnapshot {
            format,
            original_hash: ObjectId::from_bytes(data),
            original_size: data.len() as u64,
            segments,
            metadata,
        })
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

        let old_bytes = reconstruct_default(old, store)?;
        let new_bytes = reconstruct_default(new, store)?;

        let changes = match new.format {
            DocumentFormat::Svg => diff_svg(&old_bytes, &new_bytes),
            DocumentFormat::Dxf => diff_dxf(&old_bytes, &new_bytes),
            _ => Vec::new(),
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

// ---- SVG ----

struct SvgSummary {
    canvas_attrs: BTreeMap<String, String>,
    elements_by_id: BTreeMap<String, String>,
    tag_counts: BTreeMap<String, usize>,
}

fn parse_svg_summary(xml: &[u8]) -> SvgSummary {
    let mut reader = Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut canvas_attrs = BTreeMap::new();
    let mut elements_by_id = BTreeMap::new();
    let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                let qname = e.name();
                let tag = String::from_utf8_lossy(local_name(qname.as_ref())).into_owned();
                *tag_counts.entry(tag.clone()).or_insert(0) += 1;

                let mut id_val: Option<String> = None;
                let mut attr_pairs = BTreeMap::new();
                for attr in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(local_name(attr.key.as_ref())).into_owned();
                    if let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::default()) {
                        let v_str = v.into_owned();
                        if tag == "svg" && matches!(k.as_str(), "width" | "height" | "viewBox") {
                            canvas_attrs.insert(k.clone(), v_str.clone());
                        }
                        if k == "id" {
                            id_val = Some(v_str.clone());
                        }
                        attr_pairs.insert(k, v_str);
                    }
                }
                if let Some(id) = id_val {
                    let sig = format!("<{tag} {:?}>", attr_pairs);
                    elements_by_id.insert(id, sig);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    SvgSummary {
        canvas_attrs,
        elements_by_id,
        tag_counts,
    }
}

fn diff_svg(old: &[u8], new: &[u8]) -> Vec<SemanticChange> {
    let mut changes = Vec::new();
    let os = parse_svg_summary(old);
    let ns = parse_svg_summary(new);

    // Canvas attribute changes
    let all_canvas: BTreeSet<&String> = os
        .canvas_attrs
        .keys()
        .chain(ns.canvas_attrs.keys())
        .collect();
    for attr in all_canvas {
        if os.canvas_attrs.get(attr) != ns.canvas_attrs.get(attr) {
            changes.push(SemanticChange::new(
                format!("svg:canvas:{attr}"),
                ChangeKind::Modified,
                ChangeCategory::Metadata,
                format!(
                    "Canvas '{attr}': {:?} -> {:?}",
                    os.canvas_attrs.get(attr),
                    ns.canvas_attrs.get(attr)
                ),
                Vec::new(),
            ));
        }
    }

    // Named elements / layers by id
    let all_ids: BTreeSet<&String> = os
        .elements_by_id
        .keys()
        .chain(ns.elements_by_id.keys())
        .collect();
    for id in all_ids {
        match (os.elements_by_id.get(id), ns.elements_by_id.get(id)) {
            (None, Some(_)) => changes.push(SemanticChange::new(
                format!("svg:id:{id}"),
                ChangeKind::Added,
                ChangeCategory::Element,
                format!("Added SVG element #{id}"),
                Vec::new(),
            )),
            (Some(_), None) => changes.push(SemanticChange::new(
                format!("svg:id:{id}"),
                ChangeKind::Removed,
                ChangeCategory::Element,
                format!("Removed SVG element #{id}"),
                Vec::new(),
            )),
            (Some(ov), Some(nv)) if ov != nv => changes.push(SemanticChange::new(
                format!("svg:id:{id}"),
                ChangeKind::Modified,
                ChangeCategory::Element,
                format!("Modified SVG element #{id}"),
                Vec::new(),
            )),
            _ => {}
        }
    }

    // Element tag count deltas
    let all_tags: BTreeSet<&String> = os.tag_counts.keys().chain(ns.tag_counts.keys()).collect();
    for tag in all_tags {
        let oc = *os.tag_counts.get(tag).unwrap_or(&0);
        let nc = *ns.tag_counts.get(tag).unwrap_or(&0);
        if oc != nc {
            changes.push(SemanticChange::new(
                format!("svg:tag:{tag}"),
                ChangeKind::Modified,
                ChangeCategory::Element,
                format!("SVG <{tag}> count: {oc} -> {nc}"),
                Vec::new(),
            ));
        }
    }

    // Unified text hunks for exact XML line changes
    if let (Ok(old_str), Ok(new_str)) = (std::str::from_utf8(old), std::str::from_utf8(new)) {
        let hunks = compute_text_hunks(old_str, new_str, 2);
        if !hunks.is_empty() {
            changes.push(SemanticChange::new(
                "svg:xml",
                ChangeKind::Modified,
                ChangeCategory::Text,
                format!("SVG markup changed ({} hunk(s))", hunks.len()),
                hunks,
            ));
        }
    }

    changes
}

// ---- DXF ----

/// Split an ASCII DXF file at `0 / SECTION` boundaries so unchanged sections
/// (e.g. `TABLES`, `BLOCKS`, `HEADER`) deduplicate cleanly.
fn split_dxf_sections(data: &[u8]) -> Vec<(String, usize, usize)> {
    let Ok(text) = std::str::from_utf8(data) else {
        return vec![("dxf:raw".into(), 0, data.len())];
    };

    // Walk line offsets looking for group code `0` followed by `SECTION` then `2` + `<NAME>`.
    let mut line_starts = Vec::new();
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        line_starts.push((offset, line.trim()));
        offset += line.len();
    }

    let mut cuts: Vec<(usize, String)> = Vec::new();
    let mut i = 0usize;
    while i + 3 < line_starts.len() {
        if line_starts[i].1 == "0" && line_starts[i + 1].1 == "SECTION" && line_starts[i + 2].1 == "2"
        {
            let sec_name = line_starts[i + 3].1.to_string();
            cuts.push((line_starts[i].0, format!("dxf:section:{sec_name}")));
            i += 4;
            continue;
        }
        i += 1;
    }

    if cuts.is_empty() {
        return vec![("dxf:raw".into(), 0, data.len())];
    }

    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    for (idx, (cut_pos, key)) in cuts.iter().enumerate() {
        if *cut_pos > cursor {
            ranges.push(("dxf:preamble".into(), cursor, *cut_pos));
        }
        let end = cuts.get(idx + 1).map(|(p, _)| *p).unwrap_or(data.len());
        ranges.push((key.clone(), *cut_pos, end));
        cursor = end;
    }
    ranges
}

struct DxfSummary {
    layers: BTreeSet<String>,
    entity_counts: BTreeMap<String, usize>,
}

fn parse_dxf_summary(data: &[u8]) -> DxfSummary {
    let mut layers = BTreeSet::new();
    let mut entity_counts: BTreeMap<String, usize> = BTreeMap::new();
    let Ok(text) = std::str::from_utf8(data) else {
        return DxfSummary {
            layers,
            entity_counts,
        };
    };

    let lines: Vec<&str> = text.lines().map(|l| l.trim()).collect();
    let mut current_section = "";
    let mut in_layer = false;
    let mut i = 0usize;

    while i + 1 < lines.len() {
        let code = lines[i];
        let val = lines[i + 1];
        i += 2;

        if code == "0" && val == "SECTION" && i + 1 < lines.len() && lines[i] == "2" {
            current_section = lines[i + 1];
            i += 2;
            continue;
        }
        if code == "0" && val == "ENDSEC" {
            current_section = "";
            in_layer = false;
            continue;
        }

        if current_section == "TABLES" {
            if code == "0" {
                in_layer = val == "LAYER";
            } else if in_layer && code == "2" && !val.is_empty() {
                layers.insert(val.to_string());
            }
        } else if current_section == "ENTITIES" && code == "0" && !val.is_empty() {
            *entity_counts.entry(val.to_string()).or_insert(0) += 1;
        }
    }

    DxfSummary {
        layers,
        entity_counts,
    }
}

fn diff_dxf(old: &[u8], new: &[u8]) -> Vec<SemanticChange> {
    let mut changes = Vec::new();
    let os = parse_dxf_summary(old);
    let ns = parse_dxf_summary(new);

    for layer in ns.layers.difference(&os.layers) {
        changes.push(
            SemanticChange::new(
                format!("dxf:layer:{layer}"),
                ChangeKind::Added,
                ChangeCategory::Layer,
                format!("Added DXF layer '{layer}'"),
                Vec::new(),
            )
            .with_section(Some(layer.clone())),
        );
    }
    for layer in os.layers.difference(&ns.layers) {
        changes.push(
            SemanticChange::new(
                format!("dxf:layer:{layer}"),
                ChangeKind::Removed,
                ChangeCategory::Layer,
                format!("Removed DXF layer '{layer}'"),
                Vec::new(),
            )
            .with_section(Some(layer.clone())),
        );
    }

    let all_entities: BTreeSet<&String> = os
        .entity_counts
        .keys()
        .chain(ns.entity_counts.keys())
        .collect();
    for etype in all_entities {
        let oc = *os.entity_counts.get(etype).unwrap_or(&0);
        let nc = *ns.entity_counts.get(etype).unwrap_or(&0);
        if oc != nc {
            changes.push(SemanticChange::new(
                format!("dxf:entity:{etype}"),
                ChangeKind::Modified,
                ChangeCategory::Element,
                format!("DXF {etype} entity count: {oc} -> {nc}"),
                Vec::new(),
            ));
        }
    }

    if let (Ok(old_str), Ok(new_str)) = (std::str::from_utf8(old), std::str::from_utf8(new)) {
        let hunks = compute_text_hunks(old_str, new_str, 2);
        if !hunks.is_empty() {
            changes.push(SemanticChange::new(
                "dxf:source",
                ChangeKind::Modified,
                ChangeCategory::Text,
                format!("DXF drawing changed ({} hunk(s))", hunks.len()),
                hunks,
            ));
        }
    }

    changes
}
