//! Safe, opt-in virtual asset resolution (`ResourceLoader` and `MemoryResourceLoader`).
//!
//! Pagedom never performs implicit outbound network requests during rendering, defending
//! multi-tenant servers against SSRF. Callers that need to serve pre-fetched, in-memory,
//! database-backed, or allowlist-checked assets (stylesheets, `@font-face` fonts, images,
//! and `<link rel="attachment">` files) can supply a [`ResourceLoader`] instead of writing
//! temporary files into `base_dir`.

use std::collections::{BTreeMap, HashMap};
#[cfg(not(target_arch = "wasm32"))]
use std::fs;
#[cfg(not(target_arch = "wasm32"))]
use std::io::Read as _;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use pagedom_css::Pt;

/// Classification of an external asset requested during HTML/CSS rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceKind {
    /// `<link rel="stylesheet">` or CSS `@import` stylesheet.
    Stylesheet,
    /// CSS `@font-face` font binary (`.ttf`, `.otf`, `.ttc`, `.woff`, `.woff2`).
    Font,
    /// `<img>`, CSS `background-image: url(...)`, or `list-style-image: url(...)`.
    Image,
    /// Declarative `<link rel="attachment">` embedded file.
    Attachment,
}

/// Safe, opt-in asset resolver for external URLs referenced by HTML and CSS.
///
/// Implementations must be `Send + Sync` so Rayon-parallel layout stages can query assets
/// without locking. Returning `None` falls back to `base_dir` (for local relative files)
/// or gracefully skips the asset.
pub trait ResourceLoader: Send + Sync {
    /// Resolves `url` for a resource of type `kind`, returning raw asset bytes if available.
    fn load(&self, kind: ResourceKind, url: &str) -> Option<Vec<u8>>;
}

/// Deterministic in-memory [`ResourceLoader`] backed by a [`BTreeMap`].
///
/// Supports exact URL lookup as well as normalized fallbacks (stripping leading `./`
/// or trailing `?query` / `#fragment`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryResourceLoader {
    resources: BTreeMap<String, Vec<u8>>,
}

impl MemoryResourceLoader {
    /// Creates an empty [`MemoryResourceLoader`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces a resource payload for `url`.
    pub fn insert(&mut self, url: impl Into<String>, data: impl Into<Vec<u8>>) -> &mut Self {
        self.resources.insert(url.into(), data.into());
        self
    }

    /// Builder-style helper that inserts a resource payload for `url` and returns `self`.
    #[must_use]
    pub fn with_resource(mut self, url: impl Into<String>, data: impl Into<Vec<u8>>) -> Self {
        self.resources.insert(url.into(), data.into());
        self
    }

    /// Removes a resource by exact URL key, returning its previous bytes if present.
    pub fn remove(&mut self, url: &str) -> Option<Vec<u8>> {
        self.resources.remove(url)
    }

    /// Clears all stored resources.
    pub fn clear(&mut self) {
        self.resources.clear();
    }

    /// Returns the number of registered resources.
    #[must_use]
    pub fn len(&self) -> usize {
        self.resources.len()
    }

    /// Returns `true` if no resources are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.resources.is_empty()
    }

    /// Returns a slice reference to a stored resource using exact or normalized lookup.
    #[must_use]
    pub fn get(&self, url: &str) -> Option<&[u8]> {
        let trimmed = url.trim();
        if let Some(bytes) = self.resources.get(trimmed) {
            return Some(bytes.as_slice());
        }
        let no_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
        if no_query != trimmed
            && let Some(bytes) = self.resources.get(no_query)
        {
            return Some(bytes.as_slice());
        }
        if let Some(stripped) = no_query.strip_prefix("./")
            && let Some(bytes) = self.resources.get(stripped)
        {
            return Some(bytes.as_slice());
        }
        None
    }
}

impl ResourceLoader for MemoryResourceLoader {
    fn load(&self, _kind: ResourceKind, url: &str) -> Option<Vec<u8>> {
        self.get(url).map(<[u8]>::to_vec)
    }
}

