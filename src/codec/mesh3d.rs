use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::codec::{previous_segment_hints, reconstruct_default, DocumentCodec};
use crate::delta::chunk_bytes;
use crate::diff::{compute_text_hunks, ChangeCategory, ChangeKind, DocumentDiff, SemanticChange};
use crate::error::Result;
use crate::hash::ObjectId;
use crate::model::{DocumentFormat, DocumentSegment, DocumentSnapshot, SegmentEncoding};
use crate::store::ObjectStore;

/// Bit-exact 3D asset codec for glTF/GLB (`.gltf`, `.glb`), Wavefront OBJ (`.obj`),
/// and STL (`.stl`, both Binary and ASCII).
pub struct Mesh3dCodec;

impl DocumentCodec for Mesh3dCodec {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Gltf
    }

    fn supports(&self, format: &DocumentFormat) -> bool {
        matches!(
            format,
            DocumentFormat::Gltf | DocumentFormat::Obj | DocumentFormat::Stl
        )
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

        let ranges = match format {
            DocumentFormat::Gltf => {
                if let Some(glb_ranges) = split_glb_chunks(data) {
                    metadata.insert("gltf_container".into(), "glb".into());
                    glb_ranges
                } else {
                    metadata.insert("gltf_container".into(), "json".into());
                    vec![("gltf:json".to_string(), 0, data.len())]
                }
            }
            DocumentFormat::Obj => split_obj_objects(data),
            DocumentFormat::Stl => {
                if is_binary_stl(data) {
                    metadata.insert("stl_encoding".into(), "binary".into());
                    split_binary_stl(data)
                } else {
                    metadata.insert("stl_encoding".into(), "ascii".into());
                    vec![("stl:ascii".to_string(), 0, data.len())]
                }
            }
            _ => vec![("mesh3d:raw".to_string(), 0, data.len())],
        };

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
            DocumentFormat::Gltf => diff_gltf(&old_bytes, &new_bytes),
            DocumentFormat::Obj => diff_obj(&old_bytes, &new_bytes),
            DocumentFormat::Stl => diff_stl(&old_bytes, &new_bytes),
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

// ---- glTF / GLB ----

/// Split a GLB 2.0 binary container into `[header(12), JSON chunk, BIN chunk(s)]`.
/// Editing scene graph JSON deduplicates the multi-MB binary geometry/texture buffer to 0 bytes!
fn split_glb_chunks(data: &[u8]) -> Option<Vec<(String, usize, usize)>> {
    if data.len() < 12 || &data[0..4] != b"glTF" {
        return None;
    }

    let mut out = vec![("glb:header".to_string(), 0, 12)];
    let mut pos = 12usize;
    let mut chunk_idx = 0usize;

    while pos + 8 <= data.len() {
        let chunk_len = u32::from_le_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
        let chunk_type = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().ok()?);
        let data_start = pos + 8;
        let end = data_start.checked_add(chunk_len)?;
        if end > data.len() {
            return None;
        }

        match chunk_type {
            0x4E4F534A => {
                // JSON
                out.push(("glb:json_hdr".to_string(), pos, data_start));
                out.push(("glb:json".to_string(), data_start, end));
            }
            0x004E4942 => {
                // BIN (sub-chunk with FastCDC if > 256KB for partial buffer edits)
                out.push((format!("glb:bin_hdr:{chunk_idx}"), pos, data_start));
                if chunk_len > 256 * 1024 {
                    for (sub_i, (s, e)) in chunk_bytes(&data[data_start..end]).into_iter().enumerate() {
                        out.push((
                            format!("glb:bin:{chunk_idx}:{sub_i}"),
                            data_start + s,
                            data_start + e,
                        ));
                    }
                } else {
                    out.push((format!("glb:bin:{chunk_idx}"), data_start, end));
                }
            }
            _ => {
                out.push((format!("glb:chunk:{chunk_idx}"), pos, end));
            }
        }
        pos = end;
        chunk_idx += 1;
    }

    if pos < data.len() {
        out.push(("glb:tail".to_string(), pos, data.len()));
    }
    Some(out)
}

fn extract_gltf_json(data: &[u8]) -> Option<Value> {
    if data.len() >= 20 && &data[0..4] == b"glTF" {
        let chunk_len = u32::from_le_bytes(data[12..16].try_into().ok()?) as usize;
        let chunk_type = u32::from_le_bytes(data[16..20].try_into().ok()?);
        if chunk_type == 0x4E4F534A && 20 + chunk_len <= data.len() {
            return serde_json::from_slice(&data[20..20 + chunk_len]).ok();
        }
        None
    } else {
        serde_json::from_slice(data).ok()
    }
}

