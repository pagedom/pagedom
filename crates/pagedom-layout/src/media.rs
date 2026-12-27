//! Replaced media elements (`<img>` PNG/JPEG/WebP/SVG and inline `<svg>`).
//!
//! Handles data URI decoding (`data:image/png;base64,...`, `data:image/jpeg;base64,...`,
//! `data:image/webp;base64,...`, `data:image/svg+xml,...`), opt-in local filesystem resolution
//! via `base_dir`, intrinsic dimension extraction via `imagesize` / SVG attributes, CSS replaced
//! sizing with aspect ratio preservation, and `object-fit` placement.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use pagedom_css::{
    BackgroundImage, BackgroundPosition, BoxSizing, ComputedStyle, ObjectFit, Pt, SizeValue,
    StyleTree,
};
use pagedom_dom::{Document, NodeId};

use crate::accessibility::DomTagMap;
use crate::diagnostics::{Diagnostic, DiagnosticCode, DiagnosticSeverity, is_remote_url};
use crate::resources::{AssetContext, ImageCacheLookup, ResourceKind};
use crate::{FragmentTag, Rect, ResolvedBackgroundLayer, StructNodeId};

/// Defensive maximum size for a single raster/SVG image asset (64 MiB).
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// HTML/CSS default intrinsic size for replaced elements with no intrinsic dimensions (`300px × 150px`).
const DEFAULT_REPLACED_WIDTH: Pt = Pt::from_px(300.0);
const DEFAULT_REPLACED_HEIGHT: Pt = Pt::from_px(150.0);

/// Encoded image payload carried from layout through paint to the PDF backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSource {
    /// Raw PNG file bytes.
    Png(Arc<Vec<u8>>),
    /// Raw JPEG file bytes.
    Jpeg(Arc<Vec<u8>>),
    /// Raw WebP file bytes (VP8 / VP8L / VP8X).
    Webp(Arc<Vec<u8>>),
    /// Standalone UTF-8 SVG XML document bytes.
    Svg(Arc<Vec<u8>>),
}

/// A resolved replaced layout box (`<img>` or inline `<svg>`).
#[derive(Debug, Clone)]
pub(crate) struct ReplacedNode {
    pub id: Option<String>,
    pub link_href: Option<String>,
    pub link_struct_node: Option<StructNodeId>,
    pub tag: FragmentTag,
    pub style: Arc<ComputedStyle>,
    pub background_layers: Vec<ResolvedBackgroundLayer>,
    pub source: ImageSource,
    pub natural_width: Pt,
    pub natural_height: Pt,
    pub attr_width: Option<Pt>,
    pub attr_height: Option<Pt>,
}

/// Builds a [`ReplacedNode`] from an `<img>` element, returning `None` if `src` is missing,
/// unsupported, or fails to decode.
pub(crate) fn build_img_node(
    doc: &Document,
    style_tree: &StyleTree,
    img_id: NodeId,
    assets: AssetContext<'_>,
    active_href: Option<&str>,
    tag_map: &DomTagMap,
) -> Option<ReplacedNode> {
    let el = doc.element(img_id)?;
    let src = el.attr("src")?.trim();
    if src.is_empty() {
        return None;
    }

    let (source, natural_width, natural_height) = load_image_src(src, assets)?;
    let attr_width = el.attr("width").and_then(parse_html_dimension_pt);
    let attr_height = el.attr("height").and_then(parse_html_dimension_pt);

    let style = style_tree.get_arc(img_id);
    let background_layers = resolve_background_layers(&style, assets);

    Some(ReplacedNode {
        id: el.id().map(ToString::to_string),
        link_href: active_href.map(ToString::to_string),
        link_struct_node: tag_map.link_node_for(img_id),
        tag: tag_map.tag_for(img_id),
        style,
        background_layers,
        source,
        natural_width,
        natural_height,
        attr_width,
        attr_height,
    })
}

