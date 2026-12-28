//! Command-line interface for Pagedom.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const DEFAULT_WATCH_INTERVAL_MS: u64 = 300;
const MAX_WATCH_DEPTH: usize = 6;
const MAX_WATCH_FILES: usize = 2_048;

fn print_usage() {
    eprintln!(
        "Usage:\n  \
         pagedom <input.html> [-o <output.pdf>] [options]\n  \
         pagedom <input1.html> <input2.html> ... [--out-dir <dir>] [options]\n  \
         pagedom watch <input.html> [-o <output.pdf>] [options]\n\n\
         Options:\n  \
         -o, --output <path>         Output PDF path (single-file mode; defaults to <input>.pdf)\n  \
         --out-dir <dir>             Output directory for single or multi-file batch renders\n  \
         --css <file.css>            Additional author CSS stylesheet (repeatable)\n  \
         --watch                     Watch input HTML, --css, and local assets and re-render on change\n  \
         --interval-ms <ms>          Poll interval for watch mode (default: {DEFAULT_WATCH_INTERVAL_MS})\n  \
         --once                      In watch mode, perform one render and exit\n  \
         --tagged                    Emit tagged PDF\n  \
         --pdf-ua | --pdf-ua-1       Emit PDF/UA-1 accessible PDF\n  \
         --pdf-a2a | --pdf-a-2a      Emit PDF/A-2a archival + tagged PDF\n  \
         --pdf-a2b | --pdf-a-2b      Emit PDF/A-2b archival PDF\n  \
         --pdf-a3a | --pdf-a-3a      Emit PDF/A-3a archival + tagged PDF\n  \
         --pdf-a3b | --pdf-a-3b      Emit PDF/A-3b archival PDF\n  \
         --pdf-a2a-ua1               Emit dual PDF/A-2a + PDF/UA-1 PDF\n  \
         --pdf-a3a-ua1               Emit dual PDF/A-3a + PDF/UA-1 PDF\n  \
         --pdf-a4  | --pdf-a-4       Emit PDF/A-4 (PDF 2.0) archival PDF\n  \
         --pdf-a4f | --pdf-a-4f      Emit PDF/A-4f (PDF 2.0 + embedded files) PDF\n  \
         --pdf-a4e | --pdf-a-4e      Emit PDF/A-4e (PDF 2.0 engineering) PDF\n  \
         --pdf-standard <name>       Select standard by name (e.g. pdf/a-2a, pdf/a-3a+ua-1, pdf/a-4, pdf/ua-1)\n  \
         --diagnostics               Print structured render diagnostics to stderr\n  \
         --strict-warnings           Exit non-zero if any Warning or Error diagnostic is emitted\n  \
         --pages <spec>              Select 1-based page ranges (e.g. 1-3,5 or 2- or -3)\n  \
         --watermark-html <file>     Stamp an HTML document as a foreground watermark on every page\n  \
         --background-html <file>    Stamp an HTML document as a background letterhead behind every page\n  \
         --xmp                       Emit XMP metadata stream\n  \
         --title <T>                 Override document title\n  \
         --lang <L>                  Override document language\n  \
         --author <A>                Add document author (repeatable)\n  \
         --description <D>           Override document description\n  \
         --creation-date <ISO8601>   Deterministic creation/modification date\n  \
         --attach <FILE>             Embed file attachment (repeatable)\n  \
         --attach-factur-x <XML>     Embed Factur-X / ZUGFeRD XML attachment\n  \
         --profile                   Print per-stage render timing summary\n  \
         --flamegraph <out.svg>      Write SVG flamegraph\n  \
         --folded <out.folded>       Write folded stack profile\n  \
         --runs <N>                  Render N times and report warm median (default: 1)\n  \
         -h, --help                  Show this help message\n  \
         -V, --version               Print version"
    );
}

fn infer_attachment_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("xml") => "text/xml",
        Some("json") => "application/json",
        Some("csv") => "text/csv",
        Some("txt") => "text/plain",
        Some("html" | "htm") => "text/html",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachmentSpec {
    path: PathBuf,
    factur_x: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PageRange {
    /// 1-based inclusive start page (`None` means page 1).
    start: Option<usize>,
    /// 1-based inclusive end page (`None` means last page).
    end: Option<usize>,
}

fn parse_page_spec(spec: &str) -> Result<Vec<PageRange>, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty --pages specification".to_owned());
    }
    let mut ranges = Vec::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            return Err(format!("invalid empty range in --pages: {spec}"));
        }
        if let Some((left, right)) = token.split_once('-') {
            if right.contains('-') {
                return Err(format!("invalid page range '{token}' in --pages: {spec}"));
            }
            let start = if left.trim().is_empty() {
                None
            } else {
                let n = left
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| format!("invalid page number '{left}' in --pages: {spec}"))?;
                if n == 0 {
                    return Err(format!(
                        "page numbers are 1-based (got 0) in --pages: {spec}"
                    ));
                }
                Some(n)
            };
            let end = if right.trim().is_empty() {
                None
            } else {
                let n = right
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| format!("invalid page number '{right}' in --pages: {spec}"))?;
                if n == 0 {
                    return Err(format!(
                        "page numbers are 1-based (got 0) in --pages: {spec}"
                    ));
                }
                Some(n)
            };
            if start.is_none() && end.is_none() {
                return Err(format!("invalid page range '{token}' in --pages: {spec}"));
            }
            if let (Some(s), Some(e)) = (start, end)
                && s > e
            {
                return Err(format!(
                    "page range start ({s}) exceeds end ({e}) in --pages: {spec}"
                ));
            }
            ranges.push(PageRange { start, end });
        } else {
            let n = token
                .parse::<usize>()
                .map_err(|_| format!("invalid page number '{token}' in --pages: {spec}"))?;
            if n == 0 {
                return Err(format!(
                    "page numbers are 1-based (got 0) in --pages: {spec}"
                ));
            }
            ranges.push(PageRange {
                start: Some(n),
                end: Some(n),
            });
        }
    }
    Ok(ranges)
}

fn resolve_page_indices(ranges: &[PageRange], total_pages: usize) -> Result<Vec<usize>, String> {
    if total_pages == 0 {
        return Err("document has no pages to select".to_owned());
    }
    let mut indices = Vec::new();
    for range in ranges {
        let start = range.start.unwrap_or(1);
        let end = range.end.unwrap_or(total_pages);
        if start > total_pages {
            return Err(format!(
                "requested page {start} is out of range (document has {total_pages} page(s))"
            ));
        }
        if end > total_pages {
            return Err(format!(
                "requested page {end} is out of range (document has {total_pages} page(s))"
            ));
        }
        for page in start..=end {
            indices.push(page - 1);
        }
    }
    Ok(indices)
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
struct CliConfig {
    inputs: Vec<PathBuf>,
    outputs: Vec<PathBuf>,
    out_dir: Option<PathBuf>,
    css_files: Vec<PathBuf>,
    watch: bool,
    interval_ms: u64,
    once: bool,
    show_profile: bool,
    flamegraph_path: Option<PathBuf>,
    folded_path: Option<PathBuf>,
    runs: usize,
    pdf_standard: pagedom::PdfStandard,
    pages: Option<Vec<PageRange>>,
    xmp_metadata: bool,
    meta_overrides: pagedom::PdfMetadata,
    creation_date: Option<pagedom::PdfDateTime>,
    attachments: Vec<AttachmentSpec>,
    watermark_html: Option<PathBuf>,
    background_html: Option<PathBuf>,
    show_diagnostics: bool,
    strict_warnings: bool,
}

impl CliConfig {
    fn primary_input(&self) -> &Path {
        &self.inputs[0]
    }

    fn primary_output(&self) -> &Path {
        &self.outputs[0]
    }
}

#[derive(Debug, Clone, PartialEq)]
enum ParseOutcome {
    Version,
    Help,
    Run(Box<CliConfig>),
}

fn next_value<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for {flag}"))
}