fn diff_gltf(old: &[u8], new: &[u8]) -> Vec<SemanticChange> {
    let mut changes = Vec::new();
    let (Some(oj), Some(nj)) = (extract_gltf_json(old), extract_gltf_json(new)) else {
        changes.push(SemanticChange::new(
            "gltf:data",
            ChangeKind::Modified,
            ChangeCategory::Geometry,
            format!("glTF binary data modified ({} -> {} bytes)", old.len(), new.len()),
            Vec::new(),
        ));
        return changes;
    };

    for section in ["scenes", "nodes", "meshes", "materials", "textures", "animations", "buffers"] {
        let o_arr = oj.get(section).and_then(|v| v.as_array());
        let n_arr = nj.get(section).and_then(|v| v.as_array());
        if o_arr == n_arr {
            continue;
        }
        let oc = o_arr.map(|a| a.len()).unwrap_or(0);
        let nc = n_arr.map(|a| a.len()).unwrap_or(0);
        let cat = match section {
            "nodes" => ChangeCategory::Node,
            "meshes" => ChangeCategory::Mesh,
            "materials" => ChangeCategory::Material,
            "textures" => ChangeCategory::Image,
            _ => ChangeCategory::Container,
        };
        changes.push(SemanticChange::new(
            format!("gltf:{section}"),
            ChangeKind::Modified,
            cat.clone(),
            format!("glTF {section} modified (count: {oc} -> {nc})"),
            Vec::new(),
        ));

        if matches!(section, "nodes" | "meshes" | "materials") {
            let o_named = index_gltf_named(o_arr);
            let n_named = index_gltf_named(n_arr);
            let all_names: BTreeSet<&String> = o_named.keys().chain(n_named.keys()).collect();
            for name in all_names {
                match (o_named.get(name), n_named.get(name)) {
                    (None, Some(_)) => changes.push(SemanticChange::new(
                        format!("gltf:{section}:{name}"),
                        ChangeKind::Added,
                        cat.clone(),
                        format!("Added {section} entry '{name}'"),
                        Vec::new(),
                    )),
                    (Some(_), None) => changes.push(SemanticChange::new(
                        format!("gltf:{section}:{name}"),
                        ChangeKind::Removed,
                        cat.clone(),
                        format!("Removed {section} entry '{name}'"),
                        Vec::new(),
                    )),
                    (Some(ov), Some(nv)) if ov != nv => changes.push(SemanticChange::new(
                        format!("gltf:{section}:{name}"),
                        ChangeKind::Modified,
                        cat.clone(),
                        format!("Modified {section} entry '{name}'"),
                        Vec::new(),
                    )),
                    _ => {}
                }
            }
        }
    }

    if changes.is_empty() {
        changes.push(SemanticChange::new(
            "gltf:buffer",
            ChangeKind::Modified,
            ChangeCategory::Geometry,
            format!(
                "glTF binary buffer/geometry changed ({} -> {} bytes)",
                old.len(),
                new.len()
            ),
            Vec::new(),
        ));
    }

    changes
}

fn index_gltf_named(arr: Option<&Vec<Value>>) -> BTreeMap<String, &Value> {
    let mut map = BTreeMap::new();
    if let Some(items) = arr {
        for (i, item) in items.iter().enumerate() {
            let key = item
                .get("name")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("#{i}"));
            map.insert(key, item);
        }
    }
    map
}

// ---- Wavefront OBJ ----

fn split_obj_objects(data: &[u8]) -> Vec<(String, usize, usize)> {
    let Ok(text) = std::str::from_utf8(data) else {
        return vec![("obj:raw".into(), 0, data.len())];
    };

    let mut cuts: Vec<(usize, String)> = Vec::new();
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if let Some(name) = trimmed.strip_prefix("o ").or_else(|| trimmed.strip_prefix("g ")) {
            let label = name.trim();
            if !label.is_empty() {
                cuts.push((offset, format!("obj:part:{label}")));
            }
        }
        offset += line.len();
    }

    if cuts.is_empty() {
        return vec![("obj:mesh".into(), 0, data.len())];
    }

    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    for (idx, (cut_pos, key)) in cuts.iter().enumerate() {
        if *cut_pos > cursor {
            ranges.push(("obj:header".into(), cursor, *cut_pos));
        }
        let end = cuts.get(idx + 1).map(|(p, _)| *p).unwrap_or(data.len());
        ranges.push((key.clone(), *cut_pos, end));
        cursor = end;
    }
    ranges
}

type Bbox3d = ([f32; 3], [f32; 3]);

#[derive(Default)]
struct ObjStats {
    vertices: usize,
    normals: usize,
    texcoords: usize,
    faces: usize,
    objects: BTreeSet<String>,
    materials: BTreeSet<String>,
    bbox: Option<Bbox3d>,
}

