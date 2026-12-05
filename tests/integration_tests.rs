use std::io::Write;

use deltascribe::{
    ChangeCategory, ChangeKind, ChangeQuery, DocumentFormat, FileQuery, GcOptions,
    MemoryBlobBackend, MergeOutcome, MergeStrategy, MetadataStore, ObjectId, Repository,
    SqliteStore,
};
use flate2::write::{DeflateEncoder, ZlibEncoder};
use flate2::Compression;
use image::{ImageFormat, Rgba, RgbaImage};
use tempfile::TempDir;

/// Minimal pure-Rust ZIP builder (standard 32-bit ZIP, supporting Stored and Deflate entries)
/// so tests produce authentic OOXML (`.docx`, `.xlsx`, `.pptx`) and ODF (`.odt`, `.ods`, `.odp`) files.
fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for &(name, content, compress) in entries {
        let lfh_offset = out.len() as u32;
        let crc = crc32(content);
        let (method, payload): (u16, Vec<u8>) = if compress {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(content).unwrap();
            (8, enc.finish().unwrap())
        } else {
            (0, content.to_vec())
        };

        let name_bytes = name.as_bytes();
        // Local File Header
        out.extend_from_slice(&0x04034b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(content.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&payload);

        // Central Directory Header
        cd.extend_from_slice(&0x02014b50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes()); // version made by
        cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
        cd.extend_from_slice(&0u16.to_le_bytes()); // flags
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // mod time
        cd.extend_from_slice(&0u16.to_le_bytes()); // mod date
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(content.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // extra len
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk number
        cd.extend_from_slice(&0u16.to_le_bytes()); // internal attr
        cd.extend_from_slice(&0u32.to_le_bytes()); // external attr
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    // End of Central Directory
    out.extend_from_slice(&0x06054b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk num
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Deterministic pseudo-random incompressible bytes (simulates PNG/JPEG image payloads).
fn fake_image_bytes(size: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    let mut out = Vec::with_capacity(size);
    for _ in 0..size {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        out.push((state >> 33) as u8);
    }
    out
}

fn make_docx(paragraphs: &[&str], title: &str, media_blob: &[u8]) -> Vec<u8> {
    let mut body = String::new();
    for p in paragraphs {
        body.push_str(&format!("<w:p><w:r><w:t>{p}</w:t></w:r></w:p>"));
    }
    let doc_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}</w:body></w:document>"#
    );
    let core_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>{title}</dc:title></cp:coreProperties>"#
    );
    build_zip(&[
        ("word/document.xml", doc_xml.as_bytes(), true),
        ("docProps/core.xml", core_xml.as_bytes(), true),
        ("word/media/hero.png", media_blob, false),
    ])
}

fn make_xlsx(b2_val: &str, c2_formula: &str) -> Vec<u8> {
    let workbook = r#"<?xml version="1.0"?><workbook><sheets><sheet name="Sales" sheetId="1"/></sheets></workbook>"#;
    let shared_strings = r#"<?xml version="1.0"?><sst><si><t>Product</t></si><si><t>Revenue</t></si></sst>"#;
    let sheet1 = format!(
        r#"<?xml version="1.0"?><worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row><row r="2"><c r="A2"><v>Widget</v></c><c r="B2"><v>{b2_val}</v></c><c r="C2"><f>{c2_formula}</f><v>{b2_val}</v></c></row></sheetData></worksheet>"#
    );
    build_zip(&[
        ("xl/workbook.xml", workbook.as_bytes(), true),
        ("xl/sharedStrings.xml", shared_strings.as_bytes(), true),
        ("xl/worksheets/sheet1.xml", sheet1.as_bytes(), true),
    ])
}

fn make_pptx(slides: &[&str]) -> Vec<u8> {
    let mut xmls = Vec::new();
    for (i, text) in slides.iter().enumerate() {
        let path = format!("ppt/slides/slide{}.xml", i + 1);
        let xml = format!(
            r#"<?xml version="1.0"?><p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>{text}</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
        );
        xmls.push((path, xml));
    }
    let refs: Vec<(&str, &[u8], bool)> = xmls
        .iter()
        .map(|(p, x)| (p.as_str(), x.as_bytes(), true))
        .collect();
    build_zip(&refs)
}

fn make_odt(paragraphs: &[&str]) -> Vec<u8> {
    let mut body = String::new();
    for p in paragraphs {
        body.push_str(&format!("<text:p>{p}</text:p>"));
    }
    let content = format!(
        r#"<?xml version="1.0"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:text>{body}</office:text></office:body></office:document-content>"#
    );
    build_zip(&[
        ("mimetype", b"application/vnd.oasis.opendocument.text", false),
        ("content.xml", content.as_bytes(), true),
    ])
}

fn make_ods(val_a1: &str, val_b1: &str) -> Vec<u8> {
    let content = format!(
        r#"<?xml version="1.0"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:spreadsheet><table:table table:name="Budget"><table:table-row><table:table-cell><text:p>{val_a1}</text:p></table:table-cell><table:table-cell><text:p>{val_b1}</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#
    );
    build_zip(&[
        (
            "mimetype",
            b"application/vnd.oasis.opendocument.spreadsheet",
            false,
        ),
        ("content.xml", content.as_bytes(), true),
    ])
}

fn make_odp(slides: &[&str]) -> Vec<u8> {
    let mut body = String::new();
    for (i, text) in slides.iter().enumerate() {
        body.push_str(&format!(
            r#"<draw:page draw:name="page{}"><draw:frame><draw:text-box><text:p>{text}</text:p></draw:text-box></draw:frame></draw:page>"#,
            i + 1
        ));
    }
    let content = format!(
        r#"<?xml version="1.0"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:presentation>{body}</office:presentation></office:body></office:document-content>"#
    );
    build_zip(&[
        (
            "mimetype",
            b"application/vnd.oasis.opendocument.presentation",
            false,
        ),
        ("content.xml", content.as_bytes(), true),
    ])
}

fn make_pdf(title: &str, page_text: &str, image_payload: &[u8]) -> Vec<u8> {
    let content_raw = format!("BT /F1 12 Tf 72 720 Td ({page_text}) Tj ET");
    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::default());
    zlib.write_all(content_raw.as_bytes()).unwrap();
    let compressed_content = zlib.finish().unwrap();

    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n");
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    pdf.extend_from_slice(format!("2 0 obj\n<< /Title ({title}) /Author (Deltascribe) >>\nendobj\n").as_bytes());
    pdf.extend_from_slice(
        format!(
            "3 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            compressed_content.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&compressed_content);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(
        format!(
            "4 0 obj\n<< /Type /XObject /Subtype /Image /Length {} >>\nstream\n",
            image_payload.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(image_payload);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \ntrailer\n<< /Size 5 /Root 1 0 R /Info 2 0 R >>\nstartxref\n0\n%%EOF\n");
    pdf
}

#[test]
fn docx_bit_exact_versioning_dedup_and_semantic_diff() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();

    let shared_image = fake_image_bytes(150_000, 42);
    let v1_bytes = make_docx(
        &["Executive Summary", "Budget is $10,000 for Q1."],
        "Project Alpha v1",
        &shared_image,
    );
    let v2_bytes = make_docx(
        &["Executive Summary", "Budget is $12,500 for Q1.", "Approved by Finance."],
        "Project Alpha v2",
        &shared_image,
    );

    let doc_path = dir.path().join("proposal.docx");
    std::fs::write(&doc_path, &v1_bytes).unwrap();
    let c1 = repo.commit_file("proposal.docx", "Alice", "Initial proposal").unwrap();
    repo.create_tag("v1.0", None).unwrap();

    std::fs::write(&doc_path, &v2_bytes).unwrap();
    let c2 = repo.commit_file("proposal.docx", "Bob", "Updated Q1 budget").unwrap();

    // 1. Verify 100% bit-exact pull of both versions via tag, commit hash, and HEAD~1
    let restored_v1 = repo.read_file_at("v1.0", "proposal.docx").unwrap();
    let restored_v1_parent = repo.read_file_at("HEAD~1", "proposal.docx").unwrap();
    let restored_v2 = repo.read_file_at(&c2.short_hex(), "proposal.docx").unwrap();
    assert_eq!(restored_v1, v1_bytes);
    assert_eq!(restored_v1_parent, v1_bytes);
    assert_eq!(restored_v2, v2_bytes);
    assert_eq!(ObjectId::from_bytes(&restored_v1), ObjectId::from_bytes(&v1_bytes));

    // 2. Verify semantic diff detects both paragraph text and metadata changes
    let diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "proposal.docx").unwrap();
    assert_eq!(diff.format, DocumentFormat::Docx);
    assert!(!diff.identical);
    assert!(diff.changes.iter().any(|c| c.location == "word/document.xml" && !c.hunks.is_empty()));
    assert!(diff.changes.iter().any(|c| c.location == "metadata:title"));

    // 3. Verify deduplication savings (150KB image stored only ONCE across 2 versions = ~300KB logical)
    let stats = repo.stats().unwrap();
    assert_eq!(stats.commit_count, 2);
    assert!(
        stats.total_stored_bytes < (stats.total_logical_bytes as f64 * 0.65) as u64,
        "expected strong dedup savings: stored={} vs logical={}",
        stats.total_stored_bytes,
        stats.total_logical_bytes
    );

    // 4. Verify full workspace checkout restores v1 bit-for-bit on disk
    repo.checkout("v1.0").unwrap();
    assert_eq!(std::fs::read(&doc_path).unwrap(), v1_bytes);
    repo.checkout("main").unwrap();
    assert_eq!(std::fs::read(&doc_path).unwrap(), v2_bytes);
}

#[test]
fn xlsx_pptx_odf_semantic_diffs_and_bit_exact_restore() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();

    // v1 of xlsx, pptx, odt, ods, odp
    let xlsx_v1 = make_xlsx("100", "B2*1");
    let pptx_v1 = make_pptx(&["Welcome Slide", "Agenda"]);
    let odt_v1 = make_odt(&["Chapter 1", "Original paragraph."]);
    let ods_v1 = make_ods("Rent", "2000");
    let odp_v1 = make_odp(&["Intro"]);

    repo.stage_bytes("sheets/sales.xlsx", &xlsx_v1).unwrap();
    repo.stage_bytes("decks/pitch.pptx", &pptx_v1).unwrap();
    repo.stage_bytes("odf/book.odt", &odt_v1).unwrap();
    repo.stage_bytes("odf/budget.ods", &ods_v1).unwrap();
    repo.stage_bytes("odf/talk.odp", &odp_v1).unwrap();
    let c1 = repo.commit("Alice", "Add Office & ODF v1").unwrap();

    // v2 with targeted edits in every format
    let xlsx_v2 = make_xlsx("250", "B2*1.1");
    let pptx_v2 = make_pptx(&["Welcome Slide", "Updated Agenda", "Q&A Slide"]);
    let odt_v2 = make_odt(&["Chapter 1", "Revised paragraph."]);
    let ods_v2 = make_ods("Rent", "2200");
    let odp_v2 = make_odp(&["Intro", "Demo Slide"]);

    repo.stage_bytes("sheets/sales.xlsx", &xlsx_v2).unwrap();
    repo.stage_bytes("decks/pitch.pptx", &pptx_v2).unwrap();
    repo.stage_bytes("odf/book.odt", &odt_v2).unwrap();
    repo.stage_bytes("odf/budget.ods", &ods_v2).unwrap();
    repo.stage_bytes("odf/talk.odp", &odp_v2).unwrap();
    let c2 = repo.commit("Alice", "Update Office & ODF v2").unwrap();

    // Bit-exact verification for every single document at both versions
    assert_eq!(repo.read_file_at(&c1.to_hex(), "sheets/sales.xlsx").unwrap(), xlsx_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "sheets/sales.xlsx").unwrap(), xlsx_v2);
    assert_eq!(repo.read_file_at(&c1.to_hex(), "decks/pitch.pptx").unwrap(), pptx_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "decks/pitch.pptx").unwrap(), pptx_v2);
    assert_eq!(repo.read_file_at(&c1.to_hex(), "odf/book.odt").unwrap(), odt_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "odf/book.odt").unwrap(), odt_v2);
    assert_eq!(repo.read_file_at(&c1.to_hex(), "odf/budget.ods").unwrap(), ods_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "odf/budget.ods").unwrap(), ods_v2);
    assert_eq!(repo.read_file_at(&c1.to_hex(), "odf/talk.odp").unwrap(), odp_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "odf/talk.odp").unwrap(), odp_v2);

    // Semantic diffs:
    let xlsx_diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "sheets/sales.xlsx").unwrap();
    assert!(xlsx_diff.changes.iter().any(|c| c.location == "sheet:Sales!B2"));
    assert!(xlsx_diff.changes.iter().any(|c| c.location == "sheet:Sales!C2"));

    let pptx_diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "decks/pitch.pptx").unwrap();
    assert!(pptx_diff.changes.iter().any(|c| c.location == "slide:2" && c.kind == ChangeKind::Modified));
    assert!(pptx_diff.changes.iter().any(|c| c.location == "slide:3" && c.kind == ChangeKind::Added));

    let odt_diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "odf/book.odt").unwrap();
    assert!(odt_diff.changes.iter().any(|c| c.location == "content.xml" && !c.hunks.is_empty()));

    let ods_diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "odf/budget.ods").unwrap();
    assert!(ods_diff.changes.iter().any(|c| c.location == "sheet:Budget!B1"));

    let odp_diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "odf/talk.odp").unwrap();
    assert!(odp_diff.changes.iter().any(|c| c.location == "slide:2" && c.kind == ChangeKind::Added));
}