/// Builds a [`ReplacedNode`] from an inline `<svg>` element, propagating computed CSS
/// `color` (`currentColor`), `font-family`, `font-size`, `var(--*)` custom properties,
/// stylesheet SVG `fill`/`stroke`/`stroke-width`/`fill-opacity`/`stroke-opacity`, and
/// resolving external/virtual `<image href="...">` assets through `assets`.
pub(crate) fn build_svg_node(
    doc: &Document,
    style_tree: &StyleTree,
    svg_id: NodeId,
    assets: AssetContext<'_>,
    active_href: Option<&str>,
    tag_map: &DomTagMap,
) -> Option<ReplacedNode> {
    let el = doc.element(svg_id)?;
    let style = style_tree.get_arc(svg_id);
    let xml = serialize_styled_svg(doc, style_tree, svg_id, assets);

    let attr_width = el.attr("width").and_then(parse_svg_length_pt);
    let attr_height = el.attr("height").and_then(parse_svg_length_pt);
    let viewbox = el.attr("viewBox").and_then(parse_viewbox_pt);

    let (natural_width, natural_height) = match (attr_width, attr_height, viewbox) {
        (Some(w), Some(h), _) => (w, h),
        (Some(w), None, Some((vw, vh))) if vw.raw() > 0.0 => {
            (w, Pt(w.raw() * (vh.raw() / vw.raw())))
        }
        (None, Some(h), Some((vw, vh))) if vh.raw() > 0.0 => {
            (Pt(h.raw() * (vw.raw() / vh.raw())), h)
        }
        (None, None, Some((vw, vh))) => (vw, vh),
        (Some(w), None, _) => (w, DEFAULT_REPLACED_HEIGHT),
        (None, Some(h), _) => (DEFAULT_REPLACED_WIDTH, h),
        (None, None, None) => (DEFAULT_REPLACED_WIDTH, DEFAULT_REPLACED_HEIGHT),
    };

    let background_layers = resolve_background_layers(&style, assets);

    Some(ReplacedNode {
        id: el.id().map(ToString::to_string),
        link_href: active_href.map(ToString::to_string),
        link_struct_node: tag_map.link_node_for(svg_id),
        tag: tag_map.tag_for(svg_id),
        style,
        background_layers,
        source: ImageSource::Svg(Arc::new(xml.into_bytes())),
        natural_width: Pt(natural_width.raw().max(1.0)),
        natural_height: Pt(natural_height.raw().max(1.0)),
        attr_width,
        attr_height,
    })
}

fn format_svg_hex_color(c: pagedom_css::Color) -> String {
    format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b)
}

fn format_svg_paint(paint: &pagedom_css::SvgPaint) -> (String, Option<f32>) {
    match paint {
        pagedom_css::SvgPaint::None => (String::from("none"), None),
        pagedom_css::SvgPaint::CurrentColor => (String::from("currentColor"), None),
        pagedom_css::SvgPaint::Url(u) => (format!("url({u})"), None),
        pagedom_css::SvgPaint::Color(c) => {
            let alpha = (c.a < 255).then_some(f32::from(c.a) / 255.0);
            (format_svg_hex_color(*c), alpha)
        }
    }
}

fn encode_image_source_as_data_uri(source: &ImageSource) -> String {
    let (mime, bytes): (&str, &[u8]) = match source {
        ImageSource::Png(b) => ("image/png", b.as_slice()),
        ImageSource::Jpeg(b) => ("image/jpeg", b.as_slice()),
        ImageSource::Webp(b) => ("image/webp", b.as_slice()),
        ImageSource::Svg(b) => ("image/svg+xml", b.as_slice()),
    };
    let encoded = STANDARD.encode(bytes);
    format!("data:{mime};base64,{encoded}")
}

fn svg_subtree_uses_xlink(doc: &Document, root_id: NodeId) -> bool {
    doc.descendants(root_id).any(|nid| {
        doc.element(nid).is_some_and(|el| {
            el.attrs
                .iter()
                .any(|a| a.name.to_ascii_lowercase().starts_with("xlink:"))
        })
    })
}

/// Serializes an inline `<svg>` DOM subtree into standalone XML with CSS `color` (`currentColor`),
/// `font-family`, `font-size`, `var(--*)`, stylesheet `fill`/`stroke` properties, and safe
/// offline `<image href="...">` resolution applied.
fn serialize_styled_svg(
    doc: &Document,
    style_tree: &StyleTree,
    svg_id: NodeId,
    assets: AssetContext<'_>,
) -> String {
    let needs_xlink = svg_subtree_uses_xlink(doc, svg_id);
    let mut out = String::new();
    write_styled_svg_node(doc, style_tree, svg_id, true, needs_xlink, assets, &mut out);
    out
}