use crate::diagnostics::{Diagnostic, DiagnosticCollector, is_remote_url};
use crate::media::ImageSource;

/// Defensive maximum byte length for a local relative asset URL path before filesystem lookup.
#[cfg(not(target_arch = "wasm32"))]
const MAX_LOCAL_PATH_BYTES: usize = 16 * 1024;

/// Returns `true` if `url` begins with a `data:` scheme (ASCII case-insensitive).
#[must_use]
pub fn is_data_uri(url: &str) -> bool {
    url.trim()
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
}

/// Truncates long URLs (such as inline `data:` URIs) cleanly on a UTF-8 char boundary for diagnostics.
#[must_use]
pub fn truncated_target(url: &str) -> String {
    const MAX_LEN: usize = 64;
    if url.len() <= MAX_LEN {
        url.to_owned()
    } else {
        let mut end = MAX_LEN;
        while !url.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &url[..end])
    }
}

/// Decoded payload and optional normalized lowercase MIME type from a `data:` URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedDataUri {
    pub bytes: Vec<u8>,
    pub mime: Option<String>,
}

/// Failure reason when attempting to decode a `data:` URI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataUriError {
    /// Input does not begin with a `data:` scheme.
    NotDataUri,
    /// `data:` URI syntax or base64 payload is malformed.
    Malformed,
    /// Decoded payload exceeds the configured `max_bytes` budget.
    SizeLimitExceeded,
}

/// Decodes a `data:` URI (case-insensitive prefix, base64 or percent-encoded) while validating
/// payload length *before* allocating decoded buffers.
///
/// # Errors
/// Returns [`DataUriError::NotDataUri`] when `url` is not a `data:` URI,
/// [`DataUriError::Malformed`] when the URI header or base64 encoding is invalid, or
/// [`DataUriError::SizeLimitExceeded`] when the decoded payload would exceed `max_bytes`.
pub fn decode_data_uri(url: &str, max_bytes: usize) -> Result<DecodedDataUri, DataUriError> {
    let trimmed = url.trim();
    let Some(rest) = trimmed
        .get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case("data:"))
        .map(|_| &trimmed[5..])
    else {
        return Err(DataUriError::NotDataUri);
    };

    let Some((meta, payload)) = rest.split_once(',') else {
        return Err(DataUriError::Malformed);
    };
    let is_base64 = meta
        .split(';')
        .any(|part| part.trim().eq_ignore_ascii_case("base64"));
    let mime = meta
        .split(';')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("base64"))
        .map(str::to_ascii_lowercase);

    let bytes = if is_base64 {
        let max_b64_len = (max_bytes / 3)
            .saturating_mul(4)
            .saturating_add(if max_bytes % 3 == 0 { 0 } else { 4 });

        let mut non_ws_len = 0usize;
        for &b in payload.as_bytes() {
            if !b.is_ascii_whitespace() {
                non_ws_len += 1;
                if non_ws_len > max_b64_len {
                    return Err(DataUriError::SizeLimitExceeded);
                }
            }
        }

        let decoded = if non_ws_len == payload.len() {
            STANDARD
                .decode(payload.as_bytes())
                .or_else(|_| STANDARD_NO_PAD.decode(payload.as_bytes()))
                .map_err(|_| DataUriError::Malformed)?
        } else {
            let mut compact = Vec::with_capacity(non_ws_len);
            for &b in payload.as_bytes() {
                if !b.is_ascii_whitespace() {
                    compact.push(b);
                }
            }
            STANDARD
                .decode(&compact)
                .or_else(|_| STANDARD_NO_PAD.decode(&compact))
                .map_err(|_| DataUriError::Malformed)?
        };
        if decoded.len() > max_bytes {
            return Err(DataUriError::SizeLimitExceeded);
        }
        decoded
    } else {
        percent_decode_bounded(payload, max_bytes).ok_or(DataUriError::SizeLimitExceeded)?
    };

    Ok(DecodedDataUri { bytes, mime })
}