#[test]
fn pdf_bit_exact_versioning_stream_dedup_and_text_diff() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();

    let big_image = fake_image_bytes(180_000, 999);
    let pdf_v1 = make_pdf("Annual Report 2025", "Total revenue was 5 million USD", &big_image);
    let pdf_v2 = make_pdf("Annual Report 2026", "Total revenue was 7 million USD", &big_image);

    repo.stage_bytes("report.pdf", &pdf_v1).unwrap();
    let c1 = repo.commit("Carol", "PDF v1").unwrap();

    repo.stage_bytes("report.pdf", &pdf_v2).unwrap();
    let c2 = repo.commit("Carol", "PDF v2").unwrap();

    // Extract v1 directly to a separate file and verify bit-exact equality
    let extracted_path = dir.path().join("exported_v1.pdf");
    repo.extract_file(&c1.to_hex(), "report.pdf", &extracted_path).unwrap();
    assert_eq!(std::fs::read(&extracted_path).unwrap(), pdf_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "report.pdf").unwrap(), pdf_v2);

    // Semantic diff checks FlateDecode text & metadata
    let diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "report.pdf").unwrap();
    assert_eq!(diff.format, DocumentFormat::Pdf);
    assert!(diff.changes.iter().any(|c| c.location == "metadata:Title"));
    assert!(diff
        .changes
        .iter()
        .any(|c| c.location == "pdf:obj:3:0" && !c.hunks.is_empty()));

    // Deduplication check: 180KB image stream stored once across two PDFs (~360KB logical)
    let stats = repo.stats().unwrap();
    assert!(
        stats.total_stored_bytes < (stats.total_logical_bytes as f64 * 0.65) as u64,
        "expected PDF image stream dedup: stored={} vs logical={}",
        stats.total_stored_bytes,
        stats.total_logical_bytes
    );
}

