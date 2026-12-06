//! Lightweight magic-byte spoofing & active-content safety inspector for uploaded documents.

use serde::{Deserialize, Serialize};

/// Severity of safety findings detected on an uploaded file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyRisk {
    None,
    Warning,
    High,
}

/// Structured result returned by [`inspect_file_safety`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSafetyReport {
    pub safe: bool,
    pub risk_level: SafetyRisk,
    pub detected_magic: String,
    pub findings: Vec<String>,
}

/// Inspect raw file bytes against the declared `path` extension for:
/// - Disguised executables (`PE/MZ`, `ELF`, `Mach-O`, shell shebang `#!`) renamed to document/image extensions
/// - Office VBA macros (`vbaProject.bin` / `vbaData.xml`)
/// - PDF active JavaScript / launch actions (`/JS`, `/JavaScript`, `/Launch`)
/// - SVG embedded `<script>` tags, `javascript:` URIs, and inline event handlers
pub fn inspect_file_safety(path: &str, data: &[u8]) -> FileSafetyReport {
    let ext = path
        .rsplit('.')
        .next()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let detected_magic = detect_magic_label(data).to_string();
    let mut findings = Vec::new();
    let mut risk = SafetyRisk::None;

    let is_doc_or_media_ext = matches!(
        ext.as_str(),
        "pdf"
            | "docx"
            | "xlsx"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "svg"
            | "dxf"
            | "glb"
            | "gltf"
            | "obj"
            | "stl"
            | "txt"
            | "md"
            | "csv"
            | "json"
    );

    // 1. Disguised executable check
    let is_exec_magic = matches!(
        detected_magic.as_str(),
        "pe_executable" | "elf_executable" | "macho_executable" | "shell_script"
    );
    if is_exec_magic && is_doc_or_media_ext {
        findings.push(format!(
            "Disguised executable: file extension '.{ext}' does not match detected magic '{detected_magic}'."
        ));
        risk = SafetyRisk::High;
    }

    // 2. Office / ZIP container VBA macro check
    if matches!(ext.as_str(), "docx" | "xlsx" | "pptx" | "docm" | "xlsm" | "pptm")
        && data.starts_with(b"PK\x03\x04")
        && (contains_subslice(data, b"vbaProject.bin") || contains_subslice(data, b"vbaData.xml"))
    {
        findings.push("Office archive contains VBA macros (vbaProject.bin).".into());
        if risk == SafetyRisk::None {
            risk = SafetyRisk::Warning;
        }
    }

    // 3. PDF active JavaScript / Launch action check
    if ext == "pdf" || detected_magic == "pdf" {
        if contains_subslice(data, b"/JavaScript") || contains_subslice(data, b"/JS ") || contains_subslice(data, b"/JS(") {
            findings.push("PDF contains embedded JavaScript (/JavaScript or /JS action).".into());
            if risk == SafetyRisk::None {
                risk = SafetyRisk::Warning;
            }
        }
        if contains_subslice(data, b"/Launch") {
            findings.push("PDF contains a /Launch action (can invoke external commands).".into());
            risk = SafetyRisk::High;
        }
    }

    // 4. SVG active script / XSS handler check
    if ext == "svg" {
        let lower = String::from_utf8_lossy(&data[..data.len().min(512 * 1024)]).to_ascii_lowercase();
        if lower.contains("<script") || lower.contains("javascript:") {
            findings.push("SVG contains embedded <script> or javascript: URI.".into());
            risk = SafetyRisk::High;
        } else if lower.contains("onload=") || lower.contains("onerror=") || lower.contains("onclick=") {
            findings.push("SVG contains inline DOM event handlers (onload/onerror/onclick).".into());
            if risk == SafetyRisk::None {
                risk = SafetyRisk::Warning;
            }
        }
    }

    FileSafetyReport {
        safe: risk != SafetyRisk::High,
        risk_level: risk,
        detected_magic,
        findings,
    }
}

fn detect_magic_label(data: &[u8]) -> &'static str {
    if data.starts_with(b"%PDF-") {
        "pdf"
    } else if data.starts_with(b"PK\x03\x04") {
        "zip_container"
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpeg"
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "webp"
    } else if data.starts_with(b"MZ") && data.len() > 64 {
        "pe_executable"
    } else if data.starts_with(b"\x7fELF") {
        "elf_executable"
    } else if data.starts_with(&[0xCF, 0xFA, 0xED, 0xFE])
        || data.starts_with(&[0xCE, 0xFA, 0xED, 0xFE])
        || data.starts_with(&[0xCA, 0xFE, 0xBA, 0xBE])
    {
        "macho_executable"
    } else if data.starts_with(b"#!") {
        "shell_script"
    } else {
        "unknown"
    }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_disguised_executables_svg_xss_and_pdf_actions() {
        let mut fake_pdf = b"MZ".to_vec();
        fake_pdf.resize(128, 0);
        let r = inspect_file_safety("report.pdf", &fake_pdf);
        assert!(!r.safe);
        assert_eq!(r.risk_level, SafetyRisk::High);

        let svg = br#"<svg><script>alert(1)</script></svg>"#;
        let r_svg = inspect_file_safety("diagram.svg", svg);
        assert!(!r_svg.safe);
        assert_eq!(r_svg.risk_level, SafetyRisk::High);

        let pdf_js = b"%PDF-1.7\n1 0 obj << /S /JavaScript /JS (app.alert(1)) >> endobj\n";
        let r_pdf = inspect_file_safety("invoice.pdf", pdf_js);
        assert!(r_pdf.safe);
        assert_eq!(r_pdf.risk_level, SafetyRisk::Warning);
        assert!(!r_pdf.findings.is_empty());

        let clean = b"%PDF-1.7\n1 0 obj << /Type /Catalog >> endobj\n";
        let r_ok = inspect_file_safety("clean.pdf", clean);
        assert!(r_ok.safe);
        assert_eq!(r_ok.risk_level, SafetyRisk::None);
    }
}
