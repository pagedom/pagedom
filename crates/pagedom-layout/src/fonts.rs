//! CSS `@font-face` loading, WOFF/WOFF2 decompression, and `fontique` metadata override registration.
//!
//! Supports:
//! - TrueType (`.ttf`), OpenType CFF (`.otf`), TrueType Collection (`.ttc`)
//! - WOFF 1.0 (`.woff`) and WOFF 2.0 (`.woff2`) via pure-Rust `wuff`
//! - `data:` URIs (base64 or percent-encoded)
//! - Opt-in local filesystem paths resolved relative to `base_dir`
//! - Deterministic offline behavior (`http://` and `https://` URLs are skipped cleanly)

use pagedom_css::{FontFaceRule, FontFaceSrc, FontStyle as CssFontStyle};
use parley::fontique::{
    FontInfoOverride, FontStyle as FontiqueStyle, FontWeight as FontiqueWeight,
};

use crate::FontContext;
use crate::diagnostics::{Diagnostic, DiagnosticCode, DiagnosticSeverity};
use crate::resources::{
    AssetContext, DataUriError, LocalAssetError, ResourceKind, VirtualLoadResult, decode_data_uri,
    truncated_target,
};

/// Defensive maximum size for a single web font asset or decoded SFNT binary (32 MiB).
const MAX_FONT_BYTES: usize = 32 * 1024 * 1024;

/// Owned `@font-face` metadata overrides stored alongside custom font blobs so both the
/// main `FontContext` and Rayon worker `thread_local!` font contexts register identically.
#[derive(Debug, Clone, Default)]
pub(crate) struct OwnedFontOverride {
    pub family_name: Option<String>,
    pub weight: Option<u16>,
    pub style: Option<CssFontStyle>,
}

impl OwnedFontOverride {
    pub(crate) fn as_fontique(&self) -> FontInfoOverride<'_> {
        FontInfoOverride {
            family_name: self.family_name.as_deref(),
            weight: self.weight.map(|w| FontiqueWeight::new(f32::from(w))),
            style: self.style.map(|s| match s {
                CssFontStyle::Normal => FontiqueStyle::Normal,
                CssFontStyle::Italic => FontiqueStyle::Italic,
                CssFontStyle::Oblique => FontiqueStyle::Oblique(None),
            }),
            ..Default::default()
        }
    }
}

/// Returns `true` if `bytes` begins with a recognized OpenType/TrueType/TTC magic header.
#[must_use]
pub(crate) fn is_sfnt_font(bytes: &[u8]) -> bool {
    if bytes.len() < 12 {
        return false;
    }
    matches!(
        &bytes[..4],
        [0x00, 0x01, 0x00, 0x00] | b"OTTO" | b"true" | b"ttcf"
    )
}

fn validate_woff1_header(bytes: &[u8]) -> bool {
    // WOFF 1.0 header is 44 bytes: `numTables` at 12..14, `totalSfntSize` at 16..20.
    if bytes.len() < 44 {
        return false;
    }
    let num_tables = usize::from(u16::from_be_bytes([bytes[12], bytes[13]]));
    let Ok(total_sfnt_size) = usize::try_from(u32::from_be_bytes([
        bytes[16], bytes[17], bytes[18], bytes[19],
    ])) else {
        return false;
    };
    if !(12..=MAX_FONT_BYTES).contains(&total_sfnt_size) {
        return false;
    }
    let Some(dir_end) = num_tables.checked_mul(20).and_then(|n| n.checked_add(44)) else {
        return false;
    };
    if dir_end > bytes.len() {
        return false;
    }
    let mut sum_orig = 0usize;
    for i in 0..num_tables {
        let entry = 44 + i * 20;
        let Ok(orig_len) = usize::try_from(u32::from_be_bytes([
            bytes[entry + 12],
            bytes[entry + 13],
            bytes[entry + 14],
            bytes[entry + 15],
        ])) else {
            return false;
        };
        if orig_len > MAX_FONT_BYTES {
            return false;
        }
        sum_orig = sum_orig.saturating_add(orig_len);
        if sum_orig > MAX_FONT_BYTES {
            return false;
        }
    }
    true
}

fn validate_woff2_header(bytes: &[u8]) -> bool {
    // WOFF 2.0 header is 48 bytes: `totalSfntSize` at 16..20, `totalCompressedSize` at 20..24.
    if bytes.len() < 48 {
        return false;
    }
    let Ok(total_sfnt_size) = usize::try_from(u32::from_be_bytes([
        bytes[16], bytes[17], bytes[18], bytes[19],
    ])) else {
        return false;
    };
    let Ok(total_compressed_size) = usize::try_from(u32::from_be_bytes([
        bytes[20], bytes[21], bytes[22], bytes[23],
    ])) else {
        return false;
    };
    (12..=MAX_FONT_BYTES).contains(&total_sfnt_size) && total_compressed_size <= bytes.len()
}