#[test]
fn git_like_branching_and_binary_fallback() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();

    let asset_v1 = fake_image_bytes(100_000, 7);
    let mut asset_v2 = asset_v1.clone();
    asset_v2[50_000..50_016].copy_from_slice(b"PATCHED_3D_MESH!");

    repo.stage_bytes("models/gear.stl", &asset_v1).unwrap();
    let c1 = repo.commit("Dave", "Initial 3D model").unwrap();

    repo.create_branch("feature-v2", None).unwrap();
    repo.checkout("feature-v2").unwrap();
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("feature-v2"));

    repo.stage_bytes("models/gear.stl", &asset_v2).unwrap();
    let c2 = repo.commit("Dave", "Adjust gear teeth").unwrap();

    assert_eq!(repo.read_file_at("main", "models/gear.stl").unwrap(), asset_v1);
    assert_eq!(repo.read_file_at("feature-v2", "models/gear.stl").unwrap(), asset_v2);
    assert_eq!(repo.log(Some("feature-v2"), None).unwrap().len(), 2);
    assert_eq!(repo.resolve_rev(&c1.short_hex()).unwrap(), c1);
    assert_eq!(repo.resolve_rev(&c2.short_hex()).unwrap(), c2);
}

fn encode_image(img: &RgbaImage, fmt: ImageFormat) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    img.write_to(&mut cursor, fmt).unwrap();
    cursor.into_inner()
}

fn make_glb(json_str: &str, bin_payload: &[u8]) -> Vec<u8> {
    let mut json_bytes = json_str.as_bytes().to_vec();
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    let mut bin_bytes = bin_payload.to_vec();
    while !bin_bytes.len().is_multiple_of(4) {
        bin_bytes.push(0);
    }
    let total_len = 12 + 8 + json_bytes.len() + 8 + bin_bytes.len();
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total_len as u32).to_le_bytes());
    // JSON chunk
    out.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x4E4F534Au32.to_le_bytes());
    out.extend_from_slice(&json_bytes);
    // BIN chunk
    out.extend_from_slice(&(bin_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x004E4942u32.to_le_bytes());
    out.extend_from_slice(&bin_bytes);
    out
}

