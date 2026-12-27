//! Structured, deterministic render diagnostics and preflight warnings.
//!
//! Diagnostics are non-fatal observations collected during stylesheet loading,
//! asset decoding, font resolution, accessibility preflight analysis, and
//! pagination (e.g., missing resources, blocked remote URLs, `@import` cycles,
//! missing font families, accessibility issues, and box overflows).

use std::fmt;
use std::sync::Mutex;

/// Severity level of a render [`Diagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticSeverity {
    /// Informational observation that does not indicate a rendering defect.
    Info,
    /// Non-fatal issue that may degrade output fidelity or accessibility.
    Warning,
    /// Serious non-fatal issue (e.g., corrupt asset or `@import` cycle).
    Error,
}

impl DiagnosticSeverity {
    /// Returns the lowercase canonical string representation (`"info"`, `"warning"`, `"error"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

impl fmt::Display for DiagnosticSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Machine-readable category of a render [`Diagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticCode {
    /// Referenced stylesheet, image, font, or attachment could not be resolved.
    MissingResource,
    /// Remote `http://` or `https://` URL was skipped in offline mode with no `ResourceLoader` hit.
    BlockedRemoteResource,
    /// Image asset was loaded but failed format detection or decoding.
    InvalidImage,
    /// Font asset was loaded but failed SFNT/WOFF/WOFF2 validation or decompression.
    InvalidFont,
    /// Recursive CSS `@import` cycle was detected and broken.
    ImportCycle,
    /// Explicit non-generic CSS `font-family` was not found in registered or system fonts.
    MissingFontFamily,
    /// Accessibility preflight issue (missing `lang`, missing `<title>`, missing `alt`, skipped heading level).
    AccessibilityIssue,
    /// Laid-out content fragment overflowed the printable page width or height by more than `1.0pt`.
    BoxOverflow,
}

impl DiagnosticCode {
    /// Returns the `PascalCase` canonical name matching the enum variant.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingResource => "MissingResource",
            Self::BlockedRemoteResource => "BlockedRemoteResource",
            Self::InvalidImage => "InvalidImage",
            Self::InvalidFont => "InvalidFont",
            Self::ImportCycle => "ImportCycle",
            Self::MissingFontFamily => "MissingFontFamily",
            Self::AccessibilityIssue => "AccessibilityIssue",
            Self::BoxOverflow => "BoxOverflow",
        }
    }
}

impl fmt::Display for DiagnosticCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single structured, deterministic diagnostic emitted during rendering.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Diagnostic {
    pub severity: DiagnosticSeverity,
    pub code: DiagnosticCode,
    pub message: String,
    pub target: Option<String>,
    pub page: Option<usize>,
}

impl Diagnostic {
    /// Creates a new [`Diagnostic`] with optional `target` and 1-based `page`.
    #[must_use]
    pub fn new(
        severity: DiagnosticSeverity,
        code: DiagnosticCode,
        message: impl Into<String>,
        target: Option<String>,
        page: Option<usize>,
    ) -> Self {
        Self {
            severity,
            code,
            message: message.into(),
            target,
            page,
        }
    }

    /// Creates a [`DiagnosticSeverity::Warning`] diagnostic.
    #[must_use]
    pub fn warning(code: DiagnosticCode, message: impl Into<String>) -> Self {
        Self::new(DiagnosticSeverity::Warning, code, message, None, None)
    }

    /// Attaches a resource/element target string.
    #[must_use]
    pub fn with_target(mut self, target: impl Into<String>) -> Self {
        self.target = Some(target.into());
        self
    }

    /// Attaches a 1-based page number.
    #[must_use]
    pub const fn with_page(mut self, page: usize) -> Self {
        self.page = Some(page);
        self
    }