fn percent_decode_bounded(input: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    let mut decoded_len = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && hex_val(bytes[i + 1]).is_some()
            && hex_val(bytes[i + 2]).is_some()
        {
            i += 3;
        } else {
            i += 1;
        }
        decoded_len += 1;
        if decoded_len > max_bytes {
            return None;
        }
    }

    let mut out = Vec::with_capacity(decoded_len);
    let mut j = 0usize;
    while j < bytes.len() {
        if bytes[j] == b'%'
            && j + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[j + 1]), hex_val(bytes[j + 2]))
        {
            out.push((hi << 4) | lo);
            j += 3;
            continue;
        }
        out.push(bytes[j]);
        j += 1;
    }
    Some(out)
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Outcome of querying a [`ResourceLoader`] with an explicit byte-size budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VirtualLoadResult {
    /// No loader was configured or the loader returned `None`.
    NotFound,
    /// The loader returned bytes within `max_bytes`.
    Loaded(Vec<u8>),
    /// The loader returned bytes exceeding `max_bytes` (callers must not fall back to `base_dir`).
    SizeLimitExceeded { actual: usize, max: usize },
}

/// Queries an optional virtual [`ResourceLoader`] while distinguishing missing entries from
/// entries that exceed `max_bytes`.
#[must_use]
pub fn load_virtual_resource(
    loader: Option<&dyn ResourceLoader>,
    kind: ResourceKind,
    url: &str,
    max_bytes: usize,
) -> VirtualLoadResult {
    let Some(loader) = loader else {
        return VirtualLoadResult::NotFound;
    };
    let Some(bytes) = loader.load(kind, url) else {
        return VirtualLoadResult::NotFound;
    };
    if bytes.len() > max_bytes {
        VirtualLoadResult::SizeLimitExceeded {
            actual: bytes.len(),
            max: max_bytes,
        }
    } else {
        VirtualLoadResult::Loaded(bytes)
    }
}

/// Failure reason when resolving a local filesystem asset relative to `base_dir`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalAssetError {
    /// No `base_dir` was configured (or filesystem access is unavailable on `wasm32`).
    NoBaseDir,
    /// URL targets a remote/non-file scheme or protocol-relative/UNC path.
    RemoteUrl,
    /// URL attempted a disallowed local path (`file://`, absolute path, drive prefix, `..`, symlink escape, or NUL byte).
    BlockedPath,
    /// File does not exist or is not a regular file.
    NotFound,
    /// File exceeds the configured `max_bytes` budget.
    SizeLimitExceeded,
    /// Underlying filesystem read failed.
    IoError,
}