#[allow(clippy::too_many_lines)]
fn write_styled_svg_node(
    doc: &Document,
    style_tree: &StyleTree,
    node_id: NodeId,
    is_svg_root: bool,
    needs_xlink: bool,
    assets: AssetContext<'_>,
    out: &mut String,
) {
    use std::fmt::Write as _;

    match &doc.get(node_id).data {
        pagedom_dom::NodeData::Element(el) => {
            let node_style = style_tree.get(node_id);
            let is_svg_image = el.tag.eq_ignore_ascii_case("image");
            let is_style_tag = el.tag.eq_ignore_ascii_case("style");

            out.push('<');
            out.push_str(&el.tag);

            let mut has_xmlns = false;
            let mut has_xmlns_xlink = false;
            let mut has_font_family = false;
            let mut has_font_size = false;
            let mut has_color = false;
            let mut existing_inline_style: Option<String> = None;

            for attr in &el.attrs {
                let lower = attr.name.to_ascii_lowercase();
                if lower == "xmlns" {
                    has_xmlns = true;
                } else if lower == "xmlns:xlink" {
                    has_xmlns_xlink = true;
                } else if lower == "font-family" {
                    has_font_family = true;
                } else if lower == "font-size" {
                    has_font_size = true;
                } else if lower == "color" {
                    has_color = true;
                }

                let expanded = style_tree.substitute_vars_for(node_id, &attr.value);

                // Merge inline `style="..."` with any CSS-cascaded SVG declarations below.
                if lower == "style" {
                    existing_inline_style = Some(expanded);
                    continue;
                }

                // Resolve `<image href="...">` / `<image xlink:href="...">` through AssetContext.
                if is_svg_image && (lower == "href" || lower == "xlink:href") {
                    let trimmed = expanded.trim();
                    let resolved_href = if trimmed.starts_with("data:") || trimmed.starts_with('#')
                    {
                        Some(expanded)
                    } else if trimmed.is_empty() {
                        None
                    } else {
                        load_image_src(trimmed, assets)
                            .map(|(src, _, _)| encode_image_source_as_data_uri(&src))
                    };
                    if let Some(href_val) = resolved_href {
                        out.push(' ');
                        out.push_str(&attr.name);
                        out.push_str("=\"");
                        push_svg_xml_attr_escaped(&href_val, out);
                        out.push('"');
                    }
                    continue;
                }

                out.push(' ');
                out.push_str(&attr.name);
                out.push_str("=\"");
                push_svg_xml_attr_escaped(&expanded, out);
                out.push('"');
            }

            if is_svg_root && !has_xmlns {
                out.push_str(" xmlns=\"http://www.w3.org/2000/svg\"");
            }
            if is_svg_root && needs_xlink && !has_xmlns_xlink {
                out.push_str(" xmlns:xlink=\"http://www.w3.org/1999/xlink\"");
            }
            if is_svg_root && !has_font_family {
                let family = node_style.font_family.join(", ");
                if !family.is_empty() {
                    out.push_str(" font-family=\"");
                    push_svg_xml_attr_escaped(&family, out);
                    out.push('"');
                }
            }
            if is_svg_root && !has_font_size && node_style.font_size.raw() > 0.0 {
                let _ = write!(out, " font-size=\"{}pt\"", node_style.font_size.raw());
            }
            if is_svg_root && !has_color {
                let hex = format_svg_hex_color(node_style.color);
                let _ = write!(out, " color=\"{hex}\"");
            }

            // Build CSS-cascaded SVG style overrides (which take precedence over XML presentation
            // attributes in SVG/CSS Cascade, while inline `style="..."` takes precedence over rules).
            let mut css_style_prefix = String::new();
            let direct = node_style.svg_direct_props;
            if direct & pagedom_css::SVG_PROP_COLOR != 0 {
                let _ = write!(
                    css_style_prefix,
                    "color:{};",
                    format_svg_hex_color(node_style.color)
                );
            }
            if !is_svg_root && direct & pagedom_css::SVG_PROP_FONT_SIZE != 0 {
                let _ = write!(
                    css_style_prefix,
                    "font-size:{}pt;",
                    node_style.font_size.raw()
                );
            }
            if direct & pagedom_css::SVG_PROP_FILL != 0
                && let Some(paint) = node_style.svg_fill()
            {
                let (val, alpha) = format_svg_paint(paint);
                let _ = write!(css_style_prefix, "fill:{val};");
                if let Some(a) = alpha
                    && direct & pagedom_css::SVG_PROP_FILL_OPACITY == 0
                {
                    let _ = write!(css_style_prefix, "fill-opacity:{a:.4};");
                }
            }
            if direct & pagedom_css::SVG_PROP_STROKE != 0
                && let Some(paint) = node_style.svg_stroke()
            {
                let (val, alpha) = format_svg_paint(paint);
                let _ = write!(css_style_prefix, "stroke:{val};");
                if let Some(a) = alpha
                    && direct & pagedom_css::SVG_PROP_STROKE_OPACITY == 0
                {
                    let _ = write!(css_style_prefix, "stroke-opacity:{a:.4};");
                }
            }
            if direct & pagedom_css::SVG_PROP_STROKE_WIDTH != 0
                && let Some(sw) = node_style.svg_stroke_width()
            {
                let px = sw.raw() * (96.0 / 72.0);
                let _ = write!(css_style_prefix, "stroke-width:{px:.4}px;");
            }
            if direct & pagedom_css::SVG_PROP_FILL_OPACITY != 0
                && let Some(op) = node_style.svg_fill_opacity()
            {
                let _ = write!(css_style_prefix, "fill-opacity:{op:.4};");
            }
            if direct & pagedom_css::SVG_PROP_STROKE_OPACITY != 0
                && let Some(op) = node_style.svg_stroke_opacity()
            {
                let _ = write!(css_style_prefix, "stroke-opacity:{op:.4};");
            }

            if !css_style_prefix.is_empty() || existing_inline_style.is_some() {
                out.push_str(" style=\"");
                if let Some(inline_s) = existing_inline_style {
                    let trimmed = inline_s.trim();
                    push_svg_xml_attr_escaped(trimmed, out);
                    if !trimmed.is_empty()
                        && !trimmed.ends_with(';')
                        && !css_style_prefix.is_empty()
                    {
                        out.push(';');
                    }
                }
                if !css_style_prefix.is_empty() {
                    push_svg_xml_attr_escaped(&css_style_prefix, out);
                }
                out.push('"');
            }

            if doc.get(node_id).first_child.is_none() {
                out.push_str("/>");
            } else {
                out.push('>');
                for child_id in doc.children(node_id) {
                    if is_style_tag
                        && let pagedom_dom::NodeData::Text(text) = &doc.get(child_id).data
                    {
                        let expanded = style_tree.substitute_vars_for(node_id, text);
                        push_svg_xml_text_escaped(&expanded, out);
                        continue;
                    }
                    write_styled_svg_node(doc, style_tree, child_id, false, false, assets, out);
                }
                out.push_str("</");
                out.push_str(&el.tag);
                out.push('>');
            }
        }
        pagedom_dom::NodeData::Text(text) => {
            push_svg_xml_text_escaped(text, out);
        }
        _ => {}
    }
}