/// Validates or decompresses raw font bytes (TTF, OTF, TTC, WOFF 1.0, or WOFF 2.0)
/// into raw SFNT bytes suitable for `fontique` and `krilla`.
#[must_use]
pub(crate) fn decode_font_bytes(bytes: Vec<u8>) -> Option<Vec<u8>> {
    if bytes.len() < 12 || bytes.len() > MAX_FONT_BYTES {
        return None;
    }

    if bytes.starts_with(b"wOF2") {
        if !validate_woff2_header(&bytes) {
            return None;
        }
        let decoded = wuff::decompress_woff2(&bytes).ok()?;
        if decoded.len() <= MAX_FONT_BYTES && is_sfnt_font(&decoded) {
            return Some(decoded);
        }
        return None;
    }

    if bytes.starts_with(b"wOFF") {
        if !validate_woff1_header(&bytes) {
            return None;
        }
        let decoded = wuff::decompress_woff1(&bytes).ok()?;
        if decoded.len() <= MAX_FONT_BYTES && is_sfnt_font(&decoded) {
            return Some(decoded);
        }
        return None;
    }

    if is_sfnt_font(&bytes) {
        return Some(bytes);
    }

    None
}

/// Loads all `@font-face` rules into `font_cx`, returning the number of faces successfully registered.
pub(crate) fn load_font_faces(
    rules: &[FontFaceRule],
    assets: AssetContext<'_>,
    font_cx: &mut FontContext,
) -> usize {
    let mut loaded = 0usize;

    for rule in rules {
        if rule.family.trim().is_empty() {
            continue;
        }
        for src in &rule.sources {
            match src {
                FontFaceSrc::Local(name) => {
                    if name.eq_ignore_ascii_case(&rule.family)
                        && font_cx.as_parley_mut().collection.family_id(name).is_some()
                    {
                        break;
                    }
                }
                FontFaceSrc::Url { url, format } => {
                    if let Some(fmt) = format
                        && is_unsupported_format(fmt)
                    {
                        continue;
                    }
                    let trimmed_url = url.trim();
                    let Some(raw) = load_font_url(trimmed_url, &rule.family, assets) else {
                        continue;
                    };
                    let Some(sfnt) = decode_font_bytes(raw) else {
                        assets.record_diagnostic(Diagnostic::new(
                            DiagnosticSeverity::Error,
                            DiagnosticCode::InvalidFont,
                            format!(
                                "failed to decode @font-face font binary for family '{}'",
                                rule.family
                            ),
                            Some(truncated_target(trimmed_url)),
                            None,
                        ));
                        continue;
                    };
                    let override_info = OwnedFontOverride {
                        family_name: Some(rule.family.clone()),
                        // Preserve variable font weight axes when a range like `100 900` is declared.
                        weight: rule.weight.and_then(|(lo, hi)| (lo == hi).then_some(lo)),
                        style: rule.style,
                    };
                    font_cx.register_sfnt_with_override(sfnt, Some(override_info));
                    loaded += 1;
                    break;
                }
            }
        }
    }

    loaded
}

fn is_unsupported_format(fmt: &str) -> bool {
    let lower = fmt.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "eot" | "embedded-opentype" | "svg")
}