#[allow(clippy::too_many_lines)]
fn parse_args(args: &[String]) -> Result<ParseOutcome, String> {
    if args.is_empty() {
        return Ok(ParseOutcome::Help);
    }

    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut output: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut css_files: Vec<PathBuf> = Vec::new();
    let mut watch = false;
    let mut interval_ms = DEFAULT_WATCH_INTERVAL_MS;
    let mut once = false;
    let mut show_profile = false;
    let mut flamegraph_path: Option<PathBuf> = None;
    let mut folded_path: Option<PathBuf> = None;
    let mut runs: usize = 1;
    let mut pdf_standard = pagedom::PdfStandard::Standard;
    let mut pages: Option<Vec<PageRange>> = None;
    let mut xmp_metadata = false;
    let mut meta_overrides = pagedom::PdfMetadata::default();
    let mut creation_date: Option<pagedom::PdfDateTime> = None;
    let mut attachments: Vec<AttachmentSpec> = Vec::new();
    let mut watermark_html: Option<PathBuf> = None;
    let mut background_html: Option<PathBuf> = None;
    let mut show_diagnostics = false;
    let mut strict_warnings = false;
    let mut positional_only = false;

    let mut i = 0;
    if args.first().map(String::as_str) == Some("watch") {
        watch = true;
        i = 1;
    }

    while i < args.len() {
        if positional_only {
            inputs.push(PathBuf::from(&args[i]));
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--" => {
                positional_only = true;
            }
            "-V" | "--version" => {
                return Ok(ParseOutcome::Version);
            }
            "-h" | "--help" => {
                return Ok(ParseOutcome::Help);
            }
            "-o" | "--output" => {
                output = Some(PathBuf::from(next_value(args, &mut i, "--output")?));
            }
            "--out-dir" => {
                out_dir = Some(PathBuf::from(next_value(args, &mut i, "--out-dir")?));
            }
            "--css" => {
                css_files.push(PathBuf::from(next_value(args, &mut i, "--css")?));
            }
            "--watch" => {
                watch = true;
            }
            "--interval-ms" => {
                let val = next_value(args, &mut i, "--interval-ms")?;
                match val.parse::<u64>() {
                    Ok(ms) if ms >= 1 => interval_ms = ms,
                    _ => return Err(format!("invalid --interval-ms value: {val}")),
                }
            }
            "--once" => {
                once = true;
            }
            "--tagged" => {
                pdf_standard = pagedom::PdfStandard::Tagged;
            }
            "--pdf-ua" | "--pdf-ua-1" => {
                pdf_standard = pagedom::PdfStandard::PdfUa1;
            }
            "--pdf-a2a" | "--pdf-a-2a" => {
                pdf_standard = pagedom::PdfStandard::PdfA2a;
            }
            "--pdf-a2b" | "--pdf-a-2b" => {
                pdf_standard = pagedom::PdfStandard::PdfA2b;
            }
            "--pdf-a3a" | "--pdf-a-3a" => {
                pdf_standard = pagedom::PdfStandard::PdfA3a;
            }
            "--pdf-a3b" | "--pdf-a-3b" => {
                pdf_standard = pagedom::PdfStandard::PdfA3b;
            }
            "--pdf-a2a-ua1" | "--pdf-a-2a-ua-1" => {
                pdf_standard = pagedom::PdfStandard::PdfA2aUa1;
            }
            "--pdf-a3a-ua1" | "--pdf-a-3a-ua-1" => {
                pdf_standard = pagedom::PdfStandard::PdfA3aUa1;
            }
            "--diagnostics" => {
                show_diagnostics = true;
            }
            "--strict-warnings" => {
                show_diagnostics = true;
                strict_warnings = true;
            }
            "--pdf-a4" | "--pdf-a-4" => {
                pdf_standard = pagedom::PdfStandard::PdfA4;
            }
            "--pdf-a4f" | "--pdf-a-4f" => {
                pdf_standard = pagedom::PdfStandard::PdfA4f;
            }
            "--pdf-a4e" | "--pdf-a-4e" => {
                pdf_standard = pagedom::PdfStandard::PdfA4e;
            }
            "--pdf-standard" => {
                let val = next_value(args, &mut i, "--pdf-standard")?;
                if let Some(std) = pagedom::PdfStandard::parse(val) {
                    pdf_standard = std;
                } else {
                    return Err(format!("unknown --pdf-standard value: {val}"));
                }
            }
            "--pages" => {
                let val = next_value(args, &mut i, "--pages")?;
                pages = Some(parse_page_spec(val)?);
            }
            "--watermark-html" => {
                watermark_html = Some(PathBuf::from(next_value(args, &mut i, "--watermark-html")?));
            }
            "--background-html" => {
                background_html = Some(PathBuf::from(next_value(
                    args,
                    &mut i,
                    "--background-html",
                )?));
            }
            "--xmp" => {
                xmp_metadata = true;
            }
            "--title" => {
                meta_overrides.title = Some(next_value(args, &mut i, "--title")?.to_owned());
            }
            "--lang" | "--language" => {
                meta_overrides.language = Some(next_value(args, &mut i, "--lang")?.to_owned());
            }
            "--author" => {
                meta_overrides
                    .authors
                    .push(next_value(args, &mut i, "--author")?.to_owned());
            }
            "--description" => {
                meta_overrides.description =
                    Some(next_value(args, &mut i, "--description")?.to_owned());
            }
            "--creation-date" => {
                let val = next_value(args, &mut i, "--creation-date")?;
                if let Some(dt) = pagedom::PdfDateTime::parse_iso8601(val) {
                    creation_date = Some(dt);
                } else {
                    return Err(format!("invalid ISO 8601 --creation-date: {val}"));
                }
            }
            "--attach" => {
                let val = next_value(args, &mut i, "--attach")?;
                attachments.push(AttachmentSpec {
                    path: PathBuf::from(val),
                    factur_x: false,
                });
            }
            "--attach-factur-x" | "--attach-zugferd" => {
                let val = next_value(args, &mut i, "--attach-factur-x")?;
                attachments.push(AttachmentSpec {
                    path: PathBuf::from(val),
                    factur_x: true,
                });
            }
            "--profile" => {
                show_profile = true;
            }
            "--flamegraph" => {
                flamegraph_path = Some(PathBuf::from(next_value(args, &mut i, "--flamegraph")?));
            }
            "--folded" => {
                folded_path = Some(PathBuf::from(next_value(args, &mut i, "--folded")?));
            }
            "--runs" => {
                let val = next_value(args, &mut i, "--runs")?;
                match val.parse::<usize>() {
                    Ok(parsed) if parsed >= 1 => runs = parsed,
                    _ => return Err(format!("invalid --runs value (expected >= 1): {val}")),
                }
            }
            other if !other.starts_with('-') => {
                inputs.push(PathBuf::from(other));
            }
            unknown => {
                return Err(format!("unrecognized argument: {unknown}"));
            }
        }
        i += 1;
    }

    if inputs.is_empty() {
        return Err("missing <input.html>".to_owned());
    }
    if output.is_some() && out_dir.is_some() {
        return Err("cannot specify both --output and --out-dir".to_owned());
    }
    if inputs.len() > 1 && output.is_some() {
        return Err(
            "cannot use --output with multiple input files; use --out-dir instead".to_owned(),
        );
    }
    if inputs.len() > 1 && watch {
        return Err("--watch supports only a single input file".to_owned());
    }

    let outputs: Vec<PathBuf> = if let Some(dir) = &out_dir {
        let mut out_paths = Vec::with_capacity(inputs.len());
        let mut seen = HashSet::with_capacity(inputs.len());
        for inp in &inputs {
            let stem = inp
                .file_stem()
                .ok_or_else(|| format!("invalid input filename: {}", inp.display()))?;
            let mut target = dir.join(stem);
            target.set_extension("pdf");
            if !seen.insert(target.clone()) {
                return Err(format!(
                    "duplicate output path {} in --out-dir",
                    target.display()
                ));
            }
            out_paths.push(target);
        }
        out_paths
    } else if let Some(out) = output {
        vec![out]
    } else {
        let mut out_paths = Vec::with_capacity(inputs.len());
        let mut seen = HashSet::with_capacity(inputs.len());
        for inp in &inputs {
            let target = inp.with_extension("pdf");
            if inputs.len() > 1 && !seen.insert(target.clone()) {
                return Err(format!("duplicate output path {}", target.display()));
            }
            out_paths.push(target);
        }
        out_paths
    };

    Ok(ParseOutcome::Run(Box::new(CliConfig {
        inputs,
        outputs,
        out_dir,
        css_files,
        watch,
        interval_ms,
        once,
        show_profile,
        flamegraph_path,
        folded_path,
        runs,
        pdf_standard,
        pages,
        xmp_metadata,
        meta_overrides,
        creation_date,
        attachments,
        watermark_html,
        background_html,
        show_diagnostics,
        strict_warnings,
    })))
}