    /// Formats this diagnostic as a concise JSON object string without external serde dependencies.
    #[must_use]
    pub fn to_json(&self) -> String {
        let target_json = self
            .target
            .as_deref()
            .map_or_else(|| "null".to_owned(), json_string);
        let page_json = self
            .page
            .map_or_else(|| "null".to_owned(), |p| p.to_string());
        format!(
            "{{\"severity\":{},\"code\":{},\"message\":{},\"target\":{target_json},\"page\":{page_json}}}",
            json_string(self.severity.as_str()),
            json_string(self.code.as_str()),
            json_string(&self.message),
        )
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}: {}", self.severity, self.code, self.message)?;
        if let Some(target) = &self.target {
            write!(f, " (target: {target})")?;
        }
        if let Some(page) = self.page {
            write!(f, " (page: {page})")?;
        }
        Ok(())
    }
}

/// Serializes a slice of [`Diagnostic`]s into a JSON array string.
#[must_use]
pub fn diagnostics_to_json(diagnostics: &[Diagnostic]) -> String {
    let mut out = String::from("[");
    for (idx, diag) in diagnostics.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&diag.to_json());
    }
    out.push(']');
    out
}

/// Sorts and deduplicates diagnostics into a strictly deterministic order.
pub fn normalize_diagnostics(diagnostics: &mut Vec<Diagnostic>) {
    diagnostics.sort();
    diagnostics.dedup();
}

/// Thread-safe diagnostic sink shared across sequential and Rayon-parallel layout stages.
#[derive(Debug, Default)]
pub struct DiagnosticCollector {
    items: Mutex<Vec<Diagnostic>>,
}

impl DiagnosticCollector {
    /// Creates an empty collector.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a single diagnostic event.
    pub fn push(&self, diagnostic: Diagnostic) {
        self.items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(diagnostic);
    }

    /// Appends multiple diagnostics.
    pub fn extend<I: IntoIterator<Item = Diagnostic>>(&self, diagnostics: I) {
        self.items
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(diagnostics);
    }

    /// Drains all collected diagnostics into a sorted, deduplicated `Vec`.
    #[must_use]
    pub fn finish(self) -> Vec<Diagnostic> {
        let mut items = self
            .items
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        normalize_diagnostics(&mut items);
        items
    }
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Returns `true` if `url` targets a remote or non-local scheme (`http://`, `https://`,
/// `ftp://`, `ws://`, other RFC 3986 schemes besides `data:` and `file:`, or protocol-relative
/// `//...` / UNC `\\...` paths) without heap allocation.
#[must_use]
pub fn is_remote_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.starts_with("//") || trimmed.starts_with("\\\\") {
        return true;
    }
    let bytes = trimmed.as_bytes();
    let Some(colon_idx) = bytes.iter().position(|&b| b == b':') else {
        return false;
    };
    // Require at least 2 scheme characters so Windows drive letters (`C:\...`) are not
    // misclassified as remote URL schemes.
    if colon_idx < 2 || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    if !bytes[1..colon_idx]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return false;
    }
    let scheme = &trimmed[..colon_idx];
    !scheme.eq_ignore_ascii_case("data") && !scheme.eq_ignore_ascii_case("file")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_remote_url_classifies_schemes_protocol_relative_and_local_paths() {
        assert!(is_remote_url("http://example.com/a.css"));
        assert!(is_remote_url("HTTPS://EXAMPLE.COM/logo.png"));
        assert!(is_remote_url("ftp://files.example.com/font.woff2"));
        assert!(is_remote_url("ws://socket.example.com/live"));
        assert!(is_remote_url("//cdn.example.com/style.css"));
        assert!(is_remote_url("//host/share/secret.png"));
        assert!(is_remote_url(r"\\host\share\secret.png"));

        assert!(!is_remote_url("data:image/png;base64,AAAA"));
        assert!(!is_remote_url("DATA:text/css,body{}"));
        assert!(!is_remote_url("file:///etc/passwd"));
        assert!(!is_remote_url(r"C:\Windows\win.ini"));
        assert!(!is_remote_url("assets/logo.png"));
        assert!(!is_remote_url("./sub/style.css?v=1"));
        assert!(!is_remote_url("dir/with:colon/logo.png"));
    }
}