/// Resolves and reads a local asset strictly contained within `base_dir`, enforcing path
/// sandboxing (no remote/non-file schemes, no `file://`, no UNC `//`/`\\`, no absolute paths,
/// no drive prefixes, no `..` traversal, no symlink escape) and bounded reading via `File::take`.
///
/// # Errors
/// Returns [`LocalAssetError`] describing why the local asset could not be loaded.
pub fn load_local_asset(
    url: &str,
    base_dir: Option<&Path>,
    max_bytes: usize,
) -> Result<(PathBuf, Vec<u8>), LocalAssetError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(LocalAssetError::NotFound);
    }
    if is_remote_url(trimmed) {
        return Err(LocalAssetError::RemoteUrl);
    }
    if is_data_uri(trimmed)
        || trimmed
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        return Err(LocalAssetError::BlockedPath);
    }

    #[cfg(target_arch = "wasm32")]
    {
        let _ = (base_dir, max_bytes);
        Err(LocalAssetError::NoBaseDir)
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(base) = base_dir else {
            return Err(LocalAssetError::NoBaseDir);
        };

        let stripped = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
        if stripped.is_empty() {
            return Err(LocalAssetError::NotFound);
        }

        let decoded_bytes = percent_decode_bounded(stripped, MAX_LOCAL_PATH_BYTES)
            .ok_or(LocalAssetError::BlockedPath)?;
        if decoded_bytes.contains(&0) {
            return Err(LocalAssetError::BlockedPath);
        }
        let decoded = String::from_utf8(decoded_bytes).map_err(|_| LocalAssetError::BlockedPath)?;
        if decoded.is_empty() {
            return Err(LocalAssetError::NotFound);
        }
        if decoded.starts_with('/') || decoded.starts_with('\\') {
            return Err(LocalAssetError::BlockedPath);
        }
        let dbytes = decoded.as_bytes();
        if dbytes.len() >= 2 && dbytes[0].is_ascii_alphabetic() && dbytes[1] == b':' {
            return Err(LocalAssetError::BlockedPath);
        }

        let mut rel = PathBuf::new();
        for segment in decoded.split(['/', '\\']) {
            if segment.is_empty() || segment == "." {
                continue;
            }
            if segment == ".." {
                return Err(LocalAssetError::BlockedPath);
            }
            rel.push(segment);
        }
        if rel.as_os_str().is_empty() {
            return Err(LocalAssetError::NotFound);
        }
        if !rel
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        {
            return Err(LocalAssetError::BlockedPath);
        }

        let canonical_base = fs::canonicalize(base).map_err(|_| LocalAssetError::NotFound)?;
        let candidate = canonical_base.join(&rel);
        let canonical_candidate =
            fs::canonicalize(&candidate).map_err(|_| LocalAssetError::NotFound)?;
        if !canonical_candidate.starts_with(&canonical_base) {
            return Err(LocalAssetError::BlockedPath);
        }

        let file = fs::File::open(&canonical_candidate).map_err(|_| LocalAssetError::NotFound)?;
        let metadata = file.metadata().map_err(|_| LocalAssetError::IoError)?;
        if !metadata.is_file() {
            return Err(LocalAssetError::NotFound);
        }

        let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        let initial_cap = usize::try_from(metadata.len().min(limit).min(1024 * 1024)).unwrap_or(0);
        let mut bytes = Vec::with_capacity(initial_cap);
        file.take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| LocalAssetError::IoError)?;
        if bytes.len() > max_bytes {
            return Err(LocalAssetError::SizeLimitExceeded);
        }

        Ok((canonical_candidate, bytes))
    }
}

/// Decoded image entry stored in [`ImageCache`].
pub(crate) type CachedImageEntry = Option<(ImageSource, Pt, Pt)>;

/// Lookup result for [`ImageCache::get`].
pub(crate) enum ImageCacheLookup {
    Hit(CachedImageEntry),
    Miss,
}

/// Per-document decoded-image cache so repeated `<img>`, CSS `background-image: url(...)`,
/// and `list-style-image` references are read, decoded, and header-measured once and share
/// the same underlying `Arc<Vec<u8>>`.
#[derive(Default)]
pub(crate) struct ImageCache {
    entries: Mutex<HashMap<String, CachedImageEntry>>,
}

impl ImageCache {
    #[must_use]
    pub(crate) fn get(&self, key: &str) -> ImageCacheLookup {
        match self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
        {
            Some(entry) => ImageCacheLookup::Hit(entry.clone()),
            None => ImageCacheLookup::Miss,
        }
    }

    pub(crate) fn insert(&self, key: String, value: CachedImageEntry) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, value);
    }
}

/// Internal `Copy` context bundling optional filesystem `base_dir`, virtual [`ResourceLoader`],
/// optional [`DiagnosticCollector`], and optional per-document [`ImageCache`].
#[derive(Clone, Copy, Default)]
pub(crate) struct AssetContext<'a> {
    pub base_dir: Option<&'a Path>,
    pub loader: Option<&'a dyn ResourceLoader>,
    pub diagnostics: Option<&'a DiagnosticCollector>,
    pub image_cache: Option<&'a ImageCache>,
}

impl<'a> AssetContext<'a> {
    #[must_use]
    pub(crate) const fn new(
        base_dir: Option<&'a Path>,
        loader: Option<&'a dyn ResourceLoader>,
    ) -> Self {
        Self {
            base_dir,
            loader,
            diagnostics: None,
            image_cache: None,
        }
    }