fn load_attachments(specs: &[AttachmentSpec]) -> Result<Vec<pagedom::PdfAttachment>, String> {
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let bytes = fs::read(&spec.path).map_err(|err| {
            let kind = if spec.factur_x {
                "Factur-X XML"
            } else {
                "attachment"
            };
            format!("failed to read {kind} {}: {err}", spec.path.display())
        })?;
        if spec.factur_x {
            out.push(pagedom::PdfAttachment::factur_x(bytes));
        } else {
            let filename = spec
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("attachment.bin")
                .to_owned();
            let mime = infer_attachment_mime(&spec.path);
            let rel = if filename.eq_ignore_ascii_case("factur-x.xml")
                || filename.eq_ignore_ascii_case("zugferd-invoice.xml")
            {
                pagedom::AttachmentRelationship::Alternative
            } else {
                pagedom::AttachmentRelationship::Data
            };
            out.push(
                pagedom::PdfAttachment::new(filename.clone(), bytes)
                    .with_mime_type(mime)
                    .with_description(format!("Embedded attachment: {filename}"))
                    .with_relationship(rel),
            );
        }
    }
    Ok(out)
}

fn resolve_base_dir(input: &Path) -> Option<PathBuf> {
    input.parent().map(|p| {
        if p.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            p.to_path_buf()
        }
    })
}

#[derive(Default)]
struct LoadedOverlay {
    html: String,
    options: pagedom::RenderOptions,
}

#[derive(Default)]
struct OverlayInputs {
    background: Option<LoadedOverlay>,
    watermark: Option<LoadedOverlay>,
}

impl OverlayInputs {
    const fn is_empty(&self) -> bool {
        self.background.is_none() && self.watermark.is_none()
    }
}

fn load_overlay_input(path: &Path, label: &str) -> Result<LoadedOverlay, String> {
    let html = fs::read_to_string(path)
        .map_err(|err| format!("failed to read {label} {}: {err}", path.display()))?;
    let options = pagedom::RenderOptions {
        base_dir: resolve_base_dir(path),
        ..pagedom::RenderOptions::default()
    };
    Ok(LoadedOverlay { html, options })
}

fn load_shared_options_and_overlays(
    config: &CliConfig,
) -> Result<(pagedom::RenderOptions, OverlayInputs), String> {
    let mut extra_stylesheets = Vec::with_capacity(config.css_files.len());
    for css_path in &config.css_files {
        let css = fs::read_to_string(css_path)
            .map_err(|err| format!("failed to read CSS {}: {err}", css_path.display()))?;
        extra_stylesheets.push(css);
    }

    let attachments = load_attachments(&config.attachments)?;

    let options = pagedom::RenderOptions {
        base_dir: None,
        extra_stylesheets,
        pdf_standard: config.pdf_standard,
        xmp_metadata: config.xmp_metadata,
        metadata: config.meta_overrides.clone(),
        creation_date: config.creation_date,
        attachments,
        ..pagedom::RenderOptions::default()
    };

    let background = config
        .background_html
        .as_deref()
        .map(|p| load_overlay_input(p, "--background-html"))
        .transpose()?;
    let watermark = config
        .watermark_html
        .as_deref()
        .map(|p| load_overlay_input(p, "--watermark-html"))
        .transpose()?;

    Ok((
        options,
        OverlayInputs {
            background,
            watermark,
        },
    ))
}

fn load_render_inputs(
    config: &CliConfig,
) -> Result<(String, pagedom::RenderOptions, OverlayInputs), String> {
    let input = config.primary_input();
    let html = fs::read_to_string(input)
        .map_err(|err| format!("failed to read {}: {err}", input.display()))?;
    let (mut options, overlays) = load_shared_options_and_overlays(config)?;
    options.base_dir = resolve_base_dir(input);
    Ok((html, options, overlays))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

type WatchSnapshot = BTreeMap<PathBuf, FileStamp>;

fn is_watched_asset_extension(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some(
            "css"
                | "html"
                | "htm"
                | "svg"
                | "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "gif"
                | "ttf"
                | "otf"
                | "woff"
                | "woff2"
                | "xml"
        )
    )
}

/// Drops `.` components so `./a.svg` and `a.svg` compare equal.
fn strip_cur_dir(path: &Path) -> PathBuf {
    path.components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect()
}

/// Returns `true` if both paths name the same file, resolving relative/absolute spellings, `..`,
/// and symlinked parents on disk when a lexical comparison is inconclusive.
fn is_same_file(a: &Path, b: &Path) -> bool {
    if strip_cur_dir(a) == strip_cur_dir(b) {
        return true;
    }
    // Only touch the filesystem for plausible matches; this runs per file on every poll.
    let same_name = match (a.file_name(), b.file_name()) {
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
        _ => false,
    };
    same_name
        && matches!(
            (fs::canonicalize(a), fs::canonicalize(b)),
            (Ok(x), Ok(y)) if x == y
        )
}

fn record_file_stamp(snapshot: &mut WatchSnapshot, path: &Path) {
    if let Ok(meta) = fs::metadata(path)
        && meta.is_file()
    {
        snapshot.insert(
            strip_cur_dir(path),
            FileStamp {
                len: meta.len(),
                modified: meta.modified().ok(),
            },
        );
    }
}

fn scan_watch_dir(
    dir: &Path,
    excluded_outputs: &[&Path],
    depth: usize,
    snapshot: &mut WatchSnapshot,
) {
    if depth > MAX_WATCH_DEPTH || snapshot.len() >= MAX_WATCH_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if snapshot.len() >= MAX_WATCH_FILES {
            break;
        }
        if excluded_outputs.iter().any(|ex| is_same_file(ex, &path)) {
            continue;
        }
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            scan_watch_dir(&path, excluded_outputs, depth + 1, snapshot);
        } else if meta.is_file() && is_watched_asset_extension(&path) {
            snapshot.insert(
                strip_cur_dir(&path),
                FileStamp {
                    len: meta.len(),
                    modified: meta.modified().ok(),
                },
            );
        }
    }
}