fn push_svg_xml_text_escaped(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn push_svg_xml_attr_escaped(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}

/// Resolves a `style`'s `background-image` layers (gradients + `url(...)` images) into
/// paint-ready [`ResolvedBackgroundLayer`]s.
#[must_use]
pub(crate) fn resolve_background_layers(
    style: &ComputedStyle,
    assets: AssetContext<'_>,
) -> Vec<ResolvedBackgroundLayer> {
    let images = style.background_images();
    if images.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(images.len());
    for img in images {
        match img {
            BackgroundImage::None => {}
            BackgroundImage::Url(url) => {
                if let Some((source, natural_width, natural_height)) =
                    load_image_src(url.trim(), assets)
                {
                    out.push(ResolvedBackgroundLayer::Image {
                        source,
                        natural_width,
                        natural_height,
                        size: style.background_size(),
                        position: style.background_position(),
                        repeat: style.background_repeat(),
                    });
                }
            }
            BackgroundImage::LinearGradient {
                direction,
                stops,
                repeating,
            } => {
                out.push(ResolvedBackgroundLayer::LinearGradient {
                    direction: *direction,
                    stops: stops.clone(),
                    repeating: *repeating,
                });
            }
            BackgroundImage::RadialGradient {
                shape,
                size,
                position,
                stops,
                repeating,
            } => {
                out.push(ResolvedBackgroundLayer::RadialGradient {
                    shape: *shape,
                    size: *size,
                    position: *position,
                    stops: stops.clone(),
                    repeating: *repeating,
                });
            }
            BackgroundImage::ConicGradient {
                from_angle,
                position,
                stops,
                repeating,
            } => {
                out.push(ResolvedBackgroundLayer::ConicGradient {
                    from_angle: *from_angle,
                    position: *position,
                    stops: stops.clone(),
                    repeating: *repeating,
                });
            }
        }
    }
    out
}

#[allow(clippy::too_many_lines)]
pub(crate) fn load_image_src(src: &str, assets: AssetContext<'_>) -> Option<(ImageSource, Pt, Pt)> {
    let trimmed_src = src.trim();
    if trimmed_src.is_empty() {
        return None;
    }

    if let Some(cache) = assets.image_cache
        && let ImageCacheLookup::Hit(cached) = cache.get(trimmed_src)
    {
        return cached;
    }

    let result = load_image_src_uncached(trimmed_src, assets);

    if let Some(cache) = assets.image_cache {
        cache.insert(trimmed_src.to_owned(), result.clone());
    }
    result
}

#[allow(clippy::too_many_lines)]
fn load_image_src_uncached(
    trimmed_src: &str,
    assets: AssetContext<'_>,
) -> Option<(ImageSource, Pt, Pt)> {
    if let Some(rest) = trimmed_src.strip_prefix("data:").or_else(|| {
        trimmed_src
            .get(..5)
            .filter(|p| p.eq_ignore_ascii_case("data:"))
            .map(|_| &trimmed_src[5..])
    }) {
        let decoded = decode_data_uri(rest);
        if decoded.is_none() {
            assets.record_diagnostic(Diagnostic::new(
                DiagnosticSeverity::Error,
                DiagnosticCode::InvalidImage,
                "failed to decode data: URI image",
                Some(truncated_target(trimmed_src)),
                None,
            ));
        }
        return decoded;
    }

    if let Some(bytes) = assets.load_virtual(ResourceKind::Image, trimmed_src, MAX_IMAGE_BYTES) {
        let stripped = trimmed_src.split(['?', '#']).next().unwrap_or(trimmed_src);
        let hint_svg = stripped
            .rsplit('.')
            .next()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));
        let decoded = classify_and_measure_image(bytes, hint_svg);
        if decoded.is_none() {
            assets.record_diagnostic(Diagnostic::new(
                DiagnosticSeverity::Error,
                DiagnosticCode::InvalidImage,
                format!("failed to decode image resource: {trimmed_src}"),
                Some(trimmed_src.to_owned()),
                None,
            ));
        }
        return decoded;
    }

    // Disallow implicit remote network fetches in offline deterministic rendering.
    if is_remote_url(trimmed_src) {
        assets.record_diagnostic(Diagnostic::new(
            DiagnosticSeverity::Warning,
            DiagnosticCode::BlockedRemoteResource,
            format!("blocked remote image resource in offline mode: {trimmed_src}"),
            Some(trimmed_src.to_owned()),
            None,
        ));
        return None;
    }

    let Some(base) = assets.base_dir else {
        assets.record_diagnostic(Diagnostic::new(
            DiagnosticSeverity::Warning,
            DiagnosticCode::MissingResource,
            format!("could not resolve image resource: {trimmed_src}"),
            Some(trimmed_src.to_owned()),
            None,
        ));
        return None;
    };
    let rel = trimmed_src.strip_prefix("file://").unwrap_or(trimmed_src);
    let candidate = if Path::new(rel).is_absolute() {
        Path::new(rel).to_path_buf()
    } else {
        base.join(rel)
    };

    let Ok(metadata) = fs::metadata(&candidate) else {
        assets.record_diagnostic(Diagnostic::new(
            DiagnosticSeverity::Warning,
            DiagnosticCode::MissingResource,
            format!("could not resolve image resource: {trimmed_src}"),
            Some(trimmed_src.to_owned()),
            None,
        ));
        return None;
    };
    if !metadata.is_file()
        || usize::try_from(metadata.len()).unwrap_or(usize::MAX) > MAX_IMAGE_BYTES
    {
        assets.record_diagnostic(Diagnostic::new(
            DiagnosticSeverity::Warning,
            DiagnosticCode::MissingResource,
            format!("image resource is unavailable or exceeds size limit: {trimmed_src}"),
            Some(trimmed_src.to_owned()),
            None,
        ));
        return None;
    }
    let Ok(bytes) = fs::read(&candidate) else {
        assets.record_diagnostic(Diagnostic::new(
            DiagnosticSeverity::Warning,
            DiagnosticCode::MissingResource,
            format!("failed to read image resource: {trimmed_src}"),
            Some(trimmed_src.to_owned()),
            None,
        ));
        return None;
    };
    let ext_svg = candidate
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));
    let decoded = classify_and_measure_image(bytes, ext_svg);
    if decoded.is_none() {
        assets.record_diagnostic(Diagnostic::new(
            DiagnosticSeverity::Error,
            DiagnosticCode::InvalidImage,
            format!("failed to decode image resource: {trimmed_src}"),
            Some(trimmed_src.to_owned()),
            None,
        ));
    }
    decoded
}