fn make_binary_stl(tris: &[([f32; 3], [f32; 3], [f32; 3])]) -> Vec<u8> {
    let mut out = vec![0u8; 80];
    out[..11].copy_from_slice(b"deltascribe");
    out.extend_from_slice(&(tris.len() as u32).to_le_bytes());
    for &(v0, v1, v2) in tris {
        // Normal (0, 0, 1)
        out.extend_from_slice(&0.0f32.to_le_bytes());
        out.extend_from_slice(&0.0f32.to_le_bytes());
        out.extend_from_slice(&1.0f32.to_le_bytes());
        for v in [v0, v1, v2] {
            out.extend_from_slice(&v[0].to_le_bytes());
            out.extend_from_slice(&v[1].to_le_bytes());
            out.extend_from_slice(&v[2].to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    out
}

#[test]
fn image_codecs_png_jpeg_webp_bit_exact_and_pixel_tile_diff() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();

    let mut img1 = RgbaImage::from_pixel(128, 128, Rgba([20, 40, 80, 255]));
    let mut img2 = img1.clone();
    // Paint a 10x10 patch strictly inside tile (0,0) [0..64, 0..64]
    for y in 10..20 {
        for x in 10..20 {
            img2.put_pixel(x, y, Rgba([250, 10, 10, 255]));
        }
    }
    // Also make a small pixel tweak for JPEG/WebP test
    img1.put_pixel(0, 0, Rgba([21, 40, 80, 255]));

    let png_v1 = encode_image(&img1, ImageFormat::Png);
    let png_v2 = encode_image(&img2, ImageFormat::Png);
    let webp_v1 = encode_image(&img1, ImageFormat::WebP);
    let webp_v2 = encode_image(&img2, ImageFormat::WebP);

    let rgb1 = image::DynamicImage::ImageRgba8(img1.clone()).to_rgb8();
    let rgb2 = image::DynamicImage::ImageRgba8(img2.clone()).to_rgb8();
    let mut jpg_v1 = Vec::new();
    rgb1.write_to(&mut std::io::Cursor::new(&mut jpg_v1), ImageFormat::Jpeg).unwrap();
    let mut jpg_v2 = Vec::new();
    rgb2.write_to(&mut std::io::Cursor::new(&mut jpg_v2), ImageFormat::Jpeg).unwrap();

    repo.stage_bytes("img/logo.png", &png_v1).unwrap();
    repo.stage_bytes("img/photo.jpg", &jpg_v1).unwrap();
    repo.stage_bytes("img/banner.webp", &webp_v1).unwrap();
    let c1 = repo.commit("Alice", "Images v1").unwrap();

    repo.stage_bytes("img/logo.png", &png_v2).unwrap();
    repo.stage_bytes("img/photo.jpg", &jpg_v2).unwrap();
    repo.stage_bytes("img/banner.webp", &webp_v2).unwrap();
    let c2 = repo.commit("Alice", "Images v2").unwrap();

    // 100% bit-exact restore for PNG, JPEG, and WebP
    assert_eq!(repo.read_file_at(&c1.to_hex(), "img/logo.png").unwrap(), png_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "img/logo.png").unwrap(), png_v2);
    assert_eq!(repo.read_file_at(&c1.to_hex(), "img/photo.jpg").unwrap(), jpg_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "img/photo.jpg").unwrap(), jpg_v2);
    assert_eq!(repo.read_file_at(&c1.to_hex(), "img/banner.webp").unwrap(), webp_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "img/banner.webp").unwrap(), webp_v2);

    // PNG pixel-tile diff pinpoints tile (0,0) only (tiles (1,0), (0,1), (1,1) untouched!)
    let png_diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "img/logo.png").unwrap();
    assert_eq!(png_diff.format, DocumentFormat::Png);
    assert!(png_diff.changes.iter().any(|c| c.location == "image:pixels"));
    assert!(png_diff.changes.iter().any(|c| c.location == "tile:0,0"));
    assert!(!png_diff.changes.iter().any(|c| c.location == "tile:1,1"));

    let webp_diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "img/banner.webp").unwrap();
    assert_eq!(webp_diff.format, DocumentFormat::Webp);
    assert!(webp_diff.changes.iter().any(|c| c.location == "tile:0,0"));
}

#[test]
fn cad2d_svg_and_dxf_bit_exact_and_semantic_diff() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();

    let svg_v1 = br#"<svg width="800" height="600" viewBox="0 0 800 600"><rect id="wall" x="0" y="0" width="800" height="20"/><rect id="door" x="100" y="0" width="80" height="20"/></svg>"#;
    let svg_v2 = br#"<svg width="1024" height="600" viewBox="0 0 1024 600"><rect id="wall" x="0" y="0" width="800" height="20"/><rect id="door" x="120" y="0" width="90" height="20"/><circle id="window" cx="400" cy="10" r="15"/></svg>"#;

    let dxf_v1 = b"0\nSECTION\n2\nTABLES\n0\nTABLE\n2\nLAYER\n0\nLAYER\n2\nWALLS\n0\nENDTAB\n0\nENDSEC\n0\nSECTION\n2\nENTITIES\n0\nLINE\n8\nWALLS\n0\nENDSEC\n0\nEOF\n";
    let dxf_v2 = b"0\nSECTION\n2\nTABLES\n0\nTABLE\n2\nLAYER\n0\nLAYER\n2\nWALLS\n0\nLAYER\n2\nELECTRICAL\n0\nENDTAB\n0\nENDSEC\n0\nSECTION\n2\nENTITIES\n0\nLINE\n8\nWALLS\n0\nCIRCLE\n8\nELECTRICAL\n0\nENDSEC\n0\nEOF\n";

    repo.stage_bytes("plan.svg", svg_v1).unwrap();
    repo.stage_bytes("floor.dxf", dxf_v1).unwrap();
    let c1 = repo.commit("Eve", "2D v1").unwrap();

    repo.stage_bytes("plan.svg", svg_v2).unwrap();
    repo.stage_bytes("floor.dxf", dxf_v2).unwrap();
    let c2 = repo.commit("Eve", "2D v2").unwrap();

    assert_eq!(repo.read_file_at(&c1.to_hex(), "plan.svg").unwrap(), svg_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "plan.svg").unwrap(), svg_v2);
    assert_eq!(repo.read_file_at(&c1.to_hex(), "floor.dxf").unwrap(), dxf_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "floor.dxf").unwrap(), dxf_v2);

    let svg_diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "plan.svg").unwrap();
    assert!(svg_diff.changes.iter().any(|c| c.location == "svg:canvas:width"));
    assert!(svg_diff.changes.iter().any(|c| c.location == "svg:id:door" && c.kind == ChangeKind::Modified));
    assert!(svg_diff.changes.iter().any(|c| c.location == "svg:id:window" && c.kind == ChangeKind::Added));

    let dxf_diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "floor.dxf").unwrap();
    assert!(dxf_diff.changes.iter().any(|c| c.location == "dxf:layer:ELECTRICAL" && c.kind == ChangeKind::Added));
    assert!(dxf_diff.changes.iter().any(|c| c.location == "dxf:entity:CIRCLE"));
}