fn collect_watch_snapshot(config: &CliConfig) -> WatchSnapshot {
    let mut snapshot = WatchSnapshot::new();
    let input = config.primary_input();
    let mut excluded: Vec<&Path> = vec![config.primary_output()];
    if let Some(fg) = config.flamegraph_path.as_deref() {
        excluded.push(fg);
    }
    if let Some(folded) = config.folded_path.as_deref() {
        excluded.push(folded);
    }

    if let Some(parent) = input.parent() {
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        scan_watch_dir(dir, &excluded, 0, &mut snapshot);
    }

    // Always include explicitly specified input, stylesheets, attachments, and overlay templates.
    record_file_stamp(&mut snapshot, input);
    for css in &config.css_files {
        record_file_stamp(&mut snapshot, css);
    }
    for att in &config.attachments {
        record_file_stamp(&mut snapshot, &att.path);
    }
    if let Some(wm) = &config.watermark_html {
        record_file_stamp(&mut snapshot, wm);
    }
    if let Some(bg) = &config.background_html {
        record_file_stamp(&mut snapshot, bg);
    }

    snapshot
}

fn changed_files(prev: &WatchSnapshot, next: &WatchSnapshot) -> Vec<PathBuf> {
    let mut changed = Vec::new();
    for (path, stamp) in next {
        if prev.get(path) != Some(stamp) {
            changed.push(path.clone());
        }
    }
    for path in prev.keys() {
        if !next.contains_key(path) {
            changed.push(path.clone());
        }
    }
    changed
}

fn format_changed_label(changed: &[PathBuf]) -> String {
    let Some(first) = changed.first() else {
        return "unknown".to_owned();
    };
    let name = first
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_else(|| first.display().to_string(), str::to_owned);
    if changed.len() > 1 {
        format!("{name} (+{} more)", changed.len() - 1)
    } else {
        name
    }
}

fn write_profile_outputs(
    config: &CliConfig,
    profile: Option<&pagedom::RenderProfile>,
) -> Result<(), String> {
    let wants_profile =
        config.show_profile || config.flamegraph_path.is_some() || config.folded_path.is_some();
    let Some(profile) = profile else {
        if wants_profile {
            eprintln!(
                "pagedom: warning: --profile/--flamegraph/--folded output is unavailable when --pages, --watermark-html, or --background-html is active"
            );
        }
        return Ok(());
    };
    if config.show_profile {
        eprint!("{}", profile.format_summary());
    }
    if let Some(svg_path) = &config.flamegraph_path {
        let title = format!(
            "Pagedom Flamegraph — {}",
            config
                .primary_input()
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("document")
        );
        let svg = profile.to_flamegraph_svg(&title);
        fs::write(svg_path, svg)
            .map_err(|err| format!("failed to write flamegraph {}: {err}", svg_path.display()))?;
        eprintln!("pagedom: wrote flamegraph {}", svg_path.display());
    }
    if let Some(folded) = &config.folded_path {
        fs::write(folded, profile.to_folded_stacks())
            .map_err(|err| format!("failed to write folded stacks {}: {err}", folded.display()))?;
    }
    Ok(())
}

struct CliRenderResult {
    bytes: Vec<u8>,
    profile: Option<pagedom::RenderProfile>,
    elapsed_ms: f64,
    diagnostics: Vec<pagedom::Diagnostic>,
}

fn render_pdf_with_options(
    engine: &pagedom::Engine,
    html: &str,
    options: &pagedom::RenderOptions,
    pages: Option<&[PageRange]>,
    overlays: &OverlayInputs,
    collect_diagnostics: bool,
) -> Result<CliRenderResult, String> {
    if pages.is_some() || !overlays.is_empty() {
        let start = Instant::now();
        let mut doc = engine
            .render_document_with(html, options)
            .map_err(|err| format!("render failed: {err}"))?;
        if let Some(bg) = &overlays.background {
            let bg_doc = engine
                .render_document_with(&bg.html, &bg.options)
                .map_err(|err| format!("background overlay render failed: {err}"))?;
            doc = doc
                .overlay(&bg_doc, pagedom::OverlayMode::Background)
                .map_err(|err| format!("background overlay failed: {err}"))?;
        }
        if let Some(wm) = &overlays.watermark {
            let wm_doc = engine
                .render_document_with(&wm.html, &wm.options)
                .map_err(|err| format!("watermark overlay render failed: {err}"))?;
            doc = doc
                .overlay(&wm_doc, pagedom::OverlayMode::Foreground)
                .map_err(|err| format!("watermark overlay failed: {err}"))?;
        }
        if let Some(ranges) = pages {
            let indices = resolve_page_indices(ranges, doc.page_count())?;
            doc = doc
                .slice_pages(&indices)
                .map_err(|err| format!("page slicing failed: {err}"))?;
        }
        let diagnostics = if collect_diagnostics {
            doc.diagnostics().to_vec()
        } else {
            Vec::new()
        };
        let bytes = doc
            .to_pdf()
            .map_err(|err| format!("PDF serialization failed: {err}"))?;
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        Ok(CliRenderResult {
            bytes,
            profile: None,
            elapsed_ms,
            diagnostics,
        })
    } else if collect_diagnostics {
        let (bytes, profile, diagnostics) = engine
            .render_html_profiled_with_diagnostics(html, options)
            .map_err(|err| format!("render failed: {err}"))?;
        let elapsed_ms = profile.total_us as f64 / 1000.0;
        Ok(CliRenderResult {
            bytes,
            profile: Some(profile),
            elapsed_ms,
            diagnostics,
        })
    } else {
        let (bytes, profile) = engine
            .render_html_profiled(html, options)
            .map_err(|err| format!("render failed: {err}"))?;
        let elapsed_ms = profile.total_us as f64 / 1000.0;
        Ok(CliRenderResult {
            bytes,
            profile: Some(profile),
            elapsed_ms,
            diagnostics: Vec::new(),
        })
    }
}

fn render_once(
    engine: &pagedom::Engine,
    config: &CliConfig,
) -> Result<(usize, f64, Option<pagedom::RenderProfile>), String> {
    let (html, options, overlays) = load_render_inputs(config)?;
    let rendered = render_pdf_with_options(
        engine,
        &html,
        &options,
        config.pages.as_deref(),
        &overlays,
        config.show_diagnostics,
    )?;
    if config.show_diagnostics {
        let mut has_warning_or_error = false;
        for diag in &rendered.diagnostics {
            eprintln!("{diag}");
            if matches!(
                diag.severity,
                pagedom::DiagnosticSeverity::Warning | pagedom::DiagnosticSeverity::Error
            ) {
                has_warning_or_error = true;
            }
        }
        if config.strict_warnings && has_warning_or_error {
            return Err(format!(
                "aborting due to --strict-warnings ({} diagnostic(s))",
                rendered.diagnostics.len()
            ));
        }
    }
    let bytes = rendered.bytes;
    let profile = rendered.profile;
    let elapsed_ms = rendered.elapsed_ms;
    let output = config.primary_output();
    if let Some(dir) = &config.out_dir {
        fs::create_dir_all(dir)
            .map_err(|err| format!("failed to create output directory {}: {err}", dir.display()))?;
    }
    fs::write(output, &bytes)
        .map_err(|err| format!("failed to write {}: {err}", output.display()))?;
    Ok((bytes.len(), elapsed_ms, profile))
}