fn parse_obj_stats(data: &[u8]) -> ObjStats {
    let mut stats = ObjStats::default();
    let Ok(text) = std::str::from_utf8(data) else {
        return stats;
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("v ") {
            stats.vertices += 1;
            let coords: Vec<f32> = rest
                .split_whitespace()
                .take(3)
                .filter_map(|s| s.parse::<f32>().ok())
                .collect();
            if coords.len() == 3 {
                update_bbox(&mut stats.bbox, [coords[0], coords[1], coords[2]]);
            }
        } else if trimmed.starts_with("vn ") {
            stats.normals += 1;
        } else if trimmed.starts_with("vt ") {
            stats.texcoords += 1;
        } else if trimmed.starts_with("f ") {
            stats.faces += 1;
        } else if let Some(name) = trimmed.strip_prefix("o ").or_else(|| trimmed.strip_prefix("g "))
        {
            stats.objects.insert(name.trim().to_string());
        } else if let Some(mat) = trimmed.strip_prefix("usemtl ") {
            stats.materials.insert(mat.trim().to_string());
        }
    }
    stats
}

fn diff_obj(old: &[u8], new: &[u8]) -> Vec<SemanticChange> {
    let mut changes = Vec::new();
    let os = parse_obj_stats(old);
    let ns = parse_obj_stats(new);

    if (os.vertices, os.normals, os.texcoords, os.faces)
        != (ns.vertices, ns.normals, ns.texcoords, ns.faces)
    {
        changes.push(SemanticChange::new(
            "obj:geometry",
            ChangeKind::Modified,
            ChangeCategory::Geometry,
            format!(
                "Geometry: vertices {}->{}, normals {}->{}, uvs {}->{}, faces {}->{}",
                os.vertices, ns.vertices, os.normals, ns.normals, os.texcoords, ns.texcoords, os.faces, ns.faces
            ),
            Vec::new(),
        ));
    }

    if os.bbox != ns.bbox {
        changes.push(SemanticChange::new(
            "obj:bbox",
            ChangeKind::Modified,
            ChangeCategory::Geometry,
            format!(
                "Bounding box changed: {} -> {}",
                fmt_bbox(os.bbox),
                fmt_bbox(ns.bbox)
            ),
            Vec::new(),
        ));
    }

    for obj in ns.objects.difference(&os.objects) {
        changes.push(SemanticChange::new(
            format!("obj:part:{obj}"),
            ChangeKind::Added,
            ChangeCategory::Mesh,
            format!("Added OBJ object/group '{obj}'"),
            Vec::new(),
        ));
    }
    for obj in os.objects.difference(&ns.objects) {
        changes.push(SemanticChange::new(
            format!("obj:part:{obj}"),
            ChangeKind::Removed,
            ChangeCategory::Mesh,
            format!("Removed OBJ object/group '{obj}'"),
            Vec::new(),
        ));
    }

    for mat in ns.materials.difference(&os.materials) {
        changes.push(SemanticChange::new(
            format!("obj:material:{mat}"),
            ChangeKind::Added,
            ChangeCategory::Material,
            format!("Added material '{mat}'"),
            Vec::new(),
        ));
    }

    if let (Ok(old_str), Ok(new_str)) = (std::str::from_utf8(old), std::str::from_utf8(new))
        && old_str.len() <= 1024 * 1024
        && new_str.len() <= 1024 * 1024
    {
        let hunks = compute_text_hunks(old_str, new_str, 1);
        if !hunks.is_empty() {
            changes.push(SemanticChange::new(
                "obj:source",
                ChangeKind::Modified,
                ChangeCategory::Text,
                format!("OBJ text changed ({} hunk(s))", hunks.len()),
                hunks,
            ));
        }
    }

    changes
}

// ---- STL (Binary & ASCII) ----

fn is_binary_stl(data: &[u8]) -> bool {
    if data.len() < 84 {
        return false;
    }
    let tri_count = u32::from_le_bytes(data[80..84].try_into().unwrap()) as usize;
    84 + tri_count * 50 == data.len()
}

/// Split binary STL into `[header+count (84B), triangle blocks of 1024 triangles (51,200B each)]`
/// aligned to exact 50-byte triangle boundaries!
fn split_binary_stl(data: &[u8]) -> Vec<(String, usize, usize)> {
    const TRIS_PER_BLOCK: usize = 1024;
    const BLOCK_BYTES: usize = TRIS_PER_BLOCK * 50;

    let mut out = vec![("stl:header".to_string(), 0, 84)];
    let mut pos = 84usize;
    let mut block_idx = 0usize;
    while pos < data.len() {
        let end = (pos + BLOCK_BYTES).min(data.len());
        out.push((format!("stl:triangles:{block_idx}"), pos, end));
        pos = end;
        block_idx += 1;
    }
    out
}