fn load_font_url(url: &str, family: &str, assets: AssetContext<'_>) -> Option<Vec<u8>> {
    if url.is_empty() {
        return None;
    }

    match decode_data_uri(url, MAX_FONT_BYTES) {
        Ok(decoded) => return Some(decoded.bytes),
        Err(DataUriError::Malformed) => {
            assets.record_diagnostic(Diagnostic::new(
                DiagnosticSeverity::Error,
                DiagnosticCode::InvalidFont,
                format!("failed to decode data: URI @font-face font for family '{family}'"),
                Some(truncated_target(url)),
                None,
            ));
            return None;
        }
        Err(DataUriError::SizeLimitExceeded) => {
            assets.record_diagnostic(Diagnostic::new(
                DiagnosticSeverity::Error,
                DiagnosticCode::InvalidFont,
                format!("data: URI @font-face font exceeds size limit for family '{family}'"),
                Some(truncated_target(url)),
                None,
            ));
            return None;
        }
        Err(DataUriError::NotDataUri) => {}
    }

    match assets.load_virtual(ResourceKind::Font, url, MAX_FONT_BYTES) {
        VirtualLoadResult::Loaded(bytes) => return Some(bytes),
        VirtualLoadResult::SizeLimitExceeded { .. } => {
            assets.record_diagnostic(Diagnostic::new(
                DiagnosticSeverity::Warning,
                DiagnosticCode::MissingResource,
                format!("@font-face resource exceeds size limit: {url}"),
                Some(url.to_owned()),
                None,
            ));
            return None;
        }
        VirtualLoadResult::NotFound => {}
    }

    match assets.load_local_bytes(url, MAX_FONT_BYTES) {
        Ok((_, bytes)) => Some(bytes),
        Err(LocalAssetError::RemoteUrl) => {
            assets.record_diagnostic(Diagnostic::new(
                DiagnosticSeverity::Warning,
                DiagnosticCode::BlockedRemoteResource,
                format!("blocked remote @font-face resource in offline mode: {url}"),
                Some(url.to_owned()),
                None,
            ));
            None
        }
        Err(LocalAssetError::BlockedPath) => {
            assets.record_diagnostic(Diagnostic::new(
                DiagnosticSeverity::Warning,
                DiagnosticCode::MissingResource,
                format!("blocked disallowed local @font-face path: {url}"),
                Some(url.to_owned()),
                None,
            ));
            None
        }
        Err(LocalAssetError::SizeLimitExceeded) => {
            assets.record_diagnostic(Diagnostic::new(
                DiagnosticSeverity::Warning,
                DiagnosticCode::MissingResource,
                format!("@font-face resource exceeds size limit: {url}"),
                Some(url.to_owned()),
                None,
            ));
            None
        }
        Err(LocalAssetError::NoBaseDir | LocalAssetError::NotFound | LocalAssetError::IoError) => {
            assets.record_diagnostic(Diagnostic::new(
                DiagnosticSeverity::Warning,
                DiagnosticCode::MissingResource,
                format!("could not resolve @font-face resource: {url}"),
                Some(url.to_owned()),
                None,
            ));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_malformed_woff1_woff2_and_non_font_payloads_safely() {
        assert!(decode_font_bytes(Vec::new()).is_none());
        assert!(decode_font_bytes(b"not a font file at all".to_vec()).is_none());
        // Truncated/corrupt WOFF1 header
        assert!(decode_font_bytes(b"wOFF\x00\x01\x00\x00\x00\x00\x00\x2c".to_vec()).is_none());
        // Truncated/corrupt WOFF2 header
        assert!(decode_font_bytes(b"wOF2\x00\x01\x00\x00\x00\x00\x00\x30".to_vec()).is_none());
        // Valid SFNT magic header passes validation
        assert!(decode_font_bytes(b"OTTO\x00\x01\x00\x00\x00\x00\x00\x00".to_vec()).is_some());
    }

    #[test]
    fn rejects_oversized_woff1_and_woff2_headers_before_decompression() {
        // WOFF 1.0 header claiming totalSfntSize = 0x7FFF_FFFF (~2 GiB).
        let mut woff1_bomb = vec![0u8; 44];
        woff1_bomb[0..4].copy_from_slice(b"wOFF");
        woff1_bomb[16..20].copy_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
        assert!(!validate_woff1_header(&woff1_bomb));
        assert!(decode_font_bytes(woff1_bomb).is_none());

        // WOFF 1.0 header with valid totalSfntSize but forged table origLength > MAX_FONT_BYTES.
        let mut woff1_table_bomb = vec![0u8; 64];
        woff1_table_bomb[0..4].copy_from_slice(b"wOFF");
        woff1_table_bomb[12..14].copy_from_slice(&1u16.to_be_bytes()); // numTables = 1
        woff1_table_bomb[16..20].copy_from_slice(&1024u32.to_be_bytes()); // totalSfntSize = 1024
        woff1_table_bomb[56..60].copy_from_slice(&0x7FFF_FFFFu32.to_be_bytes()); // table origLength
        assert!(!validate_woff1_header(&woff1_table_bomb));
        assert!(decode_font_bytes(woff1_table_bomb).is_none());

        // WOFF 2.0 header claiming totalSfntSize = 0x7FFF_FFFF (~2 GiB).
        let mut woff2_bomb = vec![0u8; 48];
        woff2_bomb[0..4].copy_from_slice(b"wOF2");
        woff2_bomb[16..20].copy_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
        assert!(!validate_woff2_header(&woff2_bomb));
        assert!(decode_font_bytes(woff2_bomb).is_none());

        // WOFF 2.0 header claiming totalCompressedSize larger than file payload.
        let mut woff2_comp_bomb = vec![0u8; 48];
        woff2_comp_bomb[0..4].copy_from_slice(b"wOF2");
        woff2_comp_bomb[16..20].copy_from_slice(&1024u32.to_be_bytes());
        woff2_comp_bomb[20..24].copy_from_slice(&4096u32.to_be_bytes());
        assert!(!validate_woff2_header(&woff2_comp_bomb));
        assert!(decode_font_bytes(woff2_comp_bomb).is_none());
    }
}