    #[must_use]
    pub(crate) const fn with_diagnostics(
        mut self,
        diagnostics: Option<&'a DiagnosticCollector>,
    ) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    #[must_use]
    pub(crate) const fn with_image_cache(mut self, image_cache: Option<&'a ImageCache>) -> Self {
        self.image_cache = image_cache;
        self
    }

    pub(crate) fn record_diagnostic(self, diagnostic: Diagnostic) {
        if let Some(collector) = self.diagnostics {
            collector.push(diagnostic);
        }
    }

    /// Attempts to load `url` via the virtual [`ResourceLoader`] if configured,
    /// enforcing `max_bytes` and distinguishing size-limit violations from missing entries.
    #[must_use]
    pub(crate) fn load_virtual(
        self,
        kind: ResourceKind,
        url: &str,
        max_bytes: usize,
    ) -> VirtualLoadResult {
        load_virtual_resource(self.loader, kind, url, max_bytes)
    }

    /// Attempts to load a local relative asset strictly contained within `self.base_dir`.
    ///
    /// # Errors
    /// Returns [`LocalAssetError`] if the URL is remote, disallowed, missing, or exceeds `max_bytes`.
    pub(crate) fn load_local_bytes(
        self,
        url: &str,
        max_bytes: usize,
    ) -> Result<(PathBuf, Vec<u8>), LocalAssetError> {
        load_local_asset(url, self.base_dir, max_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_resource_loader_resolves_exact_and_normalized_urls() {
        let loader = MemoryResourceLoader::new()
            .with_resource("theme.css", b"body { color: red; }".to_vec())
            .with_resource("https://cdn.example.com/logo.png", b"png-bytes".to_vec());

        assert_eq!(loader.len(), 2);
        assert!(!loader.is_empty());
        assert_eq!(
            loader
                .load(ResourceKind::Stylesheet, "theme.css")
                .as_deref(),
            Some(b"body { color: red; }".as_slice())
        );
        assert_eq!(
            loader
                .load(ResourceKind::Stylesheet, "./theme.css?v=42#top")
                .as_deref(),
            Some(b"body { color: red; }".as_slice())
        );
        assert_eq!(
            loader
                .load(ResourceKind::Image, "https://cdn.example.com/logo.png")
                .as_deref(),
            Some(b"png-bytes".as_slice())
        );
        assert!(loader.load(ResourceKind::Image, "missing.png").is_none());
    }

    #[test]
    fn decode_data_uri_enforces_size_limit_and_case_insensitivity() {
        let ok = decode_data_uri("DATA:Text/CSS;BASE64, Ym9keSB7IGNvbG9yOiByZWQ7IH0= ", 64)
            .expect("valid data URI");
        assert_eq!(ok.mime.as_deref(), Some("text/css"));
        assert_eq!(ok.bytes, b"body { color: red; }");

        let pct =
            decode_data_uri("data:text/plain,hello%20world%21", 64).expect("percent data URI");
        assert_eq!(pct.mime.as_deref(), Some("text/plain"));
        assert_eq!(pct.bytes, b"hello world!");

        // Oversized base64 fails fast before allocating full decoded payload.
        let huge_b64 = format!(
            "data:application/octet-stream;base64,{}",
            "AAAA".repeat(10_000)
        );
        assert_eq!(
            decode_data_uri(&huge_b64, 64),
            Err(DataUriError::SizeLimitExceeded)
        );

        // Oversized percent-encoded payload fails fast.
        let huge_pct = format!("data:text/plain,{}", "%41".repeat(200));
        assert_eq!(
            decode_data_uri(&huge_pct, 64),
            Err(DataUriError::SizeLimitExceeded)
        );

        assert_eq!(
            decode_data_uri("data:text/css;base64,!!!not-valid!!!", 64),
            Err(DataUriError::Malformed)
        );
        assert_eq!(
            decode_data_uri("data:missing-comma", 64),
            Err(DataUriError::Malformed)
        );
        assert_eq!(
            decode_data_uri("https://example.com/a.css", 64),
            Err(DataUriError::NotDataUri)
        );
    }

    #[test]
    fn load_virtual_resource_distinguishes_size_limit_from_missing() {
        let loader = MemoryResourceLoader::new().with_resource("big.bin", vec![0u8; 128]);
        assert_eq!(
            load_virtual_resource(Some(&loader), ResourceKind::Image, "big.bin", 64),
            VirtualLoadResult::SizeLimitExceeded {
                actual: 128,
                max: 64
            }
        );
        assert_eq!(
            load_virtual_resource(Some(&loader), ResourceKind::Image, "missing.bin", 64),
            VirtualLoadResult::NotFound
        );
        assert_eq!(
            load_virtual_resource(Some(&loader), ResourceKind::Image, "big.bin", 128),
            VirtualLoadResult::Loaded(vec![0u8; 128])
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn load_local_asset_blocks_traversal_absolute_file_unc_symlink_and_oversized() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "pagedom_asset_hardening_{}_{nonce}",
            std::process::id()
        ));
        let base_dir = root.join("base");
        let sub_dir = base_dir.join("sub");
        let outside_file = root.join("secret.txt");
        let inside_file = sub_dir.join("my logo.txt");
        let oversized_file = base_dir.join("big.bin");

        fs::create_dir_all(&sub_dir).expect("create temp dirs");
        fs::write(&outside_file, b"TOP-SECRET").expect("write outside secret");
        fs::write(&inside_file, b"SAFE-ASSET").expect("write inside asset");
        fs::write(&oversized_file, vec![b'X'; 128]).expect("write oversized asset");

        // Valid relative assets (including `./`, `?query`, `#fragment`, percent-encoded space) succeed.
        let (_, loaded) =
            load_local_asset("./sub/my%20logo.txt?v=1#frag", Some(&base_dir), 1024).expect("valid");
        assert_eq!(loaded, b"SAFE-ASSET");

        // Bounded read rejects oversized file.
        assert_eq!(
            load_local_asset("big.bin", Some(&base_dir), 64),
            Err(LocalAssetError::SizeLimitExceeded)
        );

        // Disallowed local paths & schemes must all be blocked.
        for blocked in [
            "/etc/passwd",
            r"C:\Windows\win.ini",
            "C:/Windows/win.ini",
            "C:relative.txt",
            "file:///etc/passwd",
            "FILE:///C:/Windows/win.ini",
            "../secret.txt",
            "../../secret.txt",
            "sub/../../secret.txt",
            r"sub\..\..\secret.txt",
            "%2e%2e/secret.txt",
            "%2fetc%2fpasswd",
            "sub/my%20logo.txt%00.png",
        ] {
            assert_eq!(
                load_local_asset(blocked, Some(&base_dir), 1024),
                Err(LocalAssetError::BlockedPath),
                "expected BlockedPath for {blocked}"
            );
        }

        // Remote schemes and protocol-relative / UNC paths must return RemoteUrl.
        for remote in [
            "//host/share/x",
            r"\\host\share\x",
            "http://example.com/a.png",
            "https://example.com/a.png",
            "ftp://example.com/a.png",
        ] {
            assert_eq!(
                load_local_asset(remote, Some(&base_dir), 1024),
                Err(LocalAssetError::RemoteUrl),
                "expected RemoteUrl for {remote}"
            );
        }

        // Symlink escape inside `base_dir` pointing to `outside_file` must be blocked.
        let escape_link = base_dir.join("escape.txt");
        #[cfg(unix)]
        let link_res = std::os::unix::fs::symlink(&outside_file, &escape_link);
        #[cfg(windows)]
        let link_res = std::os::windows::fs::symlink_file(&outside_file, &escape_link);
        if link_res.is_ok() {
            assert_eq!(
                load_local_asset("escape.txt", Some(&base_dir), 1024),
                Err(LocalAssetError::BlockedPath),
                "symlink escaping base_dir must be blocked"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }
}