fn truncated_target(url: &str) -> String {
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

fn decode_data_uri(rest: &str) -> Option<(ImageSource, Pt, Pt)> {
    let (meta, payload) = rest.split_once(',')?;
    let meta_lower = meta.to_ascii_lowercase();
    let is_base64 = meta_lower.split(';').any(|part| part.trim() == "base64");
    let mime = meta_lower.split(';').next().unwrap_or("").trim();

    let bytes = if is_base64 {
        let compact: String = payload
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if compact.len() > MAX_IMAGE_BYTES * 2 {
            return None;
        }
        STANDARD
            .decode(compact.as_bytes())
            .or_else(|_| STANDARD_NO_PAD.decode(compact.as_bytes()))
            .ok()?
    } else {
        percent_decode(payload)
    };

    if bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }

    let hint_svg = mime == "image/svg+xml";
    classify_and_measure_image(bytes, hint_svg)
}

fn classify_and_measure_image(bytes: Vec<u8>, hint_svg: bool) -> Option<(ImageSource, Pt, Pt)> {
    // PNG magic signature
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let size = imagesize::blob_size(&bytes).ok()?;
        let w = Pt::from_px((size.width as f32).max(1.0));
        let h = Pt::from_px((size.height as f32).max(1.0));
        return Some((ImageSource::Png(Arc::new(bytes)), w, h));
    }

    // JPEG magic signature
    if bytes.starts_with(b"\xFF\xD8\xFF") {
        let size = imagesize::blob_size(&bytes).ok()?;
        let w = Pt::from_px((size.width as f32).max(1.0));
        let h = Pt::from_px((size.height as f32).max(1.0));
        return Some((ImageSource::Jpeg(Arc::new(bytes)), w, h));
    }

    // WebP magic signature (`RIFF....WEBP`)
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let size = imagesize::blob_size(&bytes).ok()?;
        let w = Pt::from_px((size.width as f32).max(1.0));
        let h = Pt::from_px((size.height as f32).max(1.0));
        return Some((ImageSource::Webp(Arc::new(bytes)), w, h));
    }

    // SVG text detection
    let trimmed = std::str::from_utf8(&bytes).ok()?.trim_start();
    if hint_svg
        || trimmed.starts_with("<svg")
        || (trimmed.starts_with("<?xml") && trimmed.contains("<svg"))
    {
        let (w, h) = extract_svg_root_dimensions(trimmed);
        return Some((ImageSource::Svg(Arc::new(bytes)), w, h));
    }

    None
}