#[allow(clippy::too_many_lines)]
fn run_batch(engine: &pagedom::Engine, config: &CliConfig, init_ms: f64) -> ExitCode {
    let (base_options, overlays) = match load_shared_options_and_overlays(config) {
        Ok(loaded) => loaded,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(dir) = &config.out_dir
        && let Err(err) = fs::create_dir_all(dir)
    {
        eprintln!(
            "error: failed to create output directory {}: {err}",
            dir.display()
        );
        return ExitCode::FAILURE;
    }

    let mut htmls = Vec::with_capacity(config.inputs.len());
    for input in &config.inputs {
        match fs::read_to_string(input) {
            Ok(html) => htmls.push(html),
            Err(err) => {
                eprintln!("error: failed to read {}: {err}", input.display());
                return ExitCode::FAILURE;
            }
        }
    }

    let batch_start = Instant::now();
    let mut rendered_pdfs: Vec<Vec<u8>> = vec![Vec::new(); config.inputs.len()];

    if config.pages.is_none() && overlays.is_empty() && !config.show_diagnostics {
        let mut groups: BTreeMap<Option<PathBuf>, Vec<usize>> = BTreeMap::new();
        for (idx, input) in config.inputs.iter().enumerate() {
            groups.entry(resolve_base_dir(input)).or_default().push(idx);
        }

        for (base_dir, indices) in groups {
            let mut opts = base_options.clone();
            opts.base_dir = base_dir;
            let group_htmls: Vec<&str> = indices.iter().map(|&idx| htmls[idx].as_str()).collect();
            let results = engine.render_batch(&group_htmls, &opts);
            for (idx, result) in indices.into_iter().zip(results) {
                match result {
                    Ok(pdf) => rendered_pdfs[idx] = pdf,
                    Err(err) => {
                        eprintln!(
                            "error: render failed for {}: {err}",
                            config.inputs[idx].display()
                        );
                        return ExitCode::FAILURE;
                    }
                }
            }
        }
    } else {
        let bg_doc = match overlays.background.as_ref() {
            Some(bg) => match engine.render_document_with(&bg.html, &bg.options) {
                Ok(doc) => Some(doc),
                Err(err) => {
                    eprintln!("error: background overlay render failed: {err}");
                    return ExitCode::FAILURE;
                }
            },
            None => None,
        };
        let wm_doc = match overlays.watermark.as_ref() {
            Some(wm) => match engine.render_document_with(&wm.html, &wm.options) {
                Ok(doc) => Some(doc),
                Err(err) => {
                    eprintln!("error: watermark overlay render failed: {err}");
                    return ExitCode::FAILURE;
                }
            },
            None => None,
        };

        let mut total_strict_diags = 0usize;
        let mut has_warning_or_error = false;
        for (idx, (input, html)) in config.inputs.iter().zip(htmls.iter()).enumerate() {
            let mut opts = base_options.clone();
            opts.base_dir = resolve_base_dir(input);

            let (pdf, diagnostics) = if config.pages.is_none()
                && bg_doc.is_none()
                && wm_doc.is_none()
            {
                match engine.render_html_with_diagnostics(html, &opts) {
                    Ok(out) => (out.pdf, out.diagnostics),
                    Err(err) => {
                        eprintln!("error: render failed for {}: {err}", input.display());
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                let mut doc = match engine.render_document_with(html, &opts) {
                    Ok(doc) => doc,
                    Err(err) => {
                        eprintln!("error: render failed for {}: {err}", input.display());
                        return ExitCode::FAILURE;
                    }
                };
                if let Some(bg) = bg_doc.as_ref() {
                    doc = match doc.overlay(bg, pagedom::OverlayMode::Background) {
                        Ok(stamped) => stamped,
                        Err(err) => {
                            eprintln!(
                                "error: background overlay failed for {}: {err}",
                                input.display()
                            );
                            return ExitCode::FAILURE;
                        }
                    };
                }
                if let Some(wm) = wm_doc.as_ref() {
                    doc = match doc.overlay(wm, pagedom::OverlayMode::Foreground) {
                        Ok(stamped) => stamped,
                        Err(err) => {
                            eprintln!(
                                "error: watermark overlay failed for {}: {err}",
                                input.display()
                            );
                            return ExitCode::FAILURE;
                        }
                    };
                }
                if let Some(ranges) = config.pages.as_deref() {
                    let page_indices = match resolve_page_indices(ranges, doc.page_count()) {
                        Ok(indices) => indices,
                        Err(err) => {
                            eprintln!("error: {} ({err})", input.display());
                            return ExitCode::FAILURE;
                        }
                    };
                    doc = match doc.slice_pages(&page_indices) {
                        Ok(sliced) => sliced,
                        Err(err) => {
                            eprintln!("error: page slicing failed for {}: {err}", input.display());
                            return ExitCode::FAILURE;
                        }
                    };
                }
                let diagnostics = if config.show_diagnostics {
                    doc.diagnostics().to_vec()
                } else {
                    Vec::new()
                };
                let pdf = match doc.to_pdf() {
                    Ok(pdf) => pdf,
                    Err(err) => {
                        eprintln!(
                            "error: PDF serialization failed for {}: {err}",
                            input.display()
                        );
                        return ExitCode::FAILURE;
                    }
                };
                (pdf, diagnostics)
            };

            if config.show_diagnostics {
                for diag in &diagnostics {
                    eprintln!("{}: {diag}", input.display());
                    if matches!(
                        diag.severity,
                        pagedom::DiagnosticSeverity::Warning | pagedom::DiagnosticSeverity::Error
                    ) {
                        has_warning_or_error = true;
                        total_strict_diags += 1;
                    }
                }
            }
            rendered_pdfs[idx] = pdf;
        }

        if config.strict_warnings && has_warning_or_error {
            eprintln!(
                "error: aborting due to --strict-warnings ({total_strict_diags} warning/error diagnostic(s))"
            );
            return ExitCode::FAILURE;
        }
    }

    let batch_ms = batch_start.elapsed().as_secs_f64() * 1000.0;
    let mut total_bytes = 0usize;
    for (output, pdf) in config.outputs.iter().zip(rendered_pdfs.iter()) {
        if let Err(err) = fs::write(output, pdf) {
            eprintln!("error: failed to write {}: {err}", output.display());
            return ExitCode::FAILURE;
        }
        total_bytes += pdf.len();
    }

    eprintln!(
        "pagedom: rendered {} file(s) ({total_bytes} total bytes) in {:.2} ms (engine init: {init_ms:.2} ms, batch: {batch_ms:.2} ms)",
        config.outputs.len(),
        init_ms + batch_ms
    );

    if config.show_profile || config.flamegraph_path.is_some() || config.folded_path.is_some() {
        eprintln!(
            "pagedom: warning: --profile/--flamegraph/--folded output is unavailable in multi-file batch mode"
        );
    }

    ExitCode::SUCCESS
}

fn run_watch(engine: &pagedom::Engine, config: &CliConfig) -> ExitCode {
    let mut snapshot = collect_watch_snapshot(config);
    let initial_ok = match render_once(engine, config) {
        Ok((len, render_ms, profile)) => {
            eprintln!(
                "pagedom: [watch] wrote {} ({len} bytes) in {render_ms:.2} ms (watching {} files, interval {} ms)",
                config.primary_output().display(),
                snapshot.len(),
                config.interval_ms
            );
            if let Err(err) = write_profile_outputs(config, profile.as_ref()) {
                eprintln!("pagedom: [watch] error: {err}");
            }
            true
        }
        Err(err) => {
            eprintln!("pagedom: [watch] error: {err} (watching for changes)");
            false
        }
    };

    if config.once {
        return if initial_ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    let interval = Duration::from_millis(config.interval_ms);
    loop {
        thread::sleep(interval);
        let next = collect_watch_snapshot(config);
        let changed = changed_files(&snapshot, &next);
        if changed.is_empty() {
            continue;
        }
        let label = format_changed_label(&changed);
        snapshot = next;
        match render_once(engine, config) {
            Ok((len, render_ms, profile)) => {
                eprintln!(
                    "pagedom: [watch] rebuilt {} ({len} bytes) in {render_ms:.2} ms (changed: {label})",
                    config.primary_output().display()
                );
                if let Err(err) = write_profile_outputs(config, profile.as_ref()) {
                    eprintln!("pagedom: [watch] error: {err}");
                }
            }
            Err(err) => {
                eprintln!(
                    "pagedom: [watch] error: {err} (changed: {label}; keeping previous output)"
                );
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let config = match parse_args(&args) {
        Ok(ParseOutcome::Version) => {
            println!("pagedom {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(ParseOutcome::Help) => {
            print_usage();
            return ExitCode::SUCCESS;
        }
        Ok(ParseOutcome::Run(cfg)) => *cfg,
        Err(msg) => {
            eprintln!("error: {msg}");
            print_usage();
            return ExitCode::FAILURE;
        }
    };

    let init_start = Instant::now();
    let engine = pagedom::Engine::new();
    let init_ms = init_start.elapsed().as_secs_f64() * 1000.0;

    if config.watch {
        return run_watch(&engine, &config);
    }

    if config.inputs.len() > 1 {
        return run_batch(&engine, &config, init_ms);
    }

    let (html, options, overlays) = match load_render_inputs(&config) {
        Ok(loaded) => loaded,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut last_pdf = Vec::new();
    let mut last_profile: Option<pagedom::RenderProfile> = None;
    let mut last_diagnostics: Vec<pagedom::Diagnostic> = Vec::new();
    let mut render_times_ms = Vec::with_capacity(config.runs);

    for run_idx in 0..config.runs {
        let want_diag = config.show_diagnostics && run_idx + 1 == config.runs;
        match render_pdf_with_options(
            &engine,
            &html,
            &options,
            config.pages.as_deref(),
            &overlays,
            want_diag,
        ) {
            Ok(rendered) => {
                render_times_ms.push(rendered.elapsed_ms);
                last_pdf = rendered.bytes;
                last_profile = rendered.profile;
                if want_diag {
                    last_diagnostics = rendered.diagnostics;
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    if config.show_diagnostics {
        let mut has_warning_or_error = false;
        for diag in &last_diagnostics {
            eprintln!("{diag}");
            if matches!(
                diag.severity,
                pagedom::DiagnosticSeverity::Warning | pagedom::DiagnosticSeverity::Error
            ) {
                has_warning_or_error = true;
            }
        }
        if config.strict_warnings && has_warning_or_error {
            eprintln!(
                "error: aborting due to --strict-warnings ({} diagnostic(s))",
                last_diagnostics.len()
            );
            return ExitCode::FAILURE;
        }
    }

    if let Some(dir) = &config.out_dir
        && let Err(err) = fs::create_dir_all(dir)
    {
        eprintln!(
            "error: failed to create output directory {}: {err}",
            dir.display()
        );
        return ExitCode::FAILURE;
    }

    let output_path = config.primary_output();
    if let Err(err) = fs::write(output_path, &last_pdf) {
        eprintln!("error: failed to write {}: {err}", output_path.display());
        return ExitCode::FAILURE;
    }

    let total_cold_ms = init_ms + render_times_ms[0];
    if config.runs > 1 {
        let mut sorted = render_times_ms[1..].to_vec();
        sorted.sort_by(f64::total_cmp);
        let median_ms = sorted[sorted.len() / 2];
        let warm_count = sorted.len();
        let run_label = if warm_count == 1 {
            "1 warm run".to_owned()
        } else {
            format!("{warm_count} warm runs")
        };
        eprintln!(
            "pagedom: wrote {} ({} bytes) | init: {:.2} ms | cold: {:.2} ms | warm median ({run_label}): {:.2} ms",
            output_path.display(),
            last_pdf.len(),
            init_ms,
            render_times_ms[0],
            median_ms
        );
    } else {
        eprintln!(
            "pagedom: wrote {} ({} bytes) in {:.2} ms (engine init: {:.2} ms, render: {:.2} ms)",
            output_path.display(),
            last_pdf.len(),
            total_cold_ms,
            init_ms,
            render_times_ms[0]
        );
    }

    if let Err(err) = write_profile_outputs(&config, last_profile.as_ref()) {
        eprintln!("error: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn make_temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "pagedom_cli_test_{label}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parses_watch_subcommand_and_flags() {
        let parsed = parse_args(&args(&[
            "watch",
            "doc.html",
            "-o",
            "out.pdf",
            "--css",
            "a.css",
            "--css",
            "b.css",
            "--interval-ms",
            "150",
            "--once",
            "--pdf-ua",
        ]))
        .expect("parse watch subcommand");

        let ParseOutcome::Run(cfg) = parsed else {
            panic!("expected Run outcome");
        };
        assert!(cfg.watch);
        assert!(cfg.once);
        assert_eq!(cfg.interval_ms, 150);
        assert_eq!(cfg.primary_input(), Path::new("doc.html"));
        assert_eq!(cfg.primary_output(), Path::new("out.pdf"));
        assert_eq!(
            cfg.css_files,
            vec![PathBuf::from("a.css"), PathBuf::from("b.css")]
        );
        assert_eq!(cfg.pdf_standard, pagedom::PdfStandard::PdfUa1);
    }

    #[test]
    fn parses_watch_flag_and_default_output() {
        let parsed = parse_args(&args(&["report.html", "--watch"])).expect("parse --watch flag");
        let ParseOutcome::Run(cfg) = parsed else {
            panic!("expected Run outcome");
        };
        assert!(cfg.watch);
        assert!(!cfg.once);
        assert_eq!(cfg.interval_ms, DEFAULT_WATCH_INTERVAL_MS);
        assert_eq!(cfg.primary_output(), Path::new("report.pdf"));
    }

    #[test]
    fn rejects_invalid_interval_and_missing_input() {
        assert!(parse_args(&args(&["watch", "doc.html", "--interval-ms", "0"])).is_err());
        assert!(parse_args(&args(&["watch", "doc.html", "--interval-ms", "abc"])).is_err());
        assert!(parse_args(&args(&["watch"])).is_err());
        assert!(parse_args(&args(&["doc.html", "--css"])).is_err());
    }

    #[test]
    fn watch_help_and_version_outcomes() {
        assert_eq!(
            parse_args(&args(&["watch", "--help"])),
            Ok(ParseOutcome::Help)
        );
        assert_eq!(parse_args(&args(&["--version"])), Ok(ParseOutcome::Version));
        assert_eq!(parse_args(&args(&[])), Ok(ParseOutcome::Help));
    }

    #[test]
    fn detects_added_modified_and_removed_files() {
        let dir = make_temp_dir("detect");
        let html = dir.join("index.html");
        let css = dir.join("style.css");
        let out = dir.join("index.pdf");
        fs::write(&html, "<h1>v1</h1>").expect("write html");
        fs::write(&out, b"%PDF-1.7").expect("write out");

        let cfg = CliConfig {
            inputs: vec![html.clone()],
            outputs: vec![out.clone()],
            out_dir: None,
            css_files: vec![],
            watch: true,
            interval_ms: 50,
            once: true,
            show_profile: false,
            flamegraph_path: None,
            folded_path: None,
            runs: 1,
            pdf_standard: pagedom::PdfStandard::Standard,
            pages: None,
            xmp_metadata: false,
            meta_overrides: pagedom::PdfMetadata::default(),
            creation_date: None,
            attachments: vec![],
            watermark_html: None,
            background_html: None,
            show_diagnostics: false,
            strict_warnings: false,
        };

        let snap1 = collect_watch_snapshot(&cfg);
        assert!(snap1.contains_key(&html));
        assert!(!snap1.contains_key(&out), "output PDF must not be watched");

        // No change
        let snap1_again = collect_watch_snapshot(&cfg);
        assert_eq!(changed_files(&snap1, &snap1_again), Vec::<PathBuf>::new());

        // Add stylesheet
        fs::write(&css, "body { color: black; }").expect("write css");
        let snap2 = collect_watch_snapshot(&cfg);
        let diff_add = changed_files(&snap1, &snap2);
        assert_eq!(diff_add, vec![css.clone()]);
        assert_eq!(format_changed_label(&diff_add), "style.css");

        // Modify HTML with different length
        fs::write(&html, "<h1>version two!</h1>").expect("rewrite html");
        let snap3 = collect_watch_snapshot(&cfg);
        let diff_mod = changed_files(&snap2, &snap3);
        assert_eq!(diff_mod, vec![html.clone()]);

        // Remove CSS
        fs::remove_file(&css).expect("remove css");
        let snap4 = collect_watch_snapshot(&cfg);
        let diff_del = changed_files(&snap3, &snap4);
        assert_eq!(diff_del, vec![css]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_once_renders_pdf_and_extra_css() {
        let dir = make_temp_dir("once");
        let html = dir.join("doc.html");
        let css = dir.join("extra.css");
        let out = dir.join("doc.pdf");
        fs::write(&html, "<h1>Hello Watch</h1><p>Content</p>").expect("write html");
        fs::write(&css, "h1 { color: #0b57d0; }").expect("write css");

        let parsed = parse_args(&args(&[
            "watch",
            html.to_str().expect("utf8 path"),
            "-o",
            out.to_str().expect("utf8 path"),
            "--css",
            css.to_str().expect("utf8 path"),
            "--once",
        ]))
        .expect("parse args");
        let ParseOutcome::Run(cfg) = parsed else {
            panic!("expected Run outcome");
        };

        let engine = pagedom::Engine::new();
        assert_eq!(run_watch(&engine, &cfg), ExitCode::SUCCESS);
        let pdf = fs::read(&out).expect("read rendered pdf");
        assert!(pdf.starts_with(b"%PDF-1."));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn watch_once_missing_input_fails_gracefully_without_panicking() {
        let dir = make_temp_dir("missing");
        let html = dir.join("does_not_exist.html");
        let out = dir.join("out.pdf");

        let parsed = parse_args(&args(&[
            "watch",
            html.to_str().expect("utf8 path"),
            "-o",
            out.to_str().expect("utf8 path"),
            "--once",
        ]))
        .expect("parse args");
        let ParseOutcome::Run(cfg) = parsed else {
            panic!("expected Run outcome");
        };

        let engine = pagedom::Engine::new();
        assert_eq!(run_watch(&engine, &cfg), ExitCode::FAILURE);
        assert!(!out.exists(), "failed render must not create output pdf");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_new_enterprise_pdf_standard_flags() {
        let cases = [
            ("--pdf-a2a", pagedom::PdfStandard::PdfA2a),
            ("--pdf-a-2a", pagedom::PdfStandard::PdfA2a),
            ("--pdf-a2b", pagedom::PdfStandard::PdfA2b),
            ("--pdf-a3a", pagedom::PdfStandard::PdfA3a),
            ("--pdf-a-3a", pagedom::PdfStandard::PdfA3a),
            ("--pdf-a3b", pagedom::PdfStandard::PdfA3b),
            ("--pdf-a4", pagedom::PdfStandard::PdfA4),
            ("--pdf-a-4", pagedom::PdfStandard::PdfA4),
            ("--pdf-a4f", pagedom::PdfStandard::PdfA4f),
            ("--pdf-a-4f", pagedom::PdfStandard::PdfA4f),
            ("--pdf-a4e", pagedom::PdfStandard::PdfA4e),
            ("--pdf-a-4e", pagedom::PdfStandard::PdfA4e),
            ("--pdf-ua", pagedom::PdfStandard::PdfUa1),
            ("--tagged", pagedom::PdfStandard::Tagged),
        ];
        for (flag, expected) in cases {
            let ParseOutcome::Run(cfg) = parse_args(&args(&["doc.html", flag])).expect(flag) else {
                panic!("expected Run outcome for {flag}");
            };
            assert_eq!(cfg.pdf_standard, expected, "flag {flag}");
        }

        let ParseOutcome::Run(cfg) = parse_args(&args(&["doc.html", "--pdf-standard", "pdf/a-2a"]))
            .expect("parse --pdf-standard")
        else {
            panic!("expected Run outcome for --pdf-standard");
        };
        assert_eq!(cfg.pdf_standard, pagedom::PdfStandard::PdfA2a);

        assert!(parse_args(&args(&["doc.html", "--pdf-standard", "bogus"])).is_err());
        assert!(parse_args(&args(&["doc.html", "--pdf-standard"])).is_err());
    }

    #[test]
    fn parses_and_resolves_page_ranges() {
        let ranges = parse_page_spec("1-3, 5, 4-, -2").expect("valid spec");
        assert_eq!(
            resolve_page_indices(&ranges, 5).expect("resolve"),
            vec![0, 1, 2, 4, 3, 4, 0, 1]
        );

        let ParseOutcome::Run(cfg) =
            parse_args(&args(&["doc.html", "--pages", "2-3"])).expect("parse --pages")
        else {
            panic!("expected Run outcome for --pages");
        };
        assert_eq!(
            cfg.pages,
            Some(vec![PageRange {
                start: Some(2),
                end: Some(3),
            }])
        );

        // Out-of-range check
        assert!(resolve_page_indices(&parse_page_spec("1-4").expect("ok"), 3).is_err());
        assert!(resolve_page_indices(&parse_page_spec("5").expect("ok"), 3).is_err());

        // Invalid syntax checks
        for bad in ["", "   ", "0", "0-2", "3-1", "1,,2", "-", "1-2-3", "abc"] {
            assert!(parse_page_spec(bad).is_err(), "expected error for '{bad}'");
        }
        assert!(parse_args(&args(&["doc.html", "--pages"])).is_err());
    }

    #[test]
    fn renders_sliced_pages_via_document_api() {
        let html = r"<!doctype html><html><head><style>
            @page { size: 300pt 200pt; margin: 20pt; }
            .p { break-before: page; }
        </style></head><body>
            <div>Page 1</div>
            <div class='p'>Page 2</div>
            <div class='p'>Page 3</div>
        </body></html>";

        let engine = pagedom::Engine::new();
        let options = pagedom::RenderOptions::default();
        let ranges = parse_page_spec("2,3").expect("parse ranges");
        let empty_overlays = OverlayInputs::default();
        let sliced = render_pdf_with_options(
            &engine,
            html,
            &options,
            Some(&ranges),
            &empty_overlays,
            true,
        )
        .expect("slice render");
        assert!(sliced.bytes.starts_with(b"%PDF-1."));
        assert!(
            sliced.profile.is_none(),
            "sliced --pages render must not emit a zeroed RenderProfile"
        );
        assert!(
            !sliced.diagnostics.is_empty(),
            "single-pass diagnostics should populate when collect_diagnostics is true"
        );

        let full = render_pdf_with_options(&engine, html, &options, None, &empty_overlays, false)
            .expect("full render");
        assert!(full.bytes.starts_with(b"%PDF-1."));
        assert!(full.profile.is_some());
        assert_eq!(full.diagnostics.len(), 0);

        let overlays = OverlayInputs {
            background: Some(LoadedOverlay {
                html: "<html><body><div style='color:#ddd'>LETTERHEAD</div></body></html>"
                    .to_owned(),
                options: pagedom::RenderOptions::default(),
            }),
            watermark: Some(LoadedOverlay {
                html: "<html><body><div style='opacity:0.2'>DRAFT</div></body></html>".to_owned(),
                options: pagedom::RenderOptions::default(),
            }),
        };
        let stamped = render_pdf_with_options(&engine, html, &options, None, &overlays, false)
            .expect("overlay render");
        assert!(stamped.bytes.starts_with(b"%PDF-1."));
        assert!(stamped.profile.is_none());
        assert_ne!(stamped.bytes, full.bytes);
    }

    #[test]
    fn resolves_base_dir_for_bare_relative_and_absolute_paths() {
        assert_eq!(
            resolve_base_dir(Path::new("invoice.html")),
            Some(PathBuf::from("."))
        );
        assert_eq!(
            resolve_base_dir(Path::new("templates/invoice.html")),
            Some(PathBuf::from("templates"))
        );
        assert_eq!(
            resolve_base_dir(Path::new("/srv/docs/invoice.html")),
            Some(PathBuf::from("/srv/docs"))
        );
    }

    #[test]
    fn multi_file_batch_mode_parses_and_renders_to_out_dir() {
        let dir = make_temp_dir("batch");
        let out_dir = dir.join("pdfs");
        let doc1 = dir.join("alpha.html");
        let doc2 = dir.join("beta.html");
        fs::write(&doc1, "<h1>Alpha</h1><p>First batch doc.</p>").expect("write alpha");
        fs::write(&doc2, "<h1>Beta</h1><p>Second batch doc.</p>").expect("write beta");

        let parsed = parse_args(&args(&[
            doc1.to_str().expect("utf8"),
            doc2.to_str().expect("utf8"),
            "--out-dir",
            out_dir.to_str().expect("utf8"),
        ]))
        .expect("parse batch args");
        let ParseOutcome::Run(cfg) = parsed else {
            panic!("expected Run outcome");
        };
        assert_eq!(cfg.inputs, vec![doc1.clone(), doc2.clone()]);
        assert_eq!(
            cfg.outputs,
            vec![out_dir.join("alpha.pdf"), out_dir.join("beta.pdf")]
        );

        let engine = pagedom::Engine::new();
        assert_eq!(run_batch(&engine, &cfg, 0.0), ExitCode::SUCCESS);

        let pdf1 = fs::read(out_dir.join("alpha.pdf")).expect("read alpha.pdf");
        let pdf2 = fs::read(out_dir.join("beta.pdf")).expect("read beta.pdf");
        assert!(pdf1.starts_with(b"%PDF-1."));
        assert!(pdf2.starts_with(b"%PDF-1."));
        assert_ne!(pdf1, pdf2);

        // Reject invalid flag combinations in batch mode.
        assert!(parse_args(&args(&["a.html", "b.html", "-o", "out.pdf"])).is_err());
        assert!(parse_args(&args(&["a.html", "b.html", "--watch"])).is_err());
        assert!(parse_args(&args(&["a.html", "-o", "out.pdf", "--out-dir", "dir"])).is_err());
        assert!(
            parse_args(&args(&[
                "dir1/dup.html",
                "dir2/dup.html",
                "--out-dir",
                "out"
            ]))
            .is_err()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn step4_cli_flag_validation_and_separators() {
        for flag in [
            "--title",
            "--lang",
            "--author",
            "--description",
            "--creation-date",
            "--attach",
            "--attach-factur-x",
            "--flamegraph",
            "--folded",
            "--runs",
        ] {
            let err = parse_args(&args(&["in.html", flag])).expect_err("missing value must fail");
            assert!(err.contains("missing value"), "{flag}: {err}");
        }

        assert!(parse_args(&args(&["in.html", "--runs", "0"])).is_err());
        assert!(parse_args(&args(&["in.html", "--runs", "abc"])).is_err());

        // `-V` / `-h` as flag values must not trigger version/help.
        let ParseOutcome::Run(cfg) =
            parse_args(&args(&["in.html", "--title", "-V", "--author", "-h"]))
                .expect("values starting with - should parse")
        else {
            panic!("expected Run");
        };
        assert_eq!(cfg.meta_overrides.title.as_deref(), Some("-V"));
        assert_eq!(cfg.meta_overrides.authors, vec!["-h".to_owned()]);

        // `--` end-of-options separator accepts filenames beginning with `-`.
        let ParseOutcome::Run(cfg) =
            parse_args(&args(&["--", "-weird.html"])).expect("positional after --")
        else {
            panic!("expected Run");
        };
        assert_eq!(cfg.inputs, vec![PathBuf::from("-weird.html")]);

        // Watch snapshot excludes flamegraph output path.
        let dir = make_temp_dir("watch_fg");
        let html = dir.join("doc.html");
        let fg = dir.join("profile.svg");
        fs::write(&html, "<p>Hi</p>").expect("write html");
        fs::write(&fg, "<svg/>").expect("write svg");
        let ParseOutcome::Run(wcfg) = parse_args(&args(&[
            "watch",
            html.to_str().expect("utf8"),
            "--flamegraph",
            fg.to_str().expect("utf8"),
            "--once",
        ]))
        .expect("parse watch") else {
            panic!("expected Run");
        };
        let snap = collect_watch_snapshot(&wcfg);
        assert!(
            !snap.contains_key(&fg),
            "flamegraph must be excluded from watch scan"
        );

        // Differently spelled paths to the same output are excluded too.
        let dotted = dir.join(".").join("profile.svg");
        let via_parent = dir.join("sub").join("..").join("profile.svg");
        fs::create_dir_all(dir.join("sub")).expect("create sub dir");
        for spelling in [&dotted, &via_parent] {
            let mut snap = WatchSnapshot::new();
            scan_watch_dir(&dir, &[spelling.as_path()], 0, &mut snap);
            assert!(
                !snap.contains_key(&fg),
                "{} not excluded",
                spelling.display()
            );
            assert!(snap.contains_key(&html));
        }
        // `scan_watch_dir(".")` yields `./profile.svg` for `--flamegraph profile.svg`; neither
        // exists here, so this must match without touching the filesystem.
        assert!(is_same_file(
            Path::new("profile.svg"),
            Path::new("./profile.svg")
        ));
        assert!(!is_same_file(
            Path::new("profile.svg"),
            Path::new("./sub/profile.svg")
        ));
        let _ = fs::remove_dir_all(&dir);

        // `--diagnostics` works alongside `--profile`.
        let engine = pagedom::Engine::new();
        let res = render_pdf_with_options(
            &engine,
            "<img src='missing.png'><p>Hi</p>",
            &pagedom::RenderOptions::default(),
            None,
            &OverlayInputs::default(),
            true,
        )
        .expect("render with diag + profile");
        assert!(res.profile.is_some());
        assert_ne!(res.diagnostics.len(), 0);
    }
}