fn parse_binary_stl_bbox(data: &[u8]) -> (usize, Option<Bbox3d>) {
    let tri_count = u32::from_le_bytes(data[80..84].try_into().unwrap()) as usize;
    let mut bbox = None;
    for t in 0..tri_count {
        let base = 84 + t * 50;
        // Skip 12-byte normal; read 3 vertices (each 12 bytes)
        for v in 0..3 {
            let off = base + 12 + v * 12;
            let x = f32::from_le_bytes(data[off..off + 4].try_into().unwrap());
            let y = f32::from_le_bytes(data[off + 4..off + 8].try_into().unwrap());
            let z = f32::from_le_bytes(data[off + 8..off + 12].try_into().unwrap());
            update_bbox(&mut bbox, [x, y, z]);
        }
    }
    (tri_count, bbox)
}

fn diff_stl(old: &[u8], new: &[u8]) -> Vec<SemanticChange> {
    let mut changes = Vec::new();
    if is_binary_stl(old) && is_binary_stl(new) {
        if old[..80] != new[..80] {
            changes.push(SemanticChange::new(
                "stl:header",
                ChangeKind::Modified,
                ChangeCategory::Metadata,
                "Binary STL 80-byte header modified",
                Vec::new(),
            ));
        }
        let (oc, obbox) = parse_binary_stl_bbox(old);
        let (nc, nbbox) = parse_binary_stl_bbox(new);
        let shared = oc.min(nc);
        let mut modified_tris = 0usize;
        for t in 0..shared {
            let off = 84 + t * 50;
            if old[off..off + 50] != new[off..off + 50] {
                modified_tris += 1;
            }
        }
        if oc != nc || modified_tris > 0 {
            changes.push(SemanticChange::new(
                "stl:triangles",
                ChangeKind::Modified,
                ChangeCategory::Geometry,
                format!(
                    "Triangles: {oc} -> {nc} ({modified_tris} existing triangle(s) modified)"
                ),
                Vec::new(),
            ));
        }
        if obbox != nbbox {
            changes.push(SemanticChange::new(
                "stl:bbox",
                ChangeKind::Modified,
                ChangeCategory::Geometry,
                format!(
                    "Bounding box changed: {} -> {}",
                    fmt_bbox(obbox),
                    fmt_bbox(nbbox)
                ),
                Vec::new(),
            ));
        }
    } else if let (Ok(old_str), Ok(new_str)) = (std::str::from_utf8(old), std::str::from_utf8(new)) {
        let old_facets = old_str.matches("endfacet").count();
        let new_facets = new_str.matches("endfacet").count();
        let hunks = compute_text_hunks(old_str, new_str, 1);
        changes.push(SemanticChange::new(
            "stl:ascii",
            ChangeKind::Modified,
            ChangeCategory::Geometry,
            format!("ASCII STL facets: {old_facets} -> {new_facets}"),
            hunks,
        ));
    } else {
        changes.push(SemanticChange::new(
            "stl:data",
            ChangeKind::Modified,
            ChangeCategory::Geometry,
            format!("STL mesh changed ({} -> {} bytes)", old.len(), new.len()),
            Vec::new(),
        ));
    }
    changes
}

fn update_bbox(bbox: &mut Option<Bbox3d>, pt: [f32; 3]) {
    *bbox = Some(match *bbox {
        None => (pt, pt),
        Some((mn, mx)) => (
            [mn[0].min(pt[0]), mn[1].min(pt[1]), mn[2].min(pt[2])],
            [mx[0].max(pt[0]), mx[1].max(pt[1]), mx[2].max(pt[2])],
        ),
    });
}

fn fmt_bbox(bbox: Option<Bbox3d>) -> String {
    match bbox {
        Some((mn, mx)) => format!(
            "({:.2},{:.2},{:.2})..({:.2},{:.2},{:.2})",
            mn[0], mn[1], mn[2], mx[0], mx[1], mx[2]
        ),
        None => "empty".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_stl_diff_and_bbox_formatting() {
        let stl1 = b"solid s\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\nendsolid s\n";
        let stl2 = b"solid s\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 2 0 0\nvertex 0 2 0\nendloop\nendfacet\nfacet normal 0 0 1\nouter loop\nvertex 0 0 1\nvertex 1 0 1\nvertex 0 1 1\nendloop\nendfacet\nendsolid s\n";
        assert!(!is_binary_stl(stl1));
        let changes = diff_stl(stl1, stl2);
        assert_eq!(changes[0].location, "stl:ascii");
        assert!(changes[0].summary.contains("1 -> 2"));
        assert_eq!(fmt_bbox(None), "empty");
    }
}