fn extract_svg_root_dimensions(svg_text: &str) -> (Pt, Pt) {
    let Some(svg_start) = svg_text.find("<svg") else {
        return (DEFAULT_REPLACED_WIDTH, DEFAULT_REPLACED_HEIGHT);
    };
    let tail = &svg_text[svg_start..];
    let Some(tag_end) = tail.find('>') else {
        return (DEFAULT_REPLACED_WIDTH, DEFAULT_REPLACED_HEIGHT);
    };
    let open_tag = &tail[..tag_end];

    let attr_w = extract_xml_attr(open_tag, "width").and_then(parse_svg_length_pt);
    let attr_h = extract_xml_attr(open_tag, "height").and_then(parse_svg_length_pt);
    let viewbox = extract_xml_attr(open_tag, "viewBox").and_then(parse_viewbox_pt);

    match (attr_w, attr_h, viewbox) {
        (Some(w), Some(h), _) => (w, h),
        (Some(w), None, Some((vw, vh))) if vw.raw() > 0.0 => {
            (w, Pt(w.raw() * (vh.raw() / vw.raw())))
        }
        (None, Some(h), Some((vw, vh))) if vh.raw() > 0.0 => {
            (Pt(h.raw() * (vw.raw() / vh.raw())), h)
        }
        (None, None, Some((vw, vh))) => (vw, vh),
        (Some(w), None, _) => (w, DEFAULT_REPLACED_HEIGHT),
        (None, Some(h), _) => (DEFAULT_REPLACED_WIDTH, h),
        (None, None, None) => (DEFAULT_REPLACED_WIDTH, DEFAULT_REPLACED_HEIGHT),
    }
}

fn extract_xml_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let key = &tag[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            i += 1;
            continue;
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let quote = bytes[i];
        if quote != b'"' && quote != b'\'' {
            continue;
        }
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        let val = &tag[val_start..i];
        if i < bytes.len() {
            i += 1;
        }
        if key.eq_ignore_ascii_case(name) {
            return Some(val);
        }
    }
    None
}

fn parse_html_dimension_pt(raw: &str) -> Option<Pt> {
    let s = raw.trim();
    if s.is_empty() || s.ends_with('%') {
        return None;
    }
    parse_svg_length_pt(s)
}