#[test]
fn mesh3d_glb_obj_stl_bit_exact_dedup_and_semantic_diff() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();

    let shared_bin = fake_image_bytes(120_000, 1234);
    let glb_v1 = make_glb(
        r#"{"asset":{"version":"2.0"},"materials":[{"name":"Steel","pbrMetallicRoughness":{"metallicFactor":0.8}}],"nodes":[{"name":"Chassis"}]}"#,
        &shared_bin,
    );
    let glb_v2 = make_glb(
        r#"{"asset":{"version":"2.0"},"materials":[{"name":"Steel","pbrMetallicRoughness":{"metallicFactor":0.95}},{"name":"Glass"}],"nodes":[{"name":"Chassis"}]}"#,
        &shared_bin,
    );

    let obj_v1 = b"o Cube\nv 0.0 0.0 0.0\nv 1.0 0.0 0.0\nv 0.0 1.0 0.0\nf 1 2 3\n";
    let obj_v2 = b"o Cube\nv 0.0 0.0 0.0\nv 2.0 0.0 0.0\nv 0.0 1.0 0.0\nf 1 2 3\no Cap\nv 0.0 0.0 1.0\n";

    let stl_v1 = make_binary_stl(&[([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0])]);
    let stl_v2 = make_binary_stl(&[
        ([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, 1.0], [2.0, 0.0, 1.0], [0.0, 2.0, 1.0]),
    ]);

    repo.stage_bytes("models/car.glb", &glb_v1).unwrap();
    repo.stage_bytes("models/box.obj", obj_v1).unwrap();
    repo.stage_bytes("models/part.stl", &stl_v1).unwrap();
    let c1 = repo.commit("Frank", "3D v1").unwrap();

    repo.stage_bytes("models/car.glb", &glb_v2).unwrap();
    repo.stage_bytes("models/box.obj", obj_v2).unwrap();
    repo.stage_bytes("models/part.stl", &stl_v2).unwrap();
    let c2 = repo.commit("Frank", "3D v2").unwrap();

    assert_eq!(repo.read_file_at(&c1.to_hex(), "models/car.glb").unwrap(), glb_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "models/car.glb").unwrap(), glb_v2);
    assert_eq!(repo.read_file_at(&c1.to_hex(), "models/box.obj").unwrap(), obj_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "models/box.obj").unwrap(), obj_v2);
    assert_eq!(repo.read_file_at(&c1.to_hex(), "models/part.stl").unwrap(), stl_v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "models/part.stl").unwrap(), stl_v2);

    let glb_diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "models/car.glb").unwrap();
    assert!(glb_diff.changes.iter().any(|c| c.location == "gltf:materials:Steel" && c.kind == ChangeKind::Modified));
    assert!(glb_diff.changes.iter().any(|c| c.location == "gltf:materials:Glass" && c.kind == ChangeKind::Added));

    let obj_diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "models/box.obj").unwrap();
    assert!(obj_diff.changes.iter().any(|c| c.location == "obj:geometry"));
    assert!(obj_diff.changes.iter().any(|c| c.location == "obj:part:Cap" && c.kind == ChangeKind::Added));

    let stl_diff = repo.diff_file(&c1.to_hex(), &c2.to_hex(), "models/part.stl").unwrap();
    assert!(stl_diff.changes.iter().any(|c| c.location == "stl:triangles"));
    assert!(stl_diff.changes.iter().any(|c| c.location == "stl:bbox"));

    // GLB 120KB binary buffer deduplicates across v1 and v2
    let stats = repo.stats().unwrap();
    assert!(
        stats.total_stored_bytes < (stats.total_logical_bytes as f64 * 0.65) as u64,
        "expected GLB bin chunk dedup: stored={} vs logical={}",
        stats.total_stored_bytes,
        stats.total_logical_bytes
    );
}

#[test]
fn packfile_compaction_and_gc_prunes_orphaned_branch() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();

    let v1 = make_docx(&["Main v1"], "Main", &fake_image_bytes(20_000, 1));
    let v2 = make_docx(&["Main v2"], "Main", &fake_image_bytes(20_000, 1));
    repo.stage_bytes("doc.docx", &v1).unwrap();
    let c1 = repo.commit("Alice", "Main v1").unwrap();

    // Create a scratch branch with a huge 200KB orphan blob
    repo.create_branch("scratch", None).unwrap();
    repo.checkout("scratch").unwrap();
    let orphan_blob = fake_image_bytes(200_000, 777);
    repo.stage_bytes("temp_heavy.bin", &orphan_blob).unwrap();
    let _orphan_commit = repo.commit("Alice", "Temporary heavy file").unwrap();

    // Switch back to main, add v2, delete scratch branch
    repo.checkout("main").unwrap();
    repo.stage_bytes("doc.docx", &v2).unwrap();
    let c2 = repo.commit("Alice", "Main v2").unwrap();
    repo.delete_branch("scratch").unwrap();

    // Run GC + packfile compaction
    let report = repo.gc(GcOptions { pack: true }).unwrap();
    assert!(report.pruned_objects >= 3, "expected orphaned objects pruned, got {:?}", report);
    assert!(report.packed_objects > 0);
    assert!(
        report.bytes_after < report.bytes_before,
        "expected GC to shrink disk usage: before={} after={}",
        report.bytes_before,
        report.bytes_after
    );

    // Packfile exists and all reachable history still restores bit-for-bit (including via short hash & HEAD~1)
    let pack_dir = dir.path().join(".deltascribe").join("objects").join("pack");
    assert!(pack_dir.is_dir());
    assert_eq!(repo.read_file_at(&c1.short_hex(), "doc.docx").unwrap(), v1);
    assert_eq!(repo.read_file_at("HEAD~1", "doc.docx").unwrap(), v1);
    assert_eq!(repo.read_file_at(&c2.to_hex(), "doc.docx").unwrap(), v2);
}