fn parse_svg_length_pt(raw: &str) -> Option<Pt> {
    let s = raw.trim();
    if s.is_empty() || s.ends_with('%') {
        return None;
    }
    let val = if let Some(num) = s.strip_suffix("pt").or_else(|| s.strip_suffix("PT")) {
        num.trim().parse::<f32>().ok().map(Pt)
    } else if let Some(num) = s.strip_suffix("px").or_else(|| s.strip_suffix("PX")) {
        num.trim().parse::<f32>().ok().map(Pt::from_px)
    } else if let Some(num) = s.strip_suffix("mm").or_else(|| s.strip_suffix("MM")) {
        num.trim().parse::<f32>().ok().map(Pt::from_mm)
    } else if let Some(num) = s.strip_suffix("cm").or_else(|| s.strip_suffix("CM")) {
        num.trim().parse::<f32>().ok().map(Pt::from_cm)
    } else if let Some(num) = s.strip_suffix("in").or_else(|| s.strip_suffix("IN")) {
        num.trim().parse::<f32>().ok().map(Pt::from_in)
    } else {
        s.parse::<f32>().ok().map(Pt::from_px)
    }?;

    if val.raw().is_finite() && val.raw() > 0.0 {
        Some(val)
    } else {
        None
    }
}

fn parse_viewbox_pt(raw: &str) -> Option<(Pt, Pt)> {
    let nums: Vec<f32> = raw
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<f32>().ok())
        .collect();
    if nums.len() == 4 && nums[2] > 0.0 && nums[3] > 0.0 {
        Some((Pt::from_px(nums[2]), Pt::from_px(nums[3])))
    } else {
        None
    }
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Resolves the final content-box `(width, height)` of a replaced element within `container_width`,
/// preserving intrinsic aspect ratio and honoring CSS `width`/`height`/`min-*`/`max-*`/`aspect-ratio`.
#[must_use]
pub(crate) fn resolve_replaced_content_size(
    node: &ReplacedNode,
    container_width: Pt,
    container_height: Option<Pt>,
) -> (Pt, Pt) {
    resolve_replaced_content_size_with_override(node, container_width, container_height, None)
}

#[must_use]
#[allow(clippy::too_many_lines)]
pub(crate) fn resolve_replaced_content_size_with_override(
    node: &ReplacedNode,
    container_width: Pt,
    container_height: Option<Pt>,
    override_box: Option<crate::block::BoxOverride>,
) -> (Pt, Pt) {
    let style = &node.style;
    let bw = style.borders.widths();
    let h_chrome = bw.horizontal().raw() + style.padding.horizontal().raw();
    let v_chrome = bw.vertical().raw() + style.padding.vertical().raw();
    let eff_box_sizing = override_box
        .and_then(|o| o.box_sizing)
        .unwrap_or(style.box_sizing);

    let adjust_w = |raw: f32| match eff_box_sizing {
        BoxSizing::BorderBox => (raw - h_chrome).max(0.0),
        BoxSizing::ContentBox => raw.max(0.0),
    };
    let adjust_h = |raw: f32| match eff_box_sizing {
        BoxSizing::BorderBox => (raw - v_chrome).max(0.0),
        BoxSizing::ContentBox => raw.max(0.0),
    };

    let css_w = override_box
        .and_then(|o| o.width)
        .map(|v| adjust_w(v.raw()))
        .or_else(|| {
            style
                .width
                .resolve(container_width)
                .map(|v| adjust_w(v.raw()))
        });
    let css_h = if let Some(h) = override_box.and_then(|o| o.height) {
        Some(adjust_h(h.raw()))
    } else {
        match &style.height {
            SizeValue::Auto
            | SizeValue::MinContent
            | SizeValue::MaxContent
            | SizeValue::FitContent => None,
            SizeValue::Length(pt) => Some(adjust_h(pt.raw())),
            SizeValue::Percent(pct) => {
                container_height.map(|ch| adjust_h((pct / 100.0) * ch.raw()))
            }
            SizeValue::Calc(expr) => {
                if expr.is_percent_free() {
                    Some(adjust_h(expr.evaluate(Pt::ZERO).raw()))
                } else {
                    container_height.map(|ch| adjust_h(expr.evaluate(ch).raw()))
                }
            }
        }
    };

    let spec_w = css_w.or_else(|| node.attr_width.map(Pt::raw));
    let spec_h = css_h.or_else(|| node.attr_height.map(Pt::raw));

    let ratio = style.aspect_ratio().unwrap_or_else(|| {
        if node.natural_height.raw() > 0.0 {
            node.natural_width.raw() / node.natural_height.raw()
        } else {
            2.0
        }
    });

    let (mut w, mut h) = match (spec_w, spec_h) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (
            w,
            if ratio > 0.0 {
                w / ratio
            } else {
                node.natural_height.raw()
            },
        ),
        (None, Some(h)) => (
            if ratio > 0.0 {
                h * ratio
            } else {
                node.natural_width.raw()
            },
            h,
        ),
        (None, None) => (node.natural_width.raw(), node.natural_height.raw()),
    };

    // Apply `max-width` / `min-width` proportionally when height is auto.
    if let Some(max_w) = style
        .max_width()
        .resolve(container_width)
        .map(|v| adjust_w(v.raw()))
        && w > max_w
    {
        let scale = if w > 0.0 { max_w / w } else { 1.0 };
        w = max_w;
        if spec_h.is_none() {
            h *= scale;
        }
    }
    if let Some(min_w) = style
        .min_width()
        .resolve(container_width)
        .map(|v| adjust_w(v.raw()))
        && w < min_w
    {
        let scale = if w > 0.0 { min_w / w } else { 1.0 };
        w = min_w;
        if spec_h.is_none() {
            h *= scale;
        }
    }

    if let Some(max_h) = match style.max_height() {
        SizeValue::Length(pt) => Some(*pt),
        SizeValue::Calc(expr) if expr.is_percent_free() => Some(expr.evaluate(Pt::ZERO)),
        SizeValue::Calc(expr) => container_height.map(|ch| expr.evaluate(ch)),
        _ => None,
    } {
        let mh = adjust_h(max_h.raw());
        if h > mh {
            let scale = if h > 0.0 { mh / h } else { 1.0 };
            h = mh;
            if spec_w.is_none() {
                w *= scale;
            }
        }
    }
    if let Some(min_h) = match style.min_height() {
        SizeValue::Length(pt) => Some(*pt),
        SizeValue::Calc(expr) if expr.is_percent_free() => Some(expr.evaluate(Pt::ZERO)),
        SizeValue::Calc(expr) => container_height.map(|ch| expr.evaluate(ch)),
        _ => None,
    } {
        let mh = adjust_h(min_h.raw());
        if h < mh {
            let scale = if h > 0.0 { mh / h } else { 1.0 };
            h = mh;
            if spec_w.is_none() {
                w *= scale;
            }
        }
    }

    (Pt(w.max(1.0)), Pt(h.max(1.0)))
}