#[test]
fn structured_changelog_sections_tables_pages_and_image_regions() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();

    // 1. Rich Word (.docx) with Heading1 sections, page break, table, and image
    let docx_xml_v1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>1. Overview</w:t></w:r></w:p>
    <w:p><w:r><w:t>Initial scope line.</w:t></w:r></w:p>
    <w:tbl>
      <w:tr><w:tc><w:p><w:r><w:t>Item</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Cost</w:t></w:r></w:p></w:tc></w:tr>
      <w:tr><w:tc><w:p><w:r><w:t>Cloud</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>$10k</w:t></w:r></w:p></w:tc></w:tr>
    </w:tbl>
  </w:body>
</w:document>"#;

    let docx_xml_v2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>1. Overview</w:t></w:r></w:p>
    <w:p><w:r><w:t>Initial scope line.</w:t></w:r></w:p>
    <w:p><w:r><w:t>Added extra detail line.</w:t></w:r></w:p>
    <w:tbl>
      <w:tr><w:tc><w:p><w:r><w:t>Item</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Cost</w:t></w:r></w:p></w:tc></w:tr>
      <w:tr><w:tc><w:p><w:r><w:t>Cloud</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>$14k</w:t></w:r></w:p></w:tc></w:tr>
    </w:tbl>
    <w:p><w:r><w:br w:type="page"/></w:r></w:p>
    <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>2. Risk Analysis</w:t></w:r></w:p>
    <w:p><w:r><w:t>Low risk overall.</w:t></w:r></w:p>
  </w:body>
</w:document>"#;

    let docx_v1 = build_zip(&[("word/document.xml", docx_xml_v1.as_bytes(), true)]);
    let docx_v2 = build_zip(&[
        ("word/document.xml", docx_xml_v2.as_bytes(), true),
        ("word/media/chart.png", &fake_image_bytes(1024, 5), false),
    ]);

    // 2. Multi-page PDF with /Pages /Kids and /Page /Contents mapping
    let make_twopage_pdf = |p1: &str, p2: &str| -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.7\n");
        pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>\nendobj\n");
        pdf.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>\nendobj\n");
        pdf.extend_from_slice(b"4 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 6 0 R >>\nendobj\n");
        let s1 = format!("BT ({p1}) Tj ET");
        let s2 = format!("BT ({p2}) Tj ET");
        pdf.extend_from_slice(format!("5 0 obj\n<< /Length {} >>\nstream\n{s1}\nendstream\nendobj\n", s1.len()).as_bytes());
        pdf.extend_from_slice(format!("6 0 obj\n<< /Length {} >>\nstream\n{s2}\nendstream\nendobj\n", s2.len()).as_bytes());
        pdf.extend_from_slice(b"%%EOF\n");
        pdf
    };
    let pdf_v1 = make_twopage_pdf("Page one text", "Page two original");
    let pdf_v2 = make_twopage_pdf("Page one text", "Page two revised");

    // 3. Image with 2 separate edited regions (top-left and bottom-right of a 256x256 PNG)
    let img_v1 = RgbaImage::from_pixel(256, 256, Rgba([10, 20, 30, 255]));
    let mut img_v2 = img_v1.clone();
    for y in 5..15 {
        for x in 5..15 {
            img_v2.put_pixel(x, y, Rgba([255, 0, 0, 255]));
        }
    }
    for y in 230..245 {
        for x in 230..245 {
            img_v2.put_pixel(x, y, Rgba([0, 255, 0, 255]));
        }
    }
    let png_v1 = encode_image(&img_v1, ImageFormat::Png);
    let png_v2 = encode_image(&img_v2, ImageFormat::Png);

    // Commit v1
    repo.stage_bytes("spec.docx", &docx_v1).unwrap();
    repo.stage_bytes("manual.pdf", &pdf_v1).unwrap();
    repo.stage_bytes("ui.png", &png_v1).unwrap();
    let _c1 = repo.commit("Alice", "Initial docs").unwrap();

    // Commit v2 (persisted changelog automatically stored!)
    repo.stage_bytes("spec.docx", &docx_v2).unwrap();
    repo.stage_bytes("manual.pdf", &pdf_v2).unwrap();
    repo.stage_bytes("ui.png", &png_v2).unwrap();
    let c2 = repo.commit("Bob", "Add risk section, update table, edit page 2 & UI").unwrap();

    // Verify persisted changelog for c2
    let cl = repo.changelog(&c2.to_hex()).unwrap();
    assert_eq!(cl.files.len(), 3);

    // Word: added section on page 2, modified lines under section 1, modified table cell, added image
    let docx_entry = cl.files.iter().find(|f| f.path == "spec.docx").unwrap();
    let docx_changes = &docx_entry.document_diff.as_ref().unwrap().changes;
    assert!(docx_changes.iter().any(|c| c.category == ChangeCategory::Section
        && c.kind == ChangeKind::Added
        && c.section.as_deref() == Some("2. Risk Analysis")
        && c.page == Some(2)));
    assert!(docx_changes.iter().any(|c| c.category == ChangeCategory::Text
        && c.section.as_deref() == Some("1. Overview")
        && c.page == Some(1)));
    assert!(docx_changes.iter().any(|c| c.category == ChangeCategory::Table
        && c.location == "table:1!R2C2"));
    assert!(docx_changes.iter().any(|c| c.category == ChangeCategory::Image
        && c.location == "word/media/chart.png"
        && c.kind == ChangeKind::Added));

    // PDF: maps edit to exact Page 2!
    let pdf_entry = cl.files.iter().find(|f| f.path == "manual.pdf").unwrap();
    let pdf_changes = &pdf_entry.document_diff.as_ref().unwrap().changes;
    assert!(pdf_changes
        .iter()
        .any(|c| c.category == ChangeCategory::Text && c.page == Some(2)));

    // Image: clusters 2 separate edited regions (top-left and bottom-right)
    let img_entry = cl.files.iter().find(|f| f.path == "ui.png").unwrap();
    let img_changes = &img_entry.document_diff.as_ref().unwrap().changes;
    let regions: Vec<_> = img_changes
        .iter()
        .filter(|c| c.location.starts_with("region:"))
        .collect();
    assert_eq!(regions.len(), 2);

    // Verify history_of("spec.docx") returns 2 entries (newest first)
    let hist = repo.history_of("spec.docx", None, None).unwrap();
    assert_eq!(hist.len(), 2);
    assert_eq!(hist[0].kind, ChangeKind::Modified);
    assert_eq!(hist[1].kind, ChangeKind::Added);

    // Verify GC preserves persisted changelogs!
    repo.gc(GcOptions { pack: true }).unwrap();
    let cl_after_gc = repo.changelog(&c2.to_hex()).unwrap();
    assert_eq!(cl_after_gc.files.len(), 3);
}