/// Computes the destination draw rectangle and optional clip rectangle for `object-fit`
/// and `object-position`.
#[must_use]
pub(crate) fn compute_object_fit(
    content_rect: Rect,
    natural_w: Pt,
    natural_h: Pt,
    fit: ObjectFit,
    position: BackgroundPosition,
) -> (Rect, Option<Rect>) {
    let cw = content_rect.width.raw();
    let ch = content_rect.height.raw();
    let nw = natural_w.raw().max(1.0);
    let nh = natural_h.raw().max(1.0);

    if cw <= 0.0 || ch <= 0.0 {
        return (content_rect, None);
    }

    let effective_fit = match fit {
        ObjectFit::ScaleDown => {
            if nw <= cw && nh <= ch {
                ObjectFit::None
            } else {
                ObjectFit::Contain
            }
        }
        other => other,
    };

    let offset = |dw: f32, dh: f32| -> (f32, f32) {
        let ox = position.x.resolve(Pt(cw - dw)).raw();
        let oy = position.y.resolve(Pt(ch - dh)).raw();
        (ox, oy)
    };

    match effective_fit {
        ObjectFit::Fill | ObjectFit::ScaleDown => (content_rect, None),
        ObjectFit::Contain => {
            let scale = (cw / nw).min(ch / nh);
            let dw = nw * scale;
            let dh = nh * scale;
            let (ox, oy) = offset(dw, dh);
            let draw = Rect {
                x: Pt(content_rect.x.raw() + ox),
                y: Pt(content_rect.y.raw() + oy),
                width: Pt(dw),
                height: Pt(dh),
            };
            (draw, None)
        }
        ObjectFit::Cover => {
            let scale = (cw / nw).max(ch / nh);
            let dw = nw * scale;
            let dh = nh * scale;
            let (ox, oy) = offset(dw, dh);
            let draw = Rect {
                x: Pt(content_rect.x.raw() + ox),
                y: Pt(content_rect.y.raw() + oy),
                width: Pt(dw),
                height: Pt(dh),
            };
            (draw, Some(content_rect))
        }
        ObjectFit::None => {
            let (ox, oy) = offset(nw, nh);
            let draw = Rect {
                x: Pt(content_rect.x.raw() + ox),
                y: Pt(content_rect.y.raw() + oy),
                width: Pt(nw),
                height: Pt(nh),
            };
            let clip = if nw > cw || nh > ch {
                Some(content_rect)
            } else {
                None
            };
            (draw, clip)
        }
    }
}