#[test]
fn sqlite_default_metadata_db_query_reindex_gc_and_custom_backend() {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();
    assert_eq!(repo.metadata_backend_name(), "sqlite3");
    assert!(dir.path().join(".deltascribe").join("metadata.db").is_file());

    let svg_v1 = br#"<svg width="100" height="100"><rect id="hero" width="10" height="10"/></svg>"#;
    let svg_v2 = br#"<svg width="200" height="100"><rect id="hero" width="50" height="10"/><circle id="badge" r="5"/></svg>"#;

    repo.stage_bytes("ui/home.svg", svg_v1).unwrap();
    let _c1 = repo.commit("Alice", "Initial UI").unwrap();

    // Scratch branch commit that will be pruned during GC
    repo.create_branch("orphan-exp", None).unwrap();
    repo.checkout("orphan-exp").unwrap();
    repo.stage_bytes("ui/home.svg", b"<svg><path id=\"temp\"/></svg>").unwrap();
    let _c_orphan = repo.commit("OrphanAuthor", "Temporary experiment").unwrap();

    repo.checkout("main").unwrap();
    repo.stage_bytes("ui/home.svg", svg_v2).unwrap();
    let _c2 = repo.commit("Bob", "Resize hero and add badge").unwrap();

    // 1. Query SQLite3 metadata index by path, category, author, and text substring
    let elem_changes = repo
        .query_changes(&ChangeQuery {
            path: Some("ui/home.svg".into()),
            category: Some(ChangeCategory::Element),
            author: Some("Bob".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(elem_changes.iter().any(|r| r.location == "svg:id:hero"));
    assert!(elem_changes.iter().any(|r| r.location == "svg:id:badge"));

    let badge_search = repo
        .query_changes(&ChangeQuery {
            category: Some(ChangeCategory::Element),
            text_contains: Some("badge".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(badge_search.len(), 1);
    assert_eq!(badge_search[0].author, "Bob");

    // 2. Delete orphan branch and run GC -> orphan commit pruned from SQLite3 DB too!
    repo.delete_branch("orphan-exp").unwrap();
    repo.gc(GcOptions { pack: true }).unwrap();
    let orphan_rows = repo
        .query_changes(&ChangeQuery {
            author: Some("OrphanAuthor".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(orphan_rows.is_empty(), "expected orphaned commit pruned from metadata DB");

    // 3. Swap to a fresh in-memory SQLite DB and reindex all reachable history
    let repo = repo
        .with_metadata_store(Arc::new(SqliteStore::in_memory().unwrap()))
        .unwrap();
    let indexed = repo.reindex_metadata().unwrap();
    assert_eq!(indexed, 2);
    assert!(repo
        .query_changes(&ChangeQuery {
            category: Some(ChangeCategory::Element),
            text_contains: Some("badge".into()),
            ..Default::default()
        })
        .unwrap()
        .len()
        == 1);

    // 4. Verify custom pluggable MetadataStore trait works seamlessly
    struct CustomMemoryDb {
        recorded: Mutex<Vec<ObjectId>>,
    }
    impl MetadataStore for CustomMemoryDb {
        fn backend_name(&self) -> &str {
            "custom-memory"
        }
        fn init_schema(&self) -> deltascribe::Result<()> {
            Ok(())
        }
        fn record_commit(
            &self,
            commit_id: ObjectId,
            _commit: &deltascribe::Commit,
            _tree: &deltascribe::Tree,
            _changelog: &deltascribe::CommitChangeLog,
        ) -> deltascribe::Result<()> {
            self.recorded.lock().unwrap().push(commit_id);
            Ok(())
        }
        fn upsert_ref(&self, _ref_name: &str, _commit_id: ObjectId) -> deltascribe::Result<()> {
            Ok(())
        }
        fn delete_ref(&self, _ref_name: &str) -> deltascribe::Result<()> {
            Ok(())
        }
        fn query_changes(
            &self,
            _filter: &ChangeQuery,
        ) -> deltascribe::Result<Vec<deltascribe::IndexedChange>> {
            Ok(Vec::new())
        }
        fn query_files(
            &self,
            _filter: &FileQuery,
        ) -> deltascribe::Result<Vec<deltascribe::IndexedFileVersion>> {
            Ok(Vec::new())
        }
        fn prune_unreachable(&self, _reachable: &HashSet<ObjectId>) -> deltascribe::Result<usize> {
            Ok(0)
        }
    }

    let custom_db = Arc::new(CustomMemoryDb {
        recorded: Mutex::new(Vec::new()),
    });
    let repo = repo.with_metadata_store(custom_db.clone()).unwrap();
    assert_eq!(repo.metadata_backend_name(), "custom-memory");
    assert_eq!(repo.reindex_metadata().unwrap(), 2);
    assert_eq!(custom_db.recorded.lock().unwrap().len(), 2);
}

#[test]
fn three_way_branch_merge_and_pluggable_blob_backend() {
    use std::sync::Arc;

    // Test with pluggable MemoryBlobBackend (simulating S3/GCS/cloud object store)
    let dir = TempDir::new().unwrap();
    let mem_blobs = Arc::new(MemoryBlobBackend::new());
    let repo = Repository::init(dir.path())
        .unwrap()
        .with_blob_backend(mem_blobs);
    assert_eq!(repo.blob_backend_name(), "memory");

    // Base commit with two files
    repo.stage_bytes("a.txt", b"base A\n").unwrap();
    repo.stage_bytes("b.txt", b"base B\n").unwrap();
    let _base = repo.commit("Alice", "Base").unwrap();

    // Branch `feat` modifies b.txt and adds c.txt
    repo.create_branch("feat", None).unwrap();
    repo.checkout("feat").unwrap();
    repo.stage_bytes("b.txt", b"feat B\n").unwrap();
    repo.stage_bytes("c.txt", b"feat C\n").unwrap();
    let _c_feat = repo.commit("Bob", "Update B and add C").unwrap();

    // `main` modifies a.txt (disjoint from feat -> clean 3-way merge!)
    repo.checkout("main").unwrap();
    repo.stage_bytes("a.txt", b"main A\n").unwrap();
    let _c_main = repo.commit("Alice", "Update A").unwrap();

    let clean = repo
        .merge("feat", "Alice", None, MergeStrategy::AbortOnConflict)
        .unwrap();
    match clean {
        MergeOutcome::Merged {
            commit_id,
            conflicts_resolved,
        } => {
            assert_eq!(conflicts_resolved, 0);
            assert_eq!(repo.get_commit(commit_id).unwrap().parents.len(), 2);
        }
        other => panic!("expected clean 3-way merge, got {other:?}"),
    }
    assert_eq!(repo.read_file_at("HEAD", "a.txt").unwrap(), b"main A\n");
    assert_eq!(repo.read_file_at("HEAD", "b.txt").unwrap(), b"feat B\n");
    assert_eq!(repo.read_file_at("HEAD", "c.txt").unwrap(), b"feat C\n");

    // Now create a real conflict on a.txt
    repo.create_branch("conflict-br", None).unwrap();
    repo.checkout("conflict-br").unwrap();
    repo.stage_bytes("a.txt", b"conflict branch A\n").unwrap();
    let _ = repo.commit("Carol", "Conflict edit").unwrap();

    repo.checkout("main").unwrap();
    repo.stage_bytes("a.txt", b"main competing A\n").unwrap();
    let _ = repo.commit("Alice", "Main competing edit").unwrap();

    // AbortOnConflict detects the conflict without mutating HEAD
    let aborted = repo
        .merge("conflict-br", "Alice", None, MergeStrategy::AbortOnConflict)
        .unwrap();
    assert!(matches!(aborted, MergeOutcome::Conflicts { ref conflicts } if conflicts.len() == 1 && conflicts[0].path == "a.txt"));

    // Resolve with `Theirs`
    let resolved = repo
        .merge("conflict-br", "Alice", Some("Take theirs".into()), MergeStrategy::Theirs)
        .unwrap();
    assert!(matches!(resolved, MergeOutcome::Merged { conflicts_resolved: 1, .. }));
    assert_eq!(repo.read_file_at("HEAD", "a.txt").unwrap(), b"conflict branch A\n");

    // Merging again reports AlreadyUpToDate
    let dup = repo
        .merge("conflict-br", "Alice", None, MergeStrategy::AbortOnConflict)
        .unwrap();
    assert!(matches!(dup, MergeOutcome::AlreadyUpToDate { .. }));

    // GC works on custom BlobBackend too
    let gc = repo.gc(GcOptions { pack: false }).unwrap();
    assert!(gc.reachable_objects > 0);
}

#[test]
fn search_files_fingerprints_and_first_occurrence() {
    let dir = TempDir::new().unwrap();
    let repo = Repository::init(dir.path()).unwrap();

    let img = fake_image_bytes(4096, 11);
    let v1 = make_docx(&["Intro", "Standard terms."], "Contract", &img);
    let v2 = make_docx(
        &["Intro", "Standard terms.", "Clause 9.4: Liability Cap is $500k."],
        "Contract",
        &img,
    );
    let v3 = make_docx(
        &["Intro", "Standard terms updated.", "Clause 9.4: Liability Cap is $500k."],
        "Contract",
        &img,
    );
    let v4 = make_docx(
        &["Intro", "Standard terms updated.", "Clause 9.4: Liability Cap is $750k."],
        "Contract",
        &img,
    );

    repo.stage_bytes("legal/msa.docx", &v1).unwrap();
    let _c1 = repo.commit("Alice", "Draft v1").unwrap();

    repo.stage_bytes("legal/msa.docx", &v2).unwrap();
    let c2 = repo.commit("Bob", "Introduce Liability Cap").unwrap();

    repo.stage_bytes("legal/msa.docx", &v3).unwrap();
    let _c3 = repo.commit("Carol", "Update standard terms").unwrap();

    repo.stage_bytes("legal/msa.docx", &v4).unwrap();
    let c4 = repo.commit("Dave", "Raise Liability Cap to 750k").unwrap();

    // 1. "When did 'Liability Cap' FIRST happen?" -> returns c2 (Bob), NOT c4 (Dave)!
    let first = repo
        .find_first_occurrence(&ChangeQuery {
            path: Some("legal/msa.docx".into()),
            text_contains: Some("Liability Cap".into()),
            ..Default::default()
        })
        .unwrap()
        .expect("expected first occurrence");
    assert_eq!(first.commit_id, c2);
    assert_eq!(first.author, "Bob");
    assert!(!first.change_fingerprint.is_empty());

    // 2. All occurrences newest-first -> c4 first, c2 second
    let all = repo
        .query_changes(&ChangeQuery {
            path_contains: Some("msa".into()),
            text_contains: Some("Liability Cap".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].commit_id, c4);
    assert_eq!(all[1].commit_id, c2);

    // 3. Fingerprint lookup: given raw bytes of v2, find exact commit & path
    let fp_v2 = Repository::fingerprint_bytes(&v2);
    let by_fp = repo.find_by_fingerprint(&fp_v2.short_hex()).unwrap();
    assert_eq!(by_fp.len(), 1);
    assert_eq!(by_fp[0].commit_id, c2);
    assert_eq!(by_fp[0].path, "legal/msa.docx");
    assert_eq!(by_fp[0].file_hash, fp_v2.to_hex());

    // 4. Search files by path substring, format, and author
    let docx_by_dave = repo
        .search_files(&FileQuery {
            path_contains: Some("legal/".into()),
            format: Some(DocumentFormat::Docx),
            author: Some("Dave".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(docx_by_dave.len(), 1);
    assert_eq!(docx_by_dave[0].commit_id, c4);
}
