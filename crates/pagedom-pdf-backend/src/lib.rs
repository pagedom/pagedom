//! Pure-Rust PDF backend for Pagedom powered by `krilla`.
//!
//! Embeds subsetted OpenType/TrueType fonts with Unicode `/ToUnicode` mappings,
//! renders shaped glyph runs, vector rectangles, and CSS borders into
//! deterministic PDF documents.

use std::collections::{HashMap, HashSet};
use std::num::{NonZeroU16, NonZeroU32};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use krilla::action::LinkAction;
use krilla::annotation::{Annotation, LinkAnnotation as KrillaLinkAnnotation, Target};
use krilla::blend::BlendMode as KrillaBlendMode;
use krilla::color::{cmyk as krilla_cmyk, rgb};
use krilla::configure::{
    Accessibility, Archival, Configuration, ConfigurationBuilder, ValidationError,
};
use krilla::destination::{NamedDestination, XyzDestination};
use krilla::embed::{AssociationKind, EmbedError, EmbeddedFile, MimeType};
use krilla::error::KrillaError;
use krilla::geom::{Path, PathBuilder, Point, Rect as KrillaRect, Size as KrillaSize, Transform};
use krilla::image::Image as KrillaImage;
use krilla::metadata::{
    DateTime as KrillaDateTime, Metadata, TextDirection as KrillaTextDirection,
};
use krilla::num::NormalizedF32;
use krilla::outline::{Outline, OutlineNode};
use krilla::page::{NumberingStyle, PageLabel, PageSettings};
use krilla::paint::{
    Fill, FillRule, LineCap, LineJoin, LinearGradient, RadialGradient, SpreadMethod, Stop, Stroke,
    StrokeDash, SweepGradient,
};
use krilla::surface::Location;
use krilla::tagging::{
    Artifact, ArtifactType, ContentTag, Identifier, ListNumbering as KrillaListNumbering,
    Node as TagNode, SpanTag, TableHeaderScope as KrillaTableHeaderScope, Tag as KrillaTag,
    TagGroup, TagId, TagKind, TagTree,
};
use krilla::text::{Font, Glyph, GlyphId, Tag};
use krilla::{Data, Document, SerializeSettings};
use krilla_svg::{SurfaceExt, SvgSettings};
use pagedom_css::{
    BorderStyle, ClipFillRule, ClipPath, CmykColor, Color, CornerRadii, CounterStyle, MixBlendMode,
    Pt, ShapeRadius,
};
use pagedom_layout::{
    ArtifactKind, BookmarkItem, DocumentMetadata, FontRef, FragmentTag, ImageSource, LinkTarget,
    ListNumbering as LayoutListNumbering, NamedAnchor, Rect, ShapedGlyph, StructNodeId, StructRole,
    StructTree, TableHeaderScope as LayoutTableHeaderScope, TextDirection as LayoutTextDirection,
};
use pagedom_paint::{DrawCommand, PageDisplayList};
#[cfg(feature = "parallel")]
use rayon::prelude::*;
use thiserror::Error;

/// Target PDF conformance / accessibility / archival profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PdfStandard {
    /// Standard untagged PDF 1.7 (default; fastest and smallest output).
    #[default]
    Standard,
    /// Tagged PDF 1.7 with logical structure tree (`/StructTreeRoot`), XMP metadata,
    /// and language/table/list/link semantics, without strict PDF/UA-1 error rejection.
    Tagged,
    /// Strict PDF/UA-1 (ISO 14289-1) validated by `krilla`'s `Accessibility::UA1` validator:
    /// emits `pdfuaid:part=1` XMP metadata, `DisplayDocTitle=true`, `/MarkInfo`, `/Tabs /S`,
    /// `/Outlines`, `/Lang`, and rejects non-compliant documents (e.g., missing `<title>` or
    /// missing `alt` text on non-decorative figures).
    PdfUa1,
    /// Strict PDF/A-2b (ISO 19005-2 Level B) archival conformance validated by `krilla`'s
    /// `Archival::A2_B` validator: embeds sRGB `OutputIntent`, `pdfaid:part=2` / `conformance=B`
    /// XMP metadata, creation date, disables image interpolation, and forbids embedded files.
    PdfA2b,
    /// Strict PDF/A-2a (ISO 19005-2 Level A) accessible archival conformance validated by
    /// `krilla`'s `Archival::A2_A` validator: combines PDF/A-2b archival guarantees with Pagedom's
    /// logical structure tree (`/StructTreeRoot`), language tags, Unicode mappings, and alt text.
    PdfA2a,
    /// Strict PDF/A-3b (ISO 19005-3 Level B) archival conformance validated by `krilla`'s
    /// `Archival::A3_B` validator: everything in PDF/A-2b plus Associated File (`/AF`,
    /// `/AFRelationship`) embedded attachments (e.g., Factur-X / `ZUGFeRD` electronic invoices).
    PdfA3b,
    /// Strict PDF/A-3a (ISO 19005-3 Level A) accessible archival conformance validated by
    /// `krilla`'s `Archival::A3_A` validator: everything in PDF/A-2a plus Associated File (`/AF`,
    /// `/AFRelationship`) embedded attachments (e.g., Factur-X / `ZUGFeRD` electronic invoices).
    PdfA3a,
    /// Strict PDF/A-2a (ISO 19005-2 Level A) + PDF/UA-1 (ISO 14289-1) dual conformance
    /// validated simultaneously by `krilla`'s `Archival::A2_A` and `Accessibility::UA1` validators.
    PdfA2aUa1,
    /// Strict PDF/A-3a (ISO 19005-3 Level A) + PDF/UA-1 (ISO 14289-1) dual conformance
    /// validated simultaneously by `krilla`'s `Archival::A3_A` and `Accessibility::UA1` validators
    /// (enabling combined Factur-X / `ZUGFeRD` + ISO 14289-1 accessibility).
    PdfA3aUa1,
    /// Strict PDF/A-4 (ISO 19005-4, PDF 2.0) archival conformance validated by `krilla`'s
    /// `Archival::A4` validator: emits PDF 2.0 without `/Info`, `pdfaid:part=4` / `rev=2020`,
    /// sRGB `OutputIntent`, creation date, disables image interpolation, and forbids embedded files.
    PdfA4,
    /// Strict PDF/A-4f (ISO 19005-4, PDF 2.0) archival conformance validated by `krilla`'s
    /// `Archival::A4F` validator: PDF/A-4 with Associated File (`/AF`) embedded attachments.
    PdfA4f,
    /// Strict PDF/A-4e (ISO 19005-4, PDF 2.0) engineering archival conformance validated by
    /// `krilla`'s `Archival::A4E` validator: PDF/A-4 permitting embedded engineering files.
    PdfA4e,
}

impl PdfStandard {
    /// Returns `true` when logical structure tagging is enabled
    /// (`Tagged`, `PdfUa1`, `PdfA2a`, `PdfA3a`, `PdfA2aUa1`, or `PdfA3aUa1`).
    #[must_use]
    pub const fn enables_tagging(self) -> bool {
        matches!(
            self,
            Self::Tagged
                | Self::PdfUa1
                | Self::PdfA2a
                | Self::PdfA3a
                | Self::PdfA2aUa1
                | Self::PdfA3aUa1
        )
    }

    /// Returns `true` for PDF/UA accessibility profiles
    /// (`PdfUa1`, `PdfA2aUa1`, or `PdfA3aUa1`).
    #[must_use]
    pub const fn is_pdf_ua(self) -> bool {
        matches!(self, Self::PdfUa1 | Self::PdfA2aUa1 | Self::PdfA3aUa1)
    }

    /// Returns `true` for PDF/A archival profiles (`PdfA2b`, `PdfA2a`, `PdfA3b`, `PdfA3a`,
    /// `PdfA2aUa1`, `PdfA3aUa1`, `PdfA4`, `PdfA4f`, or `PdfA4e`).
    #[must_use]
    pub const fn is_pdf_a(self) -> bool {
        matches!(
            self,
            Self::PdfA2b
                | Self::PdfA2a
                | Self::PdfA3b
                | Self::PdfA3a
                | Self::PdfA2aUa1
                | Self::PdfA3aUa1
                | Self::PdfA4
                | Self::PdfA4f
                | Self::PdfA4e
        )
    }

    /// Returns `true` for profiles that serialize as PDF 2.0 (`PdfA4`, `PdfA4f`, or `PdfA4e`).
    #[must_use]
    pub const fn is_pdf_2_0(self) -> bool {
        matches!(self, Self::PdfA4 | Self::PdfA4f | Self::PdfA4e)
    }

    /// Returns `true` when XMP `/Metadata` emission is required by this profile.
    #[must_use]
    pub const fn requires_xmp(self) -> bool {
        self.enables_tagging() || self.is_pdf_a()
    }

    /// Returns the canonical human-readable / CLI identifier for this PDF standard.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Tagged => "tagged",
            Self::PdfUa1 => "pdf/ua-1",
            Self::PdfA2b => "pdf/a-2b",
            Self::PdfA2a => "pdf/a-2a",
            Self::PdfA3b => "pdf/a-3b",
            Self::PdfA3a => "pdf/a-3a",
            Self::PdfA2aUa1 => "pdf/a-2a+ua-1",
            Self::PdfA3aUa1 => "pdf/a-3a+ua-1",
            Self::PdfA4 => "pdf/a-4",
            Self::PdfA4f => "pdf/a-4f",
            Self::PdfA4e => "pdf/a-4e",
        }
    }

    /// Parses a case-insensitive PDF standard identifier (e.g., `"pdf/a-2a"`, `"pdf-a-3a"`,
    /// `"pdfa4"`, `"pdf/a-4f"`, `"pdf/a-4e"`, `"pdf/ua-1"`, `"tagged"`, `"standard"`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("standard") {
            Some(Self::Standard)
        } else if s.eq_ignore_ascii_case("tagged") {
            Some(Self::Tagged)
        } else if s.eq_ignore_ascii_case("pdf/ua-1")
            || s.eq_ignore_ascii_case("pdf-ua-1")
            || s.eq_ignore_ascii_case("pdfua1")
            || s.eq_ignore_ascii_case("ua1")
        {
            Some(Self::PdfUa1)
        } else if s.eq_ignore_ascii_case("pdf/a-2b")
            || s.eq_ignore_ascii_case("pdf-a-2b")
            || s.eq_ignore_ascii_case("pdfa2b")
            || s.eq_ignore_ascii_case("a2b")
        {
            Some(Self::PdfA2b)
        } else if s.eq_ignore_ascii_case("pdf/a-2a")
            || s.eq_ignore_ascii_case("pdf-a-2a")
            || s.eq_ignore_ascii_case("pdfa2a")
            || s.eq_ignore_ascii_case("a2a")
        {
            Some(Self::PdfA2a)
        } else if s.eq_ignore_ascii_case("pdf/a-3b")
            || s.eq_ignore_ascii_case("pdf-a-3b")
            || s.eq_ignore_ascii_case("pdfa3b")
            || s.eq_ignore_ascii_case("a3b")
        {
            Some(Self::PdfA3b)
        } else if s.eq_ignore_ascii_case("pdf/a-3a")
            || s.eq_ignore_ascii_case("pdf-a-3a")
            || s.eq_ignore_ascii_case("pdfa3a")
            || s.eq_ignore_ascii_case("a3a")
        {
            Some(Self::PdfA3a)
        } else if s.eq_ignore_ascii_case("pdf/a-2a+ua-1")
            || s.eq_ignore_ascii_case("pdf/a-2a+pdf/ua-1")
            || s.eq_ignore_ascii_case("pdf-a-2a+ua-1")
            || s.eq_ignore_ascii_case("pdfa2a+ua1")
            || s.eq_ignore_ascii_case("pdfa2a-ua1")
            || s.eq_ignore_ascii_case("a2a+ua1")
        {
            Some(Self::PdfA2aUa1)
        } else if s.eq_ignore_ascii_case("pdf/a-3a+ua-1")
            || s.eq_ignore_ascii_case("pdf/a-3a+pdf/ua-1")
            || s.eq_ignore_ascii_case("pdf-a-3a+ua-1")
            || s.eq_ignore_ascii_case("pdfa3a+ua1")
            || s.eq_ignore_ascii_case("pdfa3a-ua1")
            || s.eq_ignore_ascii_case("a3a+ua1")
        {
            Some(Self::PdfA3aUa1)
        } else if s.eq_ignore_ascii_case("pdf/a-4")
            || s.eq_ignore_ascii_case("pdf-a-4")
            || s.eq_ignore_ascii_case("pdfa4")
            || s.eq_ignore_ascii_case("a4")
        {
            Some(Self::PdfA4)
        } else if s.eq_ignore_ascii_case("pdf/a-4f")
            || s.eq_ignore_ascii_case("pdf-a-4f")
            || s.eq_ignore_ascii_case("pdfa4f")
            || s.eq_ignore_ascii_case("a4f")
        {
            Some(Self::PdfA4f)
        } else if s.eq_ignore_ascii_case("pdf/a-4e")
            || s.eq_ignore_ascii_case("pdf-a-4e")
            || s.eq_ignore_ascii_case("pdfa4e")
            || s.eq_ignore_ascii_case("a4e")
        {
            Some(Self::PdfA4e)
        } else {
            None
        }
    }
}

/// Deterministic PDF/XMP timestamp (no system clock dependency; identical across native and `wasm32`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PdfDateTime {
    pub year: u16,
    pub month: Option<u8>,
    pub day: Option<u8>,
    pub hour: Option<u8>,
    pub minute: Option<u8>,
    pub second: Option<u8>,
    pub utc_offset_hour: Option<i8>,
    pub utc_offset_minute: u8,
    /// Whether the UTC offset is negative, distinguishing `-00:30` from `+00:30`.
    ///
    /// Preserved when parsing, but not representable in emitted PDFs for zero-hour offsets:
    /// `krilla` derives the sign from its integer hour, so `-00:30` is written as `+00'30`.
    pub utc_offset_negative: bool,
}

impl PdfDateTime {
    /// Deterministic Unix epoch (`1970-01-01T00:00:00Z`) used as the fallback creation/modification
    /// timestamp for PDF/A when no explicit timestamp is provided, preserving byte-for-byte
    /// cross-platform determinism (`x86_64` == `wasm32`).
    pub const EPOCH: Self = Self::utc(1970, 1, 1, 0, 0, 0);

    /// Creates a minimal [`PdfDateTime`] with only the year specified.
    #[must_use]
    pub const fn new(year: u16) -> Self {
        Self {
            year,
            month: None,
            day: None,
            hour: None,
            minute: None,
            second: None,
            utc_offset_hour: None,
            utc_offset_minute: 0,
            utc_offset_negative: false,
        }
    }

    /// Creates a full UTC [`PdfDateTime`].
    #[must_use]
    pub const fn utc(year: u16, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> Self {
        Self {
            year,
            month: Some(month),
            day: Some(day),
            hour: Some(hour),
            minute: Some(minute),
            second: Some(second),
            utc_offset_hour: Some(0),
            utc_offset_minute: 0,
            utc_offset_negative: false,
        }
    }

    /// Sets the month (`1..=12`).
    #[must_use]
    pub const fn month(mut self, month: u8) -> Self {
        self.month = Some(month);
        self
    }

    /// Sets the day of month (`1..=31`).
    #[must_use]
    pub const fn day(mut self, day: u8) -> Self {
        self.day = Some(day);
        self
    }

    /// Sets the hour (`0..=23`).
    #[must_use]
    pub const fn hour(mut self, hour: u8) -> Self {
        self.hour = Some(hour);
        self
    }

    /// Sets the minute (`0..=59`).
    #[must_use]
    pub const fn minute(mut self, minute: u8) -> Self {
        self.minute = Some(minute);
        self
    }

    /// Sets the second (`0..=59`).
    #[must_use]
    pub const fn second(mut self, second: u8) -> Self {
        self.second = Some(second);
        self
    }

    /// Sets the signed UTC hour offset (`-23..=23`).
    #[must_use]
    pub const fn utc_offset_hour(mut self, offset_hour: i8) -> Self {
        self.utc_offset_hour = Some(offset_hour);
        self.utc_offset_negative = offset_hour < 0;
        self
    }

    /// Sets the UTC minute offset (`0..=59`).
    #[must_use]
    pub const fn utc_offset_minute(mut self, offset_minute: u8) -> Self {
        self.utc_offset_minute = offset_minute;
        self
    }

    /// Parses an ISO 8601 / RFC 3339 date-time string such as `"2026-12-22"`,
    /// `"2026-12-22T10:30:00Z"`, or `"2026-12-22T10:30:00+02:00"`.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn parse_iso8601(raw: &str) -> Option<Self> {
        fn parse_ascii_digits(s: &str, len: usize) -> Option<u16> {
            let slice = s.get(0..len)?;
            if !slice.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            slice.parse::<u16>().ok()
        }
        fn days_in_month(year: u16, month: u8) -> u8 {
            let is_leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            match month {
                1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
                4 | 6 | 9 | 11 => 30,
                2 if is_leap => 29,
                2 => 28,
                _ => 0,
            }
        }

        let s = raw.trim();
        if s.len() < 4 {
            return None;
        }
        let year = parse_ascii_digits(s, 4)?;
        let mut dt = Self::new(year);
        let rest = &s[4..];
        if rest.is_empty() {
            return Some(dt);
        }
        let rest = rest.strip_prefix('-')?;
        let month = parse_ascii_digits(rest, 2)? as u8;
        if !(1..=12).contains(&month) {
            return None;
        }
        dt.month = Some(month);
        let rest = &rest[2..];
        if rest.is_empty() {
            return Some(dt);
        }
        let rest = rest.strip_prefix('-')?;
        let day = parse_ascii_digits(rest, 2)? as u8;
        if day < 1 || day > days_in_month(year, month) {
            return None;
        }
        dt.day = Some(day);
        let rest = &rest[2..];
        if rest.is_empty() {
            return Some(dt);
        }
        let rest = rest
            .strip_prefix('T')
            .or_else(|| rest.strip_prefix('t'))
            .or_else(|| rest.strip_prefix(' '))?;
        let hour = parse_ascii_digits(rest, 2)? as u8;
        if hour > 23 {
            return None;
        }
        dt.hour = Some(hour);
        let rest = rest.get(2..)?.strip_prefix(':')?;
        let minute = parse_ascii_digits(rest, 2)? as u8;
        if minute > 59 {
            return None;
        }
        dt.minute = Some(minute);
        let mut rest = &rest[2..];
        if let Some(after_colon) = rest.strip_prefix(':') {
            let second = parse_ascii_digits(after_colon, 2)? as u8;
            if second > 59 {
                return None;
            }
            dt.second = Some(second);
            rest = &after_colon[2..];
            // Skip optional fractional seconds (`.123456`, requiring >= 1 digit).
            if let Some(after_dot) = rest.strip_prefix('.') {
                let digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
                if digits == 0 {
                    return None;
                }
                rest = &after_dot[digits..];
            }
        }
        if rest.is_empty() {
            return Some(dt);
        }
        if rest.eq_ignore_ascii_case("z") {
            dt.utc_offset_hour = Some(0);
            dt.utc_offset_minute = 0;
            dt.utc_offset_negative = false;
            return Some(dt);
        }
        let (negative, tz_rest) = if let Some(r) = rest.strip_prefix('+') {
            (false, r)
        } else {
            let r = rest.strip_prefix('-')?;
            (true, r)
        };
        let tz_h = parse_ascii_digits(tz_rest, 2)? as u8;
        if tz_h > 23 {
            return None;
        }
        let tz_after_h = &tz_rest[2..];
        let tz_m = if tz_after_h.is_empty() {
            0
        } else {
            let m_str = tz_after_h.strip_prefix(':').unwrap_or(tz_after_h);
            if m_str.len() != 2 {
                return None;
            }
            let m = parse_ascii_digits(m_str, 2)? as u8;
            if m > 59 {
                return None;
            }
            m
        };
        let tz_h_i8 = i8::try_from(tz_h).ok()?;
        let signed_h = if negative { -tz_h_i8 } else { tz_h_i8 };
        dt.utc_offset_hour = Some(signed_h);
        dt.utc_offset_minute = tz_m;
        dt.utc_offset_negative = negative && (tz_h != 0 || tz_m != 0);
        Some(dt)
    }

    /// Converts to `krilla`'s date type.
    ///
    /// `krilla::metadata::DateTime` (0.8) takes the offset sign from its `i8` hour and has no
    /// negative zero, so `utc_offset_negative` cannot be forwarded for `-00:MM` offsets.
    fn to_krilla(self) -> KrillaDateTime {
        let mut dt = KrillaDateTime::new(self.year);
        if let Some(m) = self.month {
            dt = dt.month(m);
        }
        if let Some(d) = self.day {
            dt = dt.day(d);
        }
        if let Some(h) = self.hour {
            dt = dt.hour(h);
        }
        if let Some(m) = self.minute {
            dt = dt.minute(m);
        }
        if let Some(s) = self.second {
            dt = dt.second(s);
        }
        if let Some(oh) = self.utc_offset_hour
            && (oh != 0 || self.utc_offset_minute != 0)
        {
            dt = dt.utc_offset_hour(oh);
            dt = dt.utc_offset_minute(self.utc_offset_minute);
        }
        dt
    }
}

/// PDF Associated File relationship (`/AFRelationship`) describing how an embedded
/// attachment relates to the enclosing PDF document (PDF/A-3 and PDF 2.0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AttachmentRelationship {
    /// The PDF document was created from this source file.
    Source,
    /// Machine-readable data used to derive the visual presentation (e.g., Factur-X Minimum/BasicWL).
    Data,
    /// An alternative representation of this document (e.g., Factur-X / `ZUGFeRD` EN 16931 / Extended XML).
    Alternative,
    /// Additional supplemental resource accompanying the document.
    Supplement,
    /// No explicit relationship specified.
    #[default]
    Unspecified,
}

impl AttachmentRelationship {
    /// Parses a case-insensitive relationship name (`source`, `data`, `alternative`, `supplement`, `unspecified`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.eq_ignore_ascii_case("source") {
            Some(Self::Source)
        } else if s.eq_ignore_ascii_case("data") {
            Some(Self::Data)
        } else if s.eq_ignore_ascii_case("alternative") {
            Some(Self::Alternative)
        } else if s.eq_ignore_ascii_case("supplement") {
            Some(Self::Supplement)
        } else if s.eq_ignore_ascii_case("unspecified") {
            Some(Self::Unspecified)
        } else {
            None
        }
    }

    const fn to_krilla(self) -> AssociationKind {
        match self {
            Self::Source => AssociationKind::Source,
            Self::Data => AssociationKind::Data,
            Self::Alternative => AssociationKind::Alternative,
            Self::Supplement => AssociationKind::Supplement,
            Self::Unspecified => AssociationKind::Unspecified,
        }
    }
}

/// A file embedded inside the PDF document (`/EmbeddedFiles` and PDF/A-3 `/AF`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdfAttachment {
    /// Embedded filename displayed in PDF viewers (e.g., `"factur-x.xml"`).
    pub filename: String,
    /// Shared raw file payload bytes.
    pub data: Arc<[u8]>,
    /// MIME media type (e.g., `"text/xml"`, `"application/json"`). Required for PDF/A-3b.
    pub mime_type: Option<String>,
    /// Human-readable description of the attachment. Required for PDF/A-3b and PDF/UA-1.
    pub description: Option<String>,
    /// Associated File relationship (`/AFRelationship`) emitted in PDF/A-3b and PDF 2.0.
    pub relationship: AttachmentRelationship,
    /// Optional modification date. Under PDF/A-3b, defaults to the document creation date (or `PdfDateTime::EPOCH`) when `None`.
    pub modification_date: Option<PdfDateTime>,
    /// Optional explicit stream compression toggle (`None` = automatic).
    pub compress: Option<bool>,
}

impl PdfAttachment {
    /// Creates a new embedded file attachment with the given filename and payload bytes.
    #[must_use]
    pub fn new(filename: impl Into<String>, data: impl Into<Vec<u8>>) -> Self {
        Self::from_shared(filename, Arc::from(data.into()))
    }

    /// Creates a new embedded file attachment backed by an existing shared byte buffer.
    #[must_use]
    pub fn from_shared(filename: impl Into<String>, data: Arc<[u8]>) -> Self {
        Self {
            filename: filename.into(),
            data,
            mime_type: None,
            description: None,
            relationship: AttachmentRelationship::Unspecified,
            modification_date: None,
            compress: None,
        }
    }

    /// Creates a Factur-X / `ZUGFeRD` 2.x electronic invoice XML attachment (`factur-x.xml`,
    /// MIME `text/xml`, `/AFRelationship /Alternative`).
    #[must_use]
    pub fn factur_x(xml: impl Into<Vec<u8>>) -> Self {
        Self {
            filename: String::from("factur-x.xml"),
            data: Arc::from(xml.into()),
            mime_type: Some(String::from("text/xml")),
            description: Some(String::from("Factur-X / ZUGFeRD electronic invoice XML")),
            relationship: AttachmentRelationship::Alternative,
            modification_date: None,
            compress: None,
        }
    }

    /// Creates a `ZUGFeRD` 2.x electronic invoice XML attachment (alias for [`Self::factur_x`]).
    #[must_use]
    pub fn zugferd(xml: impl Into<Vec<u8>>) -> Self {
        Self::factur_x(xml)
    }

    /// Sets the MIME type (e.g., `"text/xml"`, `"text/csv"`, `"application/json"`).
    #[must_use]
    pub fn with_mime_type(mut self, mime_type: impl Into<String>) -> Self {
        self.mime_type = Some(mime_type.into());
        self
    }

    /// Sets the human-readable description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets the PDF Associated File relationship (`/AFRelationship`).
    #[must_use]
    pub const fn with_relationship(mut self, relationship: AttachmentRelationship) -> Self {
        self.relationship = relationship;
        self
    }

    /// Sets an explicit modification timestamp.
    #[must_use]
    pub const fn with_modification_date(mut self, date: PdfDateTime) -> Self {
        self.modification_date = Some(date);
        self
    }

    /// Overrides whether the embedded file stream should be Flate-compressed.
    #[must_use]
    pub const fn with_compress(mut self, compress: bool) -> Self {
        self.compress = Some(compress);
        self
    }
}

/// Document-level PDF metadata, accessibility structure tree, bookmarks (outline),
/// named anchor destinations, and embedded file attachments.
#[derive(Debug, Clone, Default)]
pub struct PdfDocumentMetadata {
    pub title: Option<String>,
    /// Rich PDF & XMP metadata extracted from HTML `<head>`/`<html>` (plus optional overrides).
    pub document_metadata: DocumentMetadata,
    /// Target PDF conformance / accessibility / archival standard.
    pub standard: PdfStandard,
    /// Explicitly emit XMP `/Metadata` stream even in [`PdfStandard::Standard`] mode.
    pub xmp_metadata: bool,
    /// Explicit deterministic document creation/modification timestamp (required for PDF/A;
    /// falls back to [`PdfDateTime::EPOCH`] when `None` under PDF/A profiles).
    pub creation_date: Option<PdfDateTime>,
    /// Embedded file attachments (`/EmbeddedFiles` and PDF/A-3 `/AF`).
    pub attachments: Vec<PdfAttachment>,
    /// Logical PDF structure tree built during layout (used when `standard.enables_tagging()`).
    pub struct_tree: StructTree,
    pub bookmarks: Vec<BookmarkItem>,
    pub anchors: Vec<NamedAnchor>,
    /// Extra in-memory SFNT font binaries (from `Engine::register_font` or `@font-face`)
    /// made available to inline `<svg><text>` rendering.
    pub svg_fonts: Vec<Arc<[u8]>>,
    /// CSS `font-family` aliases paired with their SFNT binaries for inline `<svg><text>`.
    pub svg_font_aliases: Vec<(String, Arc<[u8]>)>,
    /// When `true`, inline `<svg>` rendering will not load OS system fonts into `usvg::fontdb`.
    pub svg_disable_system_fonts: bool,
}

/// Errors emitted while serializing PDF bytes.
#[derive(Debug, Error)]
pub enum PdfError {
    #[error("cannot emit a PDF with zero pages")]
    EmptyDocument,
    #[error("invalid page dimensions on page {page_number}: {width}x{height}pt")]
    InvalidPageDimensions {
        page_number: usize,
        width: f32,
        height: f32,
    },
    #[error("failed to load embedded font (id={font_id}, index={index})")]
    FontLoadFailed { font_id: u64, index: u32 },
    #[error("PDF conformance validation failed: {}", .0.join("; "))]
    Validation(Vec<String>),
    #[error("PDF serialization failed: {0}")]
    Serialization(String),
}

/// Stack-allocated OpenType variation axis key for up to 4 axes (zero heap allocation
/// on variable-font cache lookups for common CSS axes like `wght`/`wdth`/`ital`/`opsz`).
const INLINE_FONT_VARIATIONS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FontVariationsKey {
    Inline {
        len: u8,
        axes: [([u8; 4], u32); INLINE_FONT_VARIATIONS],
    },
    Heap(Box<[([u8; 4], u32)]>),
}

impl FontVariationsKey {
    fn from_slice(variations: &[([u8; 4], f32)]) -> Self {
        if variations.len() <= INLINE_FONT_VARIATIONS {
            let mut axes = [([0_u8; 4], 0_u32); INLINE_FONT_VARIATIONS];
            for (dst, &(tag, val)) in axes.iter_mut().zip(variations) {
                *dst = (tag, val.to_bits());
            }
            #[allow(clippy::cast_possible_truncation)]
            Self::Inline {
                len: variations.len() as u8,
                axes,
            }
        } else {
            Self::Heap(
                variations
                    .iter()
                    .map(|&(tag, val)| (tag, val.to_bits()))
                    .collect(),
            )
        }
    }
}

type FontCacheKey = (u64, u32, FontVariationsKey);

/// Adapter bridging Pagedom's layout-space [`ShapedGlyph`] (PDF points, Y-down)
/// to `krilla`'s normalized [`Glyph`] trait (em-relative, Y-up).
struct PdfGlyph<'a> {
    glyph: &'a ShapedGlyph,
    inv_font_size: f32,
}

impl Glyph for PdfGlyph<'_> {
    fn glyph_id(&self) -> GlyphId {
        GlyphId::new(self.glyph.glyph_id)
    }

    fn text_range(&self) -> Range<usize> {
        self.glyph.text_range.clone()
    }

    fn x_advance(&self, size: f32) -> f32 {
        (self.glyph.x_advance * self.inv_font_size) * size
    }

    fn x_offset(&self, size: f32) -> f32 {
        (self.glyph.x_offset * self.inv_font_size) * size
    }

    fn y_offset(&self, size: f32) -> f32 {
        (-self.glyph.y_offset * self.inv_font_size) * size
    }

    fn y_advance(&self, _size: f32) -> f32 {
        0.0
    }

    fn location(&self) -> Option<Location> {
        None
    }
}

/// Serializes per-page display lists into a deterministic PDF byte buffer using `krilla`.
///
/// # Errors
/// Returns [`PdfError`] if `pages` is empty, a page has non-positive dimensions,
/// a font cannot be parsed, or `krilla` serialization fails.
pub fn emit_pdf(pages: &[PageDisplayList]) -> Result<Vec<u8>, PdfError> {
    emit_pdf_with_metadata(pages, &PdfDocumentMetadata::default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraphicsStateKind {
    Clip,
    Opacity,
    BlendMode,
    Transform,
}

/// Pops the top of `stack` when it matches `kind`, returning whether `krilla` holds a matching
/// surface state to pop.
///
/// Strictly LIFO: `Surface::pop` always pops its innermost state, so a mismatched pop command is
/// ignored (its push is unwound at the end of the page) rather than removed from mid-stack.
fn pop_graphics_state(stack: &mut Vec<(GraphicsStateKind, bool)>, kind: GraphicsStateKind) -> bool {
    match stack.last() {
        Some(&(top, pushed)) if top == kind => {
            stack.pop();
            pushed
        }
        _ => false,
    }
}

enum DecodedMedia<'a> {
    Raster(krilla::image::Image),
    Svg(&'a usvg::Tree),
}

/// Serializes per-page display lists along with PDF bookmarks, named destinations,
/// and document metadata into a deterministic PDF byte buffer using `krilla`.
///
/// # Errors
/// Returns [`PdfError`] if `pages` is empty, a page has non-positive dimensions,
/// a font cannot be parsed, or `krilla` serialization fails.
#[allow(clippy::too_many_lines)]
pub fn emit_pdf_with_metadata(
    pages: &[PageDisplayList],
    metadata: &PdfDocumentMetadata,
) -> Result<Vec<u8>, PdfError> {
    if pages.is_empty() {
        return Err(PdfError::EmptyDocument);
    }

    let tagging_enabled = metadata.standard.enables_tagging();
    let emit_xmp = metadata.standard.requires_xmp() || metadata.xmp_metadata;
    let interpolate_images = !metadata.standard.is_pdf_a();
    let effective_creation_date = metadata
        .creation_date
        .or_else(|| metadata.standard.is_pdf_a().then_some(PdfDateTime::EPOCH));
    let configuration = match metadata.standard {
        PdfStandard::Standard | PdfStandard::Tagged => Configuration::default(),
        PdfStandard::PdfUa1 => ConfigurationBuilder::new()
            .with_accessibility_validator(Accessibility::UA1)
            .finish()
            .map_err(|err| PdfError::Serialization(format!("{err:?}")))?,
        PdfStandard::PdfA2b => ConfigurationBuilder::new()
            .with_archival_validator(Archival::A2_B)
            .finish()
            .map_err(|err| PdfError::Serialization(format!("{err:?}")))?,
        PdfStandard::PdfA2a => ConfigurationBuilder::new()
            .with_archival_validator(Archival::A2_A)
            .finish()
            .map_err(|err| PdfError::Serialization(format!("{err:?}")))?,
        PdfStandard::PdfA3b => ConfigurationBuilder::new()
            .with_archival_validator(Archival::A3_B)
            .finish()
            .map_err(|err| PdfError::Serialization(format!("{err:?}")))?,
        PdfStandard::PdfA3a => ConfigurationBuilder::new()
            .with_archival_validator(Archival::A3_A)
            .finish()
            .map_err(|err| PdfError::Serialization(format!("{err:?}")))?,
        PdfStandard::PdfA2aUa1 => ConfigurationBuilder::new()
            .with_archival_validator(Archival::A2_A)
            .with_accessibility_validator(Accessibility::UA1)
            .finish()
            .map_err(|err| PdfError::Serialization(format!("{err:?}")))?,
        PdfStandard::PdfA3aUa1 => ConfigurationBuilder::new()
            .with_archival_validator(Archival::A3_A)
            .with_accessibility_validator(Accessibility::UA1)
            .finish()
            .map_err(|err| PdfError::Serialization(format!("{err:?}")))?,
        PdfStandard::PdfA4 => ConfigurationBuilder::new()
            .with_archival_validator(Archival::A4)
            .finish()
            .map_err(|err| PdfError::Serialization(format!("{err:?}")))?,
        PdfStandard::PdfA4f => ConfigurationBuilder::new()
            .with_archival_validator(Archival::A4F)
            .finish()
            .map_err(|err| PdfError::Serialization(format!("{err:?}")))?,
        PdfStandard::PdfA4e => ConfigurationBuilder::new()
            .with_archival_validator(Archival::A4E)
            .finish()
            .map_err(|err| PdfError::Serialization(format!("{err:?}")))?,
    };

    let settings = SerializeSettings {
        compress_content_streams: true,
        xmp_metadata: emit_xmp,
        enable_tagging: tagging_enabled,
        configuration,
        ..SerializeSettings::default()
    };

    let mut document = Document::new_with(settings);
    if let Some(krilla_meta) = build_krilla_metadata(metadata, emit_xmp, effective_creation_date) {
        document.set_metadata(krilla_meta);
    }

    let mut tag_collector =
        TagLeafCollector::new(tagging_enabled, metadata.struct_tree.nodes.len());

    let mut font_cache: HashMap<FontCacheKey, Font> = HashMap::new();
    let mut blob_hashes: HashMap<u64, u64> = HashMap::new();
    let mut static_font_cache: HashMap<(u64, u32), Font> = HashMap::new();
    let mut custom_svg_fontdb: Option<ResolvedSvgFontDb> = None;
    let mut image_ptr_keys: HashMap<(ImageCacheKind, usize), ImageCacheKey> = HashMap::new();
    let mut image_cache: HashMap<ImageCacheKey, Option<KrillaImage>> = HashMap::new();
    let mut svg_ptr_keys: HashMap<usize, SvgCacheKey> = HashMap::new();
    let mut svg_cache: HashMap<SvgCacheKey, Option<Arc<usvg::Tree>>> = HashMap::new();
    let mut glyph_buf: Vec<PdfGlyph<'_>> = Vec::new();
    let page_count = pages.len();

    #[cfg(feature = "parallel")]
    predecode_media_parallel(
        pages,
        metadata,
        interpolate_images,
        &mut custom_svg_fontdb,
        &mut image_ptr_keys,
        &mut image_cache,
        &mut svg_ptr_keys,
        &mut svg_cache,
    );

    let allow_device_cmyk = !metadata.standard.is_pdf_a();
    let emit_page_labels = pages.iter().enumerate().any(|(i, p)| {
        p.page_counter_style != CounterStyle::Decimal
            || p.display_page_number != i32::try_from(i + 1).unwrap_or(i32::MAX)
    });

    for page_dl in pages {
        let w = page_dl.size.width.raw();
        let h = page_dl.size.height.raw();
        let mut page_settings =
            PageSettings::from_wh(w, h).ok_or(PdfError::InvalidPageDimensions {
                page_number: page_dl.page_number,
                width: w,
                height: h,
            })?;
        if emit_page_labels {
            let style = match page_dl.page_counter_style {
                CounterStyle::Decimal | CounterStyle::DecimalLeadingZero => {
                    Some(NumberingStyle::Arabic)
                }
                CounterStyle::LowerRoman => Some(NumberingStyle::LowerRoman),
                CounterStyle::UpperRoman => Some(NumberingStyle::UpperRoman),
                CounterStyle::LowerAlpha => Some(NumberingStyle::LowerAlpha),
                CounterStyle::UpperAlpha => Some(NumberingStyle::UpperAlpha),
                _ => None,
            };
            let start = NonZeroU32::new(u32::try_from(page_dl.display_page_number).unwrap_or(1));
            page_settings = page_settings.with_page_label(PageLabel::new(style, None, start));
        }
        if let Some(tb) = page_dl.trim_box
            && let Some(krect) =
                KrillaRect::from_xywh(tb.x.raw(), tb.y.raw(), tb.width.raw(), tb.height.raw())
        {
            page_settings = page_settings.with_trim_box(Some(krect));
        }
        if let Some(bb) = page_dl.bleed_box
            && let Some(krect) =
                KrillaRect::from_xywh(bb.x.raw(), bb.y.raw(), bb.width.raw(), bb.height.raw())
        {
            page_settings = page_settings.with_bleed_box(Some(krect));
        }

        let mut page = document.start_page_with(page_settings);
        let mut surface = page.surface();
        let mut state_stack: Vec<(GraphicsStateKind, bool)> = Vec::new();

        for cmd in &page_dl.commands {
            match cmd {
                DrawCommand::FillRect {
                    rect,
                    color,
                    cmyk,
                    tag,
                } => {
                    if color.a == 0 {
                        continue;
                    }
                    let Some(krect) = KrillaRect::from_xywh(
                        rect.x.raw(),
                        rect.y.raw(),
                        rect.width.raw(),
                        rect.height.raw(),
                    ) else {
                        continue;
                    };
                    let mut pb = PathBuilder::new();
                    pb.push_rect(krect);
                    if let Some(path) = pb.finish() {
                        if tagging_enabled {
                            surface.start_tagged(make_artifact_content_tag(*tag, Some(krect)));
                        }
                        surface.set_fill(Some(make_fill(
                            *color,
                            cmyk.as_deref().copied(),
                            allow_device_cmyk,
                        )));
                        surface.set_stroke(None);
                        surface.draw_path(&path);
                        if tagging_enabled {
                            surface.end_tagged();
                        }
                    }
                }
                DrawCommand::FillRoundedRect {
                    rect,
                    radii,
                    color,
                    cmyk,
                    tag,
                } => {
                    if color.a == 0 {
                        continue;
                    }
                    if let Some(path) = build_rounded_rect_path(*rect, *radii) {
                        if tagging_enabled {
                            let krect = KrillaRect::from_xywh(
                                rect.x.raw(),
                                rect.y.raw(),
                                rect.width.raw(),
                                rect.height.raw(),
                            );
                            surface.start_tagged(make_artifact_content_tag(*tag, krect));
                        }
                        surface.set_fill(Some(make_fill(
                            *color,
                            cmyk.as_deref().copied(),
                            allow_device_cmyk,
                        )));
                        surface.set_stroke(None);
                        surface.draw_path(&path);
                        if tagging_enabled {
                            surface.end_tagged();
                        }
                    }
                }
                DrawCommand::FillLinearGradient(g) => {
                    if g.stops.len() < 2
                        || !g.x1.raw().is_finite()
                        || !g.y1.raw().is_finite()
                        || !g.x2.raw().is_finite()
                        || !g.y2.raw().is_finite()
                    {
                        continue;
                    }
                    if let Some(path) = build_box_path(g.rect, g.radii) {
                        let grad = LinearGradient {
                            x1: g.x1.raw(),
                            y1: g.y1.raw(),
                            x2: g.x2.raw(),
                            y2: g.y2.raw(),
                            transform: Transform::identity(),
                            spread_method: if g.repeating {
                                SpreadMethod::Repeat
                            } else {
                                SpreadMethod::Pad
                            },
                            stops: make_gradient_stops(&g.stops),
                            anti_alias: true,
                        };
                        if tagging_enabled {
                            let krect = KrillaRect::from_xywh(
                                g.rect.x.raw(),
                                g.rect.y.raw(),
                                g.rect.width.raw(),
                                g.rect.height.raw(),
                            );
                            surface.start_tagged(make_artifact_content_tag(g.tag, krect));
                        }
                        surface.set_fill(Some(Fill {
                            paint: grad.into(),
                            opacity: NormalizedF32::ONE,
                            rule: FillRule::NonZero,
                        }));
                        surface.set_stroke(None);
                        surface.draw_path(&path);
                        if tagging_enabled {
                            surface.end_tagged();
                        }
                    }
                }
                DrawCommand::FillRadialGradient(g) => {
                    if g.stops.len() < 2
                        || !g.cx.raw().is_finite()
                        || !g.cy.raw().is_finite()
                        || !g.rx.raw().is_finite()
                        || !g.ry.raw().is_finite()
                        || g.rx.raw() <= 0.0
                        || g.ry.raw() <= 0.0
                    {
                        continue;
                    }
                    if let Some(path) = build_box_path(g.rect, g.radii) {
                        let grad = RadialGradient {
                            fx: 0.0,
                            fy: 0.0,
                            fr: 0.0,
                            cx: 0.0,
                            cy: 0.0,
                            cr: 1.0,
                            transform: Transform::from_row(
                                g.rx.raw(),
                                0.0,
                                0.0,
                                g.ry.raw(),
                                g.cx.raw(),
                                g.cy.raw(),
                            ),
                            spread_method: if g.repeating {
                                SpreadMethod::Repeat
                            } else {
                                SpreadMethod::Pad
                            },
                            stops: make_gradient_stops(&g.stops),
                            anti_alias: true,
                        };
                        if tagging_enabled {
                            let krect = KrillaRect::from_xywh(
                                g.rect.x.raw(),
                                g.rect.y.raw(),
                                g.rect.width.raw(),
                                g.rect.height.raw(),
                            );
                            surface.start_tagged(make_artifact_content_tag(g.tag, krect));
                        }
                        surface.set_fill(Some(Fill {
                            paint: grad.into(),
                            opacity: NormalizedF32::ONE,
                            rule: FillRule::NonZero,
                        }));
                        surface.set_stroke(None);
                        surface.draw_path(&path);
                        if tagging_enabled {
                            surface.end_tagged();
                        }
                    }
                }
                DrawCommand::FillConicGradient(g) => {
                    if g.stops.len() < 2
                        || !g.cx.raw().is_finite()
                        || !g.cy.raw().is_finite()
                        || !g.start_angle_deg.is_finite()
                        || !g.sweep_start_deg.is_finite()
                        || !g.sweep_end_deg.is_finite()
                        || g.sweep_end_deg <= g.sweep_start_deg
                    {
                        continue;
                    }
                    if let Some(path) = build_box_path(g.rect, g.radii) {
                        let grad = SweepGradient {
                            cx: g.cx.raw(),
                            cy: g.cy.raw(),
                            start_angle: g.sweep_start_deg,
                            end_angle: g.sweep_end_deg,
                            transform: Transform::from_rotate_at(
                                g.start_angle_deg - 90.0,
                                g.cx.raw(),
                                g.cy.raw(),
                            ),
                            spread_method: if g.repeating {
                                SpreadMethod::Repeat
                            } else {
                                SpreadMethod::Pad
                            },
                            stops: make_gradient_stops(&g.stops),
                            anti_alias: true,
                        };
                        if tagging_enabled {
                            let krect = KrillaRect::from_xywh(
                                g.rect.x.raw(),
                                g.rect.y.raw(),
                                g.rect.width.raw(),
                                g.rect.height.raw(),
                            );
                            surface.start_tagged(make_artifact_content_tag(g.tag, krect));
                        }
                        surface.set_fill(Some(Fill {
                            paint: grad.into(),
                            opacity: NormalizedF32::ONE,
                            rule: FillRule::NonZero,
                        }));
                        surface.set_stroke(None);
                        surface.draw_path(&path);
                        if tagging_enabled {
                            surface.end_tagged();
                        }
                    }
                }
                DrawCommand::FillRoundedRing(r) => {
                    if r.color.a == 0 {
                        continue;
                    }
                    if let Some(path) =
                        build_ring_path(r.outer_rect, r.outer_radii, r.inner_rect, r.inner_radii)
                    {
                        if tagging_enabled {
                            let krect = KrillaRect::from_xywh(
                                r.outer_rect.x.raw(),
                                r.outer_rect.y.raw(),
                                r.outer_rect.width.raw(),
                                r.outer_rect.height.raw(),
                            );
                            surface.start_tagged(make_artifact_content_tag(r.tag, krect));
                        }
                        let mut fill =
                            make_fill(r.color, r.cmyk.as_deref().copied(), allow_device_cmyk);
                        fill.rule = FillRule::EvenOdd;
                        surface.set_fill(Some(fill));
                        surface.set_stroke(None);
                        surface.draw_path(&path);
                        if tagging_enabled {
                            surface.end_tagged();
                        }
                    }
                }
                DrawCommand::StrokeRoundedRect {
                    rect,
                    radii,
                    width,
                    style,
                    color,
                    cmyk,
                    tag,
                } => {
                    if color.a == 0
                        || !width.raw().is_finite()
                        || width.raw() <= 0.0
                        || matches!(*style, BorderStyle::None | BorderStyle::Hidden)
                    {
                        continue;
                    }
                    if let Some(path) = build_rounded_rect_path(*rect, *radii) {
                        if tagging_enabled {
                            let krect = KrillaRect::from_xywh(
                                rect.x.raw(),
                                rect.y.raw(),
                                rect.width.raw(),
                                rect.height.raw(),
                            );
                            surface.start_tagged(make_artifact_content_tag(*tag, krect));
                        }
                        surface.set_fill(None);
                        surface.set_stroke(Some(make_stroke(
                            *color,
                            width.raw(),
                            *style,
                            cmyk.as_deref().copied(),
                            allow_device_cmyk,
                        )));
                        surface.draw_path(&path);
                        if tagging_enabled {
                            surface.end_tagged();
                        }
                    }
                }
                DrawCommand::StrokeLine {
                    x1,
                    y1,
                    x2,
                    y2,
                    width,
                    style,
                    color,
                    cmyk,
                    tag,
                } => {
                    if color.a == 0
                        || !width.raw().is_finite()
                        || width.raw() <= 0.0
                        || !x1.raw().is_finite()
                        || !y1.raw().is_finite()
                        || !x2.raw().is_finite()
                        || !y2.raw().is_finite()
                        || matches!(*style, BorderStyle::None | BorderStyle::Hidden)
                    {
                        continue;
                    }
                    let mut pb = PathBuilder::new();
                    pb.move_to(x1.raw(), y1.raw());
                    pb.line_to(x2.raw(), y2.raw());
                    if let Some(path) = pb.finish() {
                        if tagging_enabled {
                            surface.start_tagged(make_artifact_content_tag(*tag, None));
                        }
                        surface.set_fill(None);
                        surface.set_stroke(Some(make_stroke(
                            *color,
                            width.raw(),
                            *style,
                            cmyk.as_deref().copied(),
                            allow_device_cmyk,
                        )));
                        surface.draw_path(&path);
                        if tagging_enabled {
                            surface.end_tagged();
                        }
                    }
                }
                DrawCommand::StrokeWavyLine {
                    x1,
                    y1,
                    x2,
                    width,
                    color,
                    cmyk,
                    tag,
                } => {
                    if color.a == 0
                        || !width.raw().is_finite()
                        || width.raw() <= 0.0
                        || !x1.raw().is_finite()
                        || !y1.raw().is_finite()
                        || !x2.raw().is_finite()
                        || x2.raw() <= x1.raw()
                    {
                        continue;
                    }
                    if let Some(path) =
                        build_wavy_line_path(x1.raw(), y1.raw(), x2.raw(), width.raw())
                    {
                        if tagging_enabled {
                            surface.start_tagged(make_artifact_content_tag(*tag, None));
                        }
                        let (paint, opacity) = make_paint_and_opacity(
                            *color,
                            cmyk.as_deref().copied(),
                            allow_device_cmyk,
                        );
                        surface.set_fill(None);
                        surface.set_stroke(Some(Stroke {
                            paint,
                            width: width.raw(),
                            miter_limit: 4.0,
                            line_cap: LineCap::Round,
                            line_join: LineJoin::Round,
                            opacity,
                            dash: None,
                        }));
                        surface.draw_path(&path);
                        if tagging_enabled {
                            surface.end_tagged();
                        }
                    }
                }
                DrawCommand::DrawGlyphRun { x, y, run, tag } => {
                    let run_data = run.data.as_ref();
                    let font_size = run_data.font_size.raw();
                    if run.color.a == 0
                        || run_data.glyphs.is_empty()
                        || !x.raw().is_finite()
                        || !y.raw().is_finite()
                        || !font_size.is_finite()
                        || font_size <= 0.0
                    {
                        continue;
                    }
                    let inv_font_size = 1.0 / font_size;
                    if !inv_font_size.is_finite() {
                        continue;
                    }
                    glyph_buf.clear();
                    glyph_buf.extend(
                        run_data
                            .glyphs
                            .iter()
                            .filter(|g| {
                                g.x_advance.is_finite()
                                    && g.x_offset.is_finite()
                                    && g.y_offset.is_finite()
                            })
                            .map(|g| PdfGlyph {
                                glyph: g,
                                inv_font_size,
                            }),
                    );
                    if glyph_buf.is_empty() {
                        continue;
                    }
                    let font = resolve_krilla_font(
                        &run_data.font,
                        &mut blob_hashes,
                        &mut static_font_cache,
                        &mut font_cache,
                    )?;

                    if tagging_enabled {
                        match *tag {
                            FragmentTag::Artifact(kind) => {
                                surface.start_tagged(ContentTag::Artifact(Artifact::with_kind(
                                    map_artifact_kind_non_bg(kind),
                                )));
                            }
                            FragmentTag::Struct(sid) => {
                                // `/Lang`, `/E`, and `/ActualText` are emitted once on the owning
                                // `TagGroup` in `build_tag_group`; avoid duplicating on every MCID.
                                let ident =
                                    surface.start_tagged(ContentTag::Span(SpanTag::empty()));
                                tag_collector.push_content(Some(sid), ident);
                            }
                            FragmentTag::None => {
                                let ident =
                                    surface.start_tagged(ContentTag::Span(SpanTag::empty()));
                                tag_collector.push_content(None, ident);
                            }
                        }
                    }

                    surface.set_fill(Some(make_fill(
                        run.color,
                        run.cmyk_color.as_deref().copied(),
                        allow_device_cmyk,
                    )));
                    surface.set_stroke(None);
                    surface.draw_glyphs(
                        Point::from_xy(x.raw(), y.raw()),
                        &glyph_buf,
                        font,
                        &run_data.text,
                        font_size,
                        false,
                    );

                    if tagging_enabled {
                        surface.end_tagged();
                    }
                }
                DrawCommand::DrawImage {
                    rect,
                    clip_rect,
                    source,
                    tag,
                } => {
                    if !rect.x.raw().is_finite() || !rect.y.raw().is_finite() {
                        continue;
                    }
                    let Some(size) = KrillaSize::from_wh(rect.width.raw(), rect.height.raw())
                    else {
                        continue;
                    };

                    // Decode media BEFORE starting a tagged content sequence so failed decodes
                    // never leave dangling empty `Figure` tags in PDF/UA trees.
                    let decoded: Option<DecodedMedia<'_>> = match source {
                        ImageSource::Png(bytes) => {
                            let key = resolve_image_cache_key(
                                ImageCacheKind::Png,
                                bytes,
                                interpolate_images,
                                &mut image_ptr_keys,
                            );
                            image_cache
                                .entry(key)
                                .or_insert_with(|| {
                                    decode_raster_image(
                                        ImageCacheKind::Png,
                                        bytes,
                                        interpolate_images,
                                    )
                                })
                                .as_ref()
                                .map(|img| DecodedMedia::Raster(img.clone()))
                        }
                        ImageSource::Jpeg(bytes) => {
                            let key = resolve_image_cache_key(
                                ImageCacheKind::Jpeg,
                                bytes,
                                interpolate_images,
                                &mut image_ptr_keys,
                            );
                            image_cache
                                .entry(key)
                                .or_insert_with(|| {
                                    decode_raster_image(
                                        ImageCacheKind::Jpeg,
                                        bytes,
                                        interpolate_images,
                                    )
                                })
                                .as_ref()
                                .map(|img| DecodedMedia::Raster(img.clone()))
                        }
                        ImageSource::Webp(bytes) => {
                            let key = resolve_image_cache_key(
                                ImageCacheKind::Webp,
                                bytes,
                                interpolate_images,
                                &mut image_ptr_keys,
                            );
                            image_cache
                                .entry(key)
                                .or_insert_with(|| {
                                    decode_raster_image(
                                        ImageCacheKind::Webp,
                                        bytes,
                                        interpolate_images,
                                    )
                                })
                                .as_ref()
                                .map(|img| DecodedMedia::Raster(img.clone()))
                        }
                        ImageSource::Svg(bytes) => {
                            let resolved = resolve_svg_fontdb(metadata, &mut custom_svg_fontdb);
                            let key =
                                resolve_svg_cache_key(bytes, resolved.identity, &mut svg_ptr_keys);
                            svg_cache
                                .entry(key)
                                .or_insert_with(|| decode_svg_tree(bytes, resolved))
                                .as_ref()
                                .map(|tree| DecodedMedia::Svg(tree))
                        }
                    };
                    let Some(media) = decoded else {
                        continue;
                    };

                    if tagging_enabled {
                        match *tag {
                            FragmentTag::Artifact(kind) => {
                                let krect = KrillaRect::from_xywh(
                                    rect.x.raw(),
                                    rect.y.raw(),
                                    rect.width.raw(),
                                    rect.height.raw(),
                                );
                                surface.start_tagged(make_artifact_content_tag(
                                    FragmentTag::Artifact(kind),
                                    krect,
                                ));
                            }
                            FragmentTag::Struct(sid) => {
                                let ident = surface.start_tagged(ContentTag::Other);
                                tag_collector.push_content(Some(sid), ident);
                            }
                            FragmentTag::None => {
                                let ident = surface.start_tagged(ContentTag::Other);
                                tag_collector.push_content(None, ident);
                            }
                        }
                    }

                    let mut pushed_clip = false;
                    if let Some(clip) = clip_rect.as_deref() {
                        if let Some(kclip) = KrillaRect::from_xywh(
                            clip.x.raw(),
                            clip.y.raw(),
                            clip.width.raw(),
                            clip.height.raw(),
                        ) {
                            let mut pb = PathBuilder::new();
                            pb.push_rect(kclip);
                            if let Some(clip_path) = pb.finish() {
                                surface.push_clip_path(&clip_path, &FillRule::NonZero);
                                pushed_clip = true;
                            }
                        } else if let Some((path, rule)) = empty_clip_path() {
                            // Zero-size or invalid clip rect must clip everything out.
                            surface.push_clip_path(&path, &rule);
                            pushed_clip = true;
                        }
                    }

                    let translate = Transform::from_translate(rect.x.raw(), rect.y.raw());
                    surface.push_transform(&translate);

                    match media {
                        DecodedMedia::Raster(image) => {
                            surface.draw_image(image, size);
                        }
                        DecodedMedia::Svg(tree) => {
                            let _ = surface.draw_svg(tree, size, SvgSettings::default());
                        }
                    }

                    surface.pop();
                    if pushed_clip {
                        surface.pop();
                    }

                    if tagging_enabled {
                        surface.end_tagged();
                    }
                }
                DrawCommand::PushClip { rect, radii } => {
                    if let Some(path) = build_box_path(*rect, *radii) {
                        surface.push_clip_path(&path, &FillRule::NonZero);
                        state_stack.push((GraphicsStateKind::Clip, true));
                    } else if let Some((path, rule)) = empty_clip_path() {
                        surface.push_clip_path(&path, &rule);
                        state_stack.push((GraphicsStateKind::Clip, true));
                    } else {
                        state_stack.push((GraphicsStateKind::Clip, false));
                    }
                }
                DrawCommand::PushClipPath { rect, shape } => {
                    if let Some((path, rule)) = build_clip_path(*rect, shape) {
                        surface.push_clip_path(&path, &rule);
                        state_stack.push((GraphicsStateKind::Clip, true));
                    } else if let Some((path, rule)) = empty_clip_path() {
                        surface.push_clip_path(&path, &rule);
                        state_stack.push((GraphicsStateKind::Clip, true));
                    } else {
                        state_stack.push((GraphicsStateKind::Clip, false));
                    }
                }
                DrawCommand::PushClipOut {
                    bounds,
                    hole_rect,
                    hole_radii,
                } => {
                    if let Some(path) =
                        build_ring_path(*bounds, CornerRadii::default(), *hole_rect, *hole_radii)
                    {
                        surface.push_clip_path(&path, &FillRule::EvenOdd);
                        state_stack.push((GraphicsStateKind::Clip, true));
                    } else if let Some((path, rule)) = empty_clip_path() {
                        surface.push_clip_path(&path, &rule);
                        state_stack.push((GraphicsStateKind::Clip, true));
                    } else {
                        state_stack.push((GraphicsStateKind::Clip, false));
                    }
                }
                DrawCommand::PopClip => {
                    if pop_graphics_state(&mut state_stack, GraphicsStateKind::Clip) {
                        surface.pop();
                    }
                }
                DrawCommand::PushOpacity(o) => {
                    let clamped = if o.is_finite() {
                        o.clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    if clamped < 1.0 {
                        let norm = NormalizedF32::new(clamped).unwrap_or(NormalizedF32::ONE);
                        surface.push_opacity(norm);
                        state_stack.push((GraphicsStateKind::Opacity, true));
                    } else {
                        state_stack.push((GraphicsStateKind::Opacity, false));
                    }
                }
                DrawCommand::PopOpacity => {
                    if pop_graphics_state(&mut state_stack, GraphicsStateKind::Opacity) {
                        surface.pop();
                    }
                }
                DrawCommand::PushBlendMode(mode) => {
                    if *mode == MixBlendMode::Normal {
                        state_stack.push((GraphicsStateKind::BlendMode, false));
                    } else {
                        surface.push_blend_mode(map_blend_mode(*mode));
                        state_stack.push((GraphicsStateKind::BlendMode, true));
                    }
                }
                DrawCommand::PopBlendMode => {
                    if pop_graphics_state(&mut state_stack, GraphicsStateKind::BlendMode) {
                        surface.pop();
                    }
                }
                DrawCommand::PushTransform(m) => {
                    let det = m[0] * m[3] - m[1] * m[2];
                    if m.iter().all(|v| v.is_finite()) && det.is_finite() {
                        if det.abs() <= 1e-12 {
                            // Singular transform (e.g. `scale(0)`): avoid emitting a singular PDF
                            // `cm` matrix; clip out the collapsed subtree instead so `PopTransform`
                            // unwinds cleanly via `surface.pop()`.
                            if let Some((path, rule)) = empty_clip_path() {
                                surface.push_clip_path(&path, &rule);
                                state_stack.push((GraphicsStateKind::Transform, true));
                            } else {
                                state_stack.push((GraphicsStateKind::Transform, false));
                            }
                        } else {
                            let tf = Transform::from_row(m[0], m[1], m[2], m[3], m[4], m[5]);
                            surface.push_transform(&tf);
                            state_stack.push((GraphicsStateKind::Transform, true));
                        }
                    } else {
                        state_stack.push((GraphicsStateKind::Transform, false));
                    }
                }
                DrawCommand::PopTransform => {
                    if pop_graphics_state(&mut state_stack, GraphicsStateKind::Transform) {
                        surface.pop();
                    }
                }
            }
        }

        // Defensively unwind any unmatched state pushes in strict LIFO order.
        while let Some((_, pushed)) = state_stack.pop() {
            if pushed {
                surface.pop();
            }
        }

        surface.finish();

        // Emit clickable link annotations on this page.
        for link in &page_dl.links {
            let Some(krect) = KrillaRect::from_xywh(
                link.rect.x.raw(),
                link.rect.y.raw(),
                link.rect.width.raw(),
                link.rect.height.raw(),
            ) else {
                continue;
            };
            let target = match &link.target {
                LinkTarget::Uri(uri) => Target::Action(LinkAction::new(uri.clone()).into()),
                LinkTarget::Internal {
                    page_index, x, y, ..
                } => {
                    if *page_index >= page_count {
                        continue;
                    }
                    let (ox, oy) = page_trim_offset(&pages[*page_index]);
                    Target::Destination(
                        XyzDestination::new(
                            *page_index,
                            Point::from_xy(x.raw() + ox, y.raw() + oy),
                        )
                        .into(),
                    )
                }
            };
            let alt_text = link.alt_text.clone().filter(|s| !s.is_empty()).or_else(|| {
                if tagging_enabled {
                    Some(match &link.target {
                        LinkTarget::Uri(uri) => uri.clone(),
                        LinkTarget::Internal {
                            anchor: Some(name), ..
                        } => format!("Jump to {name}"),
                        LinkTarget::Internal { page_index, .. } => {
                            format!("Jump to page {}", page_index + 1)
                        }
                    })
                } else {
                    None
                }
            });
            let annot = Annotation::new_link(KrillaLinkAnnotation::new(krect, target), alt_text);
            if tagging_enabled {
                let annot_ident = page.add_tagged_annotation(annot);
                tag_collector.push_annotation(link.struct_node, annot_ident);
            } else {
                page.add_annotation(annot);
            }
        }

        page.finish();
    }

    // Register unique PDF Named Destinations for HTML element `id="..."` anchors.
    let mut seen_anchors = HashSet::new();
    for anchor in &metadata.anchors {
        if anchor.page_index < page_count && seen_anchors.insert(anchor.name.as_str()) {
            let (ox, oy) = page_trim_offset(&pages[anchor.page_index]);
            let dest = NamedDestination::new(
                anchor.name.clone(),
                XyzDestination::new(
                    anchor.page_index,
                    Point::from_xy(anchor.x.raw() + ox, anchor.y.raw() + oy),
                ),
            );
            let _ = document.register_named_destination(dest);
        }
    }

    // Build hierarchical PDF outline (bookmarks) from document-order heading levels.
    if let Some(outline) = build_pdf_outline(&metadata.bookmarks, pages) {
        document.set_outline(outline);
    } else if metadata.standard.is_pdf_ua() {
        document.set_outline(Outline::new());
    }

    // Attach logical structure tree when tagging is enabled.
    if tagging_enabled {
        let doc_lang = metadata
            .document_metadata
            .language
            .clone()
            .or_else(|| metadata.struct_tree.lang.clone());
        let tag_tree = build_krilla_tag_tree(&metadata.struct_tree, &tag_collector, doc_lang);
        document.set_tag_tree(tag_tree);
    }

    // Embed file attachments (`/EmbeddedFiles` and PDF/A-3 `/AF`).
    for att in &metadata.attachments {
        let filename = att.filename.trim();
        if filename.is_empty() {
            return Err(PdfError::Validation(vec![String::from(
                "embedded file attachment has an empty filename",
            )]));
        }
        let mime_type = match att
            .mime_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => match MimeType::new(raw) {
                Some(parsed) => Some(parsed),
                None => {
                    return Err(PdfError::Validation(vec![format!(
                        "invalid MIME type {raw:?} for attachment {filename:?}"
                    )]));
                }
            },
            None => None,
        };
        let modification_date = att
            .modification_date
            .or(effective_creation_date)
            .map(PdfDateTime::to_krilla);
        let shared_data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(Arc::clone(&att.data));
        let embedded = EmbeddedFile {
            path: filename.to_owned(),
            mime_type,
            description: att
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            association_kind: att.relationship.to_krilla(),
            data: Data::from(shared_data),
            modification_date,
            compress: att.compress,
            location: None,
        };
        if document.embed_file(embedded).is_none() {
            return Err(PdfError::Validation(vec![format!(
                "duplicate embedded file attachment filename {filename:?}"
            )]));
        }
    }

    document.finish().map_err(map_krilla_error)
}

const fn map_blend_mode(mode: MixBlendMode) -> KrillaBlendMode {
    match mode {
        MixBlendMode::Normal => KrillaBlendMode::Normal,
        MixBlendMode::Multiply => KrillaBlendMode::Multiply,
        MixBlendMode::Screen => KrillaBlendMode::Screen,
        MixBlendMode::Overlay => KrillaBlendMode::Overlay,
        MixBlendMode::Darken => KrillaBlendMode::Darken,
        MixBlendMode::Lighten => KrillaBlendMode::Lighten,
        MixBlendMode::ColorDodge => KrillaBlendMode::ColorDodge,
        MixBlendMode::ColorBurn => KrillaBlendMode::ColorBurn,
        MixBlendMode::HardLight => KrillaBlendMode::HardLight,
        MixBlendMode::SoftLight => KrillaBlendMode::SoftLight,
        MixBlendMode::Difference => KrillaBlendMode::Difference,
        MixBlendMode::Exclusion => KrillaBlendMode::Exclusion,
        MixBlendMode::Hue => KrillaBlendMode::Hue,
        MixBlendMode::Saturation => KrillaBlendMode::Saturation,
        MixBlendMode::Color => KrillaBlendMode::Color,
        MixBlendMode::Luminosity => KrillaBlendMode::Luminosity,
    }
}

fn build_krilla_metadata(
    metadata: &PdfDocumentMetadata,
    emit_xmp: bool,
    creation_date: Option<PdfDateTime>,
) -> Option<Metadata> {
    let doc = &metadata.document_metadata;
    let title = doc
        .title
        .as_deref()
        .or(metadata.title.as_deref())
        .filter(|s| !s.is_empty());
    let has_any = title.is_some()
        || doc.description.is_some()
        || !doc.authors.is_empty()
        || !doc.keywords.is_empty()
        || doc.language.is_some()
        || doc.creator.is_some()
        || doc.text_direction.is_some()
        || creation_date.is_some()
        || emit_xmp;

    if !has_any {
        return None;
    }

    let mut meta = Metadata::new().producer(String::from("Pagedom"));
    if let Some(t) = title {
        meta = meta.title(t.to_owned());
    }
    if let Some(desc) = &doc.description
        && !desc.is_empty()
    {
        meta = meta.description(desc.clone());
    }
    if !doc.authors.is_empty() {
        meta = meta.authors(doc.authors.clone());
    }
    if !doc.keywords.is_empty() {
        meta = meta.keywords(doc.keywords.clone());
    }
    if let Some(lang) = &doc.language
        && !lang.is_empty()
    {
        meta = meta.language(lang.clone());
    }
    if let Some(creator) = &doc.creator
        && !creator.is_empty()
    {
        meta = meta.creator(creator.clone());
    } else if emit_xmp {
        meta = meta.creator(String::from("Pagedom"));
    }
    if let Some(date) = creation_date {
        meta = meta.creation_date(date.to_krilla());
    }
    if let Some(dir) = doc.text_direction {
        meta = meta.text_direction(match dir {
            LayoutTextDirection::LeftToRight => KrillaTextDirection::LeftToRight,
            LayoutTextDirection::RightToLeft => KrillaTextDirection::RightToLeft,
        });
    }
    Some(meta)
}

fn map_krilla_error(err: KrillaError) -> PdfError {
    match err {
        KrillaError::Validation(errors) => {
            let messages = errors
                .into_iter()
                .map(|(v, _)| format_validation_error(&v))
                .collect();
            PdfError::Validation(messages)
        }
        other => PdfError::Serialization(format!("{other}")),
    }
}

fn format_validation_error(err: &ValidationError) -> String {
    match err {
        ValidationError::NoDocumentTitle => {
            String::from("missing document title (<title> or metadata.title)")
        }
        ValidationError::NoDocumentLanguage => {
            String::from("missing document language (<html lang=\"...\"> or metadata.language)")
        }
        ValidationError::MissingAltText(_) => {
            String::from("figure or formula is missing alternate text (alt/aria-label/<title>)")
        }
        ValidationError::MissingHeadingTitle => String::from("heading is missing a title"),
        ValidationError::MissingDocumentOutline => String::from("document outline is missing"),
        ValidationError::MissingAnnotationAltText(_) => {
            String::from("link annotation is missing alternate text")
        }
        ValidationError::MissingTagging => String::from("document structure tagging is missing"),
        ValidationError::ContainsNotDefGlyph(_, _, text) => {
            format!("font is missing glyph (.notdef) for text {text:?}")
        }
        ValidationError::NoCodepointMapping(_, _, _) => {
            String::from("glyph has no Unicode codepoint mapping")
        }
        ValidationError::InvalidCodepointMapping(_, _, ch, _) => {
            format!(
                "glyph maps to forbidden Unicode codepoint U+{:04X}",
                *ch as u32
            )
        }
        ValidationError::UnicodePrivateArea(_, _, ch, _) => {
            format!(
                "glyph maps to Unicode private-use area codepoint U+{:04X} (forbidden by PDF/A-2a/3a/4)",
                *ch as u32
            )
        }
        ValidationError::MissingCMYKProfile => {
            String::from("CMYK color used without a CMYK ICC profile (required by PDF/A)")
        }
        ValidationError::RestrictedLicense(_) => {
            String::from("font license forbids embedding for universal accessibility")
        }
        ValidationError::MissingDocumentDate => {
            String::from("document is missing a creation date (required by PDF/A)")
        }
        ValidationError::ImageInterpolation(_) => {
            String::from("image interpolation is forbidden by PDF/A")
        }
        ValidationError::EmbeddedFile(EmbedError::Existence, _) => String::from(
            "embedded file attachments are forbidden by the selected PDF standard (use PDF/A-3b, PDF/A-3a, PDF/A-4f, or PDF/A-4e)",
        ),
        ValidationError::EmbeddedFile(EmbedError::MissingDate, _) => {
            String::from("embedded file attachment is missing a modification date")
        }
        ValidationError::EmbeddedFile(EmbedError::MissingDescription, _) => {
            String::from("embedded file attachment is missing a human-readable description")
        }
        ValidationError::EmbeddedFile(EmbedError::MissingMimeType, _) => {
            String::from("embedded file attachment is missing a MIME type")
        }
        other => format!("{other:?}"),
    }
}

fn map_artifact_kind_non_bg(kind: ArtifactKind) -> ArtifactType {
    match kind {
        ArtifactKind::Header => ArtifactType::Header,
        ArtifactKind::Footer => ArtifactType::Footer,
        ArtifactKind::PageNumber => ArtifactType::PageNumber,
        ArtifactKind::PaginationOther => ArtifactType::PaginationOther,
        ArtifactKind::Layout | ArtifactKind::Background => ArtifactType::Layout,
    }
}

fn make_artifact_content_tag(tag: FragmentTag, bbox: Option<KrillaRect>) -> ContentTag<'static> {
    let artifact = match tag {
        FragmentTag::Artifact(ArtifactKind::Background) => match bbox {
            Some(rect) => Artifact::new(ArtifactType::Background, Some(rect)),
            None => Artifact::with_kind(ArtifactType::Layout),
        },
        FragmentTag::Artifact(kind) => Artifact::with_kind(map_artifact_kind_non_bg(kind)),
        FragmentTag::Struct(_) | FragmentTag::None => Artifact::with_kind(ArtifactType::Layout),
    };
    ContentTag::Artifact(artifact)
}

/// Collects `krilla` content MCID & annotation `Identifier`s emitted across all pages
/// while preserving exact paint/reading sequence numbers.
struct TagLeafCollector {
    next_seq: u64,
    content_leaves: Vec<Vec<(u64, Identifier)>>,
    annot_leaves: Vec<Vec<(u64, Identifier)>>,
    orphan_content: Vec<(u64, Identifier)>,
    orphan_annots: Vec<(u64, Identifier)>,
}

impl TagLeafCollector {
    fn new(enabled: bool, struct_node_count: usize) -> Self {
        if !enabled {
            return Self {
                next_seq: 0,
                content_leaves: Vec::new(),
                annot_leaves: Vec::new(),
                orphan_content: Vec::new(),
                orphan_annots: Vec::new(),
            };
        }
        Self {
            next_seq: 1,
            content_leaves: vec![Vec::new(); struct_node_count],
            annot_leaves: vec![Vec::new(); struct_node_count],
            orphan_content: Vec::new(),
            orphan_annots: Vec::new(),
        }
    }

    fn push_content(&mut self, sid: Option<StructNodeId>, ident: Identifier) {
        let seq = self.next_seq;
        self.next_seq += 1;
        if let Some(id) = sid
            && let Some(slot) = self.content_leaves.get_mut(id.index())
        {
            slot.push((seq, ident));
        } else {
            self.orphan_content.push((seq, ident));
        }
    }

    fn push_annotation(&mut self, sid: Option<StructNodeId>, ident: Identifier) {
        let seq = self.next_seq;
        self.next_seq += 1;
        if let Some(id) = sid
            && let Some(slot) = self.annot_leaves.get_mut(id.index())
        {
            slot.push((seq, ident));
        } else {
            self.orphan_annots.push((seq, ident));
        }
    }
}

fn build_krilla_tag_tree(
    struct_tree: &StructTree,
    collector: &TagLeafCollector,
    doc_lang: Option<String>,
) -> TagTree {
    let mut tree = TagTree::new().with_lang(doc_lang.filter(|l| !l.is_empty()));
    let n = struct_tree.nodes.len();
    let mut reachable = vec![false; n];

    if let Some(root_id) = struct_tree.root() {
        // Pass 1: mark every reachable structure node that has at least one descendant leaf identifier.
        let mut has_content = vec![false; n];
        mark_surviving_nodes(
            struct_tree,
            collector,
            root_id,
            &mut reachable,
            &mut has_content,
        );

        // Collect unique surviving element IDs so `TH`/`TD` `headers="..."` only references
        // `TagId`s that actually appear in the serialized tree (and never duplicates an ID).
        let mut seen_ids: HashSet<&str> = HashSet::new();
        let mut assign_id = vec![false; n];
        for (idx, node) in struct_tree.nodes.iter().enumerate() {
            if has_content[idx]
                && let Some(raw_id) = node.id.as_deref()
                && !raw_id.is_empty()
                && seen_ids.insert(raw_id)
            {
                assign_id[idx] = true;
            }
        }

        // Pass 2: assemble root children directly into `TagTree` (krilla already wraps the root
        // in a `Document` structure element).
        let mut visited_emit = vec![false; n];
        let root_children = build_node_children(
            struct_tree,
            collector,
            root_id,
            &has_content,
            &assign_id,
            &seen_ids,
            &mut visited_emit,
        );
        for (_, _, child) in root_children {
            tree.push(child);
        }
    }

    // Attach any untagged, orphan, or detached-node leaves/annotations so every emitted
    // `Identifier` has exactly one parent in the tag tree (preserving deterministic `seq` order).
    let mut extra_content: Vec<(u64, Identifier)> = collector.orphan_content.clone();
    let mut extra_annots: Vec<(u64, Identifier)> = collector.orphan_annots.clone();
    for (idx, &is_reachable) in reachable.iter().enumerate() {
        if !is_reachable {
            if let Some(c) = collector.content_leaves.get(idx) {
                extra_content.extend_from_slice(c);
            }
            if let Some(a) = collector.annot_leaves.get(idx) {
                extra_annots.extend_from_slice(a);
            }
        }
    }
    extra_content.sort_by_key(|(seq, _)| *seq);
    extra_annots.sort_by_key(|(seq, _)| *seq);
    for (_, ident) in extra_content {
        let mut p = TagGroup::new(KrillaTag::P);
        p.push(ident);
        tree.push(p);
    }
    for (_, annot_ident) in extra_annots {
        let mut link = TagGroup::new(KrillaTag::Link);
        link.push(annot_ident);
        tree.push(link);
    }

    tree
}

fn mark_surviving_nodes(
    struct_tree: &StructTree,
    collector: &TagLeafCollector,
    node_id: StructNodeId,
    reachable: &mut [bool],
    has_content: &mut [bool],
) -> bool {
    let idx = node_id.index();
    let Some(node) = struct_tree.get(node_id) else {
        return false;
    };
    if reachable[idx] {
        // Guard against cycles in malformed structure trees.
        return has_content[idx];
    }
    reachable[idx] = true;
    let mut alive =
        !collector.content_leaves[idx].is_empty() || !collector.annot_leaves[idx].is_empty();
    for &child_id in &node.children {
        if mark_surviving_nodes(struct_tree, collector, child_id, reachable, has_content) {
            alive = true;
        }
    }
    has_content[idx] = alive;
    alive
}

#[allow(clippy::too_many_arguments)]
fn build_node_children(
    struct_tree: &StructTree,
    collector: &TagLeafCollector,
    node_id: StructNodeId,
    has_content: &[bool],
    assign_id: &[bool],
    valid_ids: &HashSet<&str>,
    visited_emit: &mut [bool],
) -> Vec<(u64, bool, TagNode)> {
    let idx = node_id.index();
    let Some(node) = struct_tree.get(node_id) else {
        return Vec::new();
    };
    if visited_emit[idx] {
        return Vec::new();
    }
    visited_emit[idx] = true;

    let mut ordered: Vec<(u64, bool, TagNode)> = Vec::new();

    // Link annotations keep their real `seq` for parent ordering while carrying `is_annot = true`
    // so they appear first inside their owning `Link` group per krilla/PDF/UA best practice.
    for &(seq, annot_id) in &collector.annot_leaves[idx] {
        ordered.push((seq, true, TagNode::Leaf(annot_id)));
    }

    // Direct content MCIDs owned by this node.
    for &(seq, ident) in &collector.content_leaves[idx] {
        ordered.push((seq, false, TagNode::Leaf(ident)));
    }

    // Surviving semantic child groups.
    for &child_id in &node.children {
        let cidx = child_id.index();
        if cidx >= has_content.len() || !has_content[cidx] || visited_emit[cidx] {
            continue;
        }
        if let Some((min_seq, group)) = build_tag_group(
            struct_tree,
            collector,
            child_id,
            has_content,
            assign_id,
            valid_ids,
            visited_emit,
        ) {
            ordered.push((min_seq, false, TagNode::Group(group)));
        }
    }

    ordered.sort_by_key(|(seq, is_annot, _)| (!*is_annot, *seq));
    ordered
}

#[allow(clippy::too_many_arguments)]
fn build_tag_group(
    struct_tree: &StructTree,
    collector: &TagLeafCollector,
    node_id: StructNodeId,
    has_content: &[bool],
    assign_id: &[bool],
    valid_ids: &HashSet<&str>,
    visited_emit: &mut [bool],
) -> Option<(u64, TagGroup)> {
    let idx = node_id.index();
    let node = struct_tree.get(node_id)?;
    let children = build_node_children(
        struct_tree,
        collector,
        node_id,
        has_content,
        assign_id,
        valid_ids,
        visited_emit,
    );
    if children.is_empty() {
        return None;
    }

    // Sort key in parent: earliest sequence number among annotations & content (both use `>= 1`
    // monotonic `seq`, so annotation-only `Link` elements preserve their true reading position).
    let min_seq = children.iter().map(|(seq, _, _)| *seq).min().unwrap_or(0);

    let mut tag_kind = build_krilla_tag_kind(node, valid_ids);
    if assign_id[idx]
        && let Some(raw_id) = node.id.as_deref()
    {
        tag_kind.set_id(Some(TagId::from(raw_id.as_bytes().iter().copied())));
    }
    if let Some(lang) = &node.lang
        && !lang.is_empty()
    {
        tag_kind.set_lang(Some(lang.clone()));
    }
    if let Some(expanded) = &node.expanded
        && !expanded.is_empty()
    {
        tag_kind.set_expanded(Some(expanded.clone()));
    }
    if let Some(actual) = &node.actual_text
        && !actual.is_empty()
    {
        tag_kind.set_actual_text(Some(actual.clone()));
    }
    // `Figure` already receives `alt_text` in its constructor; apply `aria-label` to others.
    if !matches!(node.role, StructRole::Figure)
        && let Some(alt) = &node.alt_text
        && !alt.is_empty()
    {
        tag_kind.set_alt_text(Some(alt.clone()));
    }

    let mut group = TagGroup::new(tag_kind);
    for (_, _, child) in children {
        group.push(child);
    }
    Some((min_seq, group))
}

fn build_krilla_tag_kind(node: &pagedom_layout::StructNode, valid_ids: &HashSet<&str>) -> TagKind {
    match &node.role {
        StructRole::Document | StructRole::Div => KrillaTag::Div.into(),
        StructRole::Part => KrillaTag::Part.into(),
        StructRole::Article => KrillaTag::Article.into(),
        StructRole::Section => KrillaTag::Section.into(),
        StructRole::Heading { level, title } => {
            let nz = NonZeroU16::new(u16::from((*level).clamp(1, 6))).unwrap_or(NonZeroU16::MIN);
            let title_opt = (!title.is_empty()).then(|| title.clone());
            KrillaTag::Hn(nz, title_opt).into()
        }
        StructRole::Paragraph => KrillaTag::P.into(),
        StructRole::BlockQuote => KrillaTag::BlockQuote.into(),
        StructRole::Caption => KrillaTag::Caption.into(),
        StructRole::List { numbering } => KrillaTag::L(map_list_numbering(*numbering)).into(),
        StructRole::ListItem => KrillaTag::LI.into(),
        StructRole::ListLabel => KrillaTag::Lbl.into(),
        StructRole::ListBody => KrillaTag::LBody.into(),
        StructRole::Table { summary } => KrillaTag::Table.with_summary(summary.clone()).into(),
        StructRole::THead => KrillaTag::THead.into(),
        StructRole::TBody => KrillaTag::TBody.into(),
        StructRole::TFoot => KrillaTag::TFoot.into(),
        StructRole::TR => KrillaTag::TR.into(),
        StructRole::TH {
            scope,
            col_span,
            row_span,
            headers,
        } => {
            let mut tag = KrillaTag::TH(map_th_scope(*scope));
            if *col_span > 1 {
                tag = tag.with_col_span(NonZeroU32::new(*col_span));
            }
            if *row_span > 1 {
                tag = tag.with_row_span(NonZeroU32::new(*row_span));
            }
            let valid_refs = collect_valid_header_ids(headers, valid_ids);
            if !valid_refs.is_empty() {
                tag = tag.with_headers(Some(valid_refs));
            }
            tag.into()
        }
        StructRole::TD {
            col_span,
            row_span,
            headers,
        } => {
            let mut tag = KrillaTag::TD;
            if *col_span > 1 {
                tag = tag.with_col_span(NonZeroU32::new(*col_span));
            }
            if *row_span > 1 {
                tag = tag.with_row_span(NonZeroU32::new(*row_span));
            }
            let valid_refs = collect_valid_header_ids(headers, valid_ids);
            if !valid_refs.is_empty() {
                tag = tag.with_headers(Some(valid_refs));
            }
            tag.into()
        }
        StructRole::Figure => KrillaTag::Figure(node.alt_text.clone()).into(),
        StructRole::Code => KrillaTag::Code.into(),
        StructRole::InlineQuote => KrillaTag::InlineQuote.into(),
        StructRole::Strong => KrillaTag::Strong.into(),
        StructRole::Em => KrillaTag::Em.into(),
        StructRole::Span => KrillaTag::Span.into(),
        StructRole::Link { .. } => KrillaTag::Link.into(),
    }
}

fn collect_valid_header_ids(headers: &[String], valid_ids: &HashSet<&str>) -> Vec<TagId> {
    headers
        .iter()
        .filter(|h| valid_ids.contains(h.as_str()))
        .map(|h| TagId::from(h.as_bytes().iter().copied()))
        .collect()
}

const fn map_list_numbering(n: LayoutListNumbering) -> KrillaListNumbering {
    match n {
        LayoutListNumbering::None => KrillaListNumbering::None,
        LayoutListNumbering::Disc => KrillaListNumbering::Disc,
        LayoutListNumbering::Circle => KrillaListNumbering::Circle,
        LayoutListNumbering::Square => KrillaListNumbering::Square,
        LayoutListNumbering::Decimal => KrillaListNumbering::Decimal,
        LayoutListNumbering::LowerRoman => KrillaListNumbering::LowerRoman,
        LayoutListNumbering::UpperRoman => KrillaListNumbering::UpperRoman,
        LayoutListNumbering::LowerAlpha => KrillaListNumbering::LowerAlpha,
        LayoutListNumbering::UpperAlpha => KrillaListNumbering::UpperAlpha,
    }
}

const fn map_th_scope(s: LayoutTableHeaderScope) -> KrillaTableHeaderScope {
    match s {
        LayoutTableHeaderScope::Row => KrillaTableHeaderScope::Row,
        LayoutTableHeaderScope::Column => KrillaTableHeaderScope::Column,
        LayoutTableHeaderScope::Both => KrillaTableHeaderScope::Both,
    }
}

fn page_trim_offset(page: &PageDisplayList) -> (f32, f32) {
    match page.trim_box {
        Some(tb) => (tb.x.raw(), tb.y.raw()),
        None => (0.0, 0.0),
    }
}

fn build_pdf_outline(bookmarks: &[BookmarkItem], pages: &[PageDisplayList]) -> Option<Outline> {
    let mut outline = Outline::new();
    let mut stack: Vec<(u8, OutlineNode)> = Vec::new();
    let mut count = 0_usize;

    for bm in bookmarks {
        if bm.page_index >= pages.len() || bm.title.is_empty() {
            continue;
        }
        let (ox, oy) = page_trim_offset(&pages[bm.page_index]);
        let dest = XyzDestination::new(
            bm.page_index,
            Point::from_xy(bm.x.raw() + ox, bm.y.raw() + oy),
        );
        let node = OutlineNode::new(bm.title.clone(), dest).with_open(bm.open);

        while let Some(&(top_level, _)) = stack.last() {
            if top_level < bm.level {
                break;
            }
            let Some((_, finished)) = stack.pop() else {
                break;
            };
            if let Some((_, parent)) = stack.last_mut() {
                parent.push_child(finished);
            } else {
                outline.push_child(finished);
            }
        }

        stack.push((bm.level, node));
        count += 1;
    }

    while let Some((_, finished)) = stack.pop() {
        if let Some((_, parent)) = stack.last_mut() {
            parent.push_child(finished);
        } else {
            outline.push_child(finished);
        }
    }

    if count > 0 { Some(outline) } else { None }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for chunk in bytes.chunks(8) {
        let mut word = 0_u64;
        for (i, &b) in chunk.iter().enumerate() {
            word |= u64::from(b) << (i * 8);
        }
        hash ^= word;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash ^= bytes.len() as u64;
    hash.wrapping_mul(0x0100_0000_01b3)
}

fn resolve_krilla_font(
    font_ref: &FontRef,
    blob_hashes: &mut HashMap<u64, u64>,
    static_cache: &mut HashMap<(u64, u32), Font>,
    cache: &mut HashMap<FontCacheKey, Font>,
) -> Result<Font, PdfError> {
    // Fast path for non-variable fonts (avoids allocating `Vec` for cache key on every glyph run).
    if font_ref.variations.is_empty()
        && let Some(existing) = static_cache.get(&(font_ref.id, font_ref.index))
    {
        return Ok(existing.clone());
    }

    // Deduplicate identical font files loaded across independent worker FontContexts by content hash.
    let content_hash = *blob_hashes
        .entry(font_ref.id)
        .or_insert_with(|| fnv1a_64(font_ref.data.as_ref().as_ref()));

    let key: FontCacheKey = (
        content_hash,
        font_ref.index,
        FontVariationsKey::from_slice(&font_ref.variations),
    );

    if let Some(existing) = cache.get(&key) {
        if font_ref.variations.is_empty() {
            static_cache.insert((font_ref.id, font_ref.index), existing.clone());
        }
        return Ok(existing.clone());
    }

    let data = Data::from(Arc::clone(&font_ref.data));
    let vars: Vec<(Tag, f32)> = font_ref
        .variations
        .iter()
        .map(|(tag, val)| (Tag::new(tag), *val))
        .collect();

    let font = Font::new_variable(data, font_ref.index, &vars).ok_or(PdfError::FontLoadFailed {
        font_id: font_ref.id,
        index: font_ref.index,
    })?;

    if font_ref.variations.is_empty() {
        static_cache.insert((font_ref.id, font_ref.index), font.clone());
    }
    cache.insert(key, font.clone());
    Ok(font)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ImageCacheKind {
    Png,
    Jpeg,
    Webp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ImageCacheKey {
    kind: ImageCacheKind,
    len: usize,
    hash: u128,
    interpolate: bool,
}

impl ImageCacheKey {
    fn new(kind: ImageCacheKind, bytes: &[u8], interpolate: bool) -> Self {
        Self {
            kind,
            len: bytes.len(),
            hash: fnv1a_128(bytes),
            interpolate,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SvgCacheKey {
    len: usize,
    hash: u128,
    db_identity: u64,
}

impl SvgCacheKey {
    fn new(bytes: &[u8], db_identity: u64) -> Self {
        Self {
            len: bytes.len(),
            hash: fnv1a_128(bytes),
            db_identity,
        }
    }
}

/// Resolves a content-addressed [`ImageCacheKey`] with an O(1) pointer fast path per
/// `Arc<Vec<u8>>` buffer so tiled backgrounds and repeated logos hash each buffer once
/// while still deduplicating identical content across distinct allocations.
fn resolve_image_cache_key(
    kind: ImageCacheKind,
    bytes: &Arc<Vec<u8>>,
    interpolate: bool,
    ptr_keys: &mut HashMap<(ImageCacheKind, usize), ImageCacheKey>,
) -> ImageCacheKey {
    let ptr = Arc::as_ptr(bytes) as usize;
    *ptr_keys
        .entry((kind, ptr))
        .or_insert_with(|| ImageCacheKey::new(kind, bytes, interpolate))
}

/// Resolves a content-addressed [`SvgCacheKey`] with an O(1) pointer fast path per
/// `Arc<Vec<u8>>` buffer.
fn resolve_svg_cache_key(
    bytes: &Arc<Vec<u8>>,
    db_identity: u64,
    ptr_keys: &mut HashMap<usize, SvgCacheKey>,
) -> SvgCacheKey {
    let ptr = Arc::as_ptr(bytes) as usize;
    *ptr_keys
        .entry(ptr)
        .or_insert_with(|| SvgCacheKey::new(bytes, db_identity))
}

fn decode_raster_image(
    kind: ImageCacheKind,
    bytes: &Arc<Vec<u8>>,
    interpolate: bool,
) -> Option<KrillaImage> {
    let data = Data::from(Arc::clone(bytes));
    match kind {
        ImageCacheKind::Png => KrillaImage::from_png(data, interpolate).ok(),
        ImageCacheKind::Jpeg => KrillaImage::from_jpeg(data, interpolate).ok(),
        ImageCacheKind::Webp => KrillaImage::from_webp(data, interpolate).ok(),
    }
}

fn decode_svg_tree(bytes: &[u8], resolved: &ResolvedSvgFontDb) -> Option<Arc<usvg::Tree>> {
    let opts = usvg::Options {
        fontdb: Arc::clone(&resolved.db),
        ..usvg::Options::default()
    };
    let rewritten = if resolved.aliases.is_empty() {
        None
    } else {
        rewrite_svg_font_family_aliases(bytes, &resolved.aliases)
    };
    let parse_bytes = rewritten.as_deref().unwrap_or(bytes);
    usvg::Tree::from_data(parse_bytes, &opts).ok().map(Arc::new)
}

/// Collects unique raster images and inline SVGs across all pages and decodes them in
/// parallel via Rayon before the sequential `krilla::Document` emission loop, preserving
/// 100% deterministic PDF object ordering.
#[cfg(feature = "parallel")]
#[allow(clippy::too_many_arguments)]
fn predecode_media_parallel(
    pages: &[PageDisplayList],
    metadata: &PdfDocumentMetadata,
    interpolate_images: bool,
    custom_svg_fontdb: &mut Option<ResolvedSvgFontDb>,
    image_ptr_keys: &mut HashMap<(ImageCacheKind, usize), ImageCacheKey>,
    image_cache: &mut HashMap<ImageCacheKey, Option<KrillaImage>>,
    svg_ptr_keys: &mut HashMap<usize, SvgCacheKey>,
    svg_cache: &mut HashMap<SvgCacheKey, Option<Arc<usvg::Tree>>>,
) {
    let mut seen_raster_keys: HashSet<ImageCacheKey> = HashSet::new();
    let mut unique_rasters: Vec<(ImageCacheKey, ImageCacheKind, &Arc<Vec<u8>>)> = Vec::new();
    let mut seen_svg_keys: HashSet<SvgCacheKey> = HashSet::new();
    let mut unique_svgs: Vec<(SvgCacheKey, &Arc<Vec<u8>>)> = Vec::new();
    let mut svg_db_identity: Option<u64> = None;

    for page in pages {
        for cmd in &page.commands {
            let DrawCommand::DrawImage { rect, source, .. } = cmd else {
                continue;
            };
            if KrillaSize::from_wh(rect.width.raw(), rect.height.raw()).is_none() {
                continue;
            }
            match source {
                ImageSource::Png(bytes) => {
                    let key = resolve_image_cache_key(
                        ImageCacheKind::Png,
                        bytes,
                        interpolate_images,
                        image_ptr_keys,
                    );
                    if seen_raster_keys.insert(key) {
                        unique_rasters.push((key, ImageCacheKind::Png, bytes));
                    }
                }
                ImageSource::Jpeg(bytes) => {
                    let key = resolve_image_cache_key(
                        ImageCacheKind::Jpeg,
                        bytes,
                        interpolate_images,
                        image_ptr_keys,
                    );
                    if seen_raster_keys.insert(key) {
                        unique_rasters.push((key, ImageCacheKind::Jpeg, bytes));
                    }
                }
                ImageSource::Webp(bytes) => {
                    let key = resolve_image_cache_key(
                        ImageCacheKind::Webp,
                        bytes,
                        interpolate_images,
                        image_ptr_keys,
                    );
                    if seen_raster_keys.insert(key) {
                        unique_rasters.push((key, ImageCacheKind::Webp, bytes));
                    }
                }
                ImageSource::Svg(bytes) => {
                    let identity = *svg_db_identity.get_or_insert_with(|| {
                        resolve_svg_fontdb(metadata, custom_svg_fontdb).identity
                    });
                    let key = resolve_svg_cache_key(bytes, identity, svg_ptr_keys);
                    if seen_svg_keys.insert(key) {
                        unique_svgs.push((key, bytes));
                    }
                }
            }
        }
    }

    if unique_rasters.len() >= 2 {
        let decoded: Vec<(ImageCacheKey, Option<KrillaImage>)> = unique_rasters
            .into_par_iter()
            .map(|(key, kind, bytes)| (key, decode_raster_image(kind, bytes, interpolate_images)))
            .collect();
        image_cache.reserve(decoded.len());
        for (key, img) in decoded {
            image_cache.insert(key, img);
        }
    }

    if unique_svgs.len() >= 2 {
        let resolved = resolve_svg_fontdb(metadata, custom_svg_fontdb);
        let decoded: Vec<(SvgCacheKey, Option<Arc<usvg::Tree>>)> = unique_svgs
            .into_par_iter()
            .map(|(key, bytes)| (key, decode_svg_tree(bytes, resolved)))
            .collect();
        svg_cache.reserve(decoded.len());
        for (key, tree) in decoded {
            svg_cache.insert(key, tree);
        }
    }
}

/// Deterministic 128-bit FNV-1a hash (platform-independent, zero-unsafe).
fn fnv1a_128(bytes: &[u8]) -> u128 {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= u128::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

struct ResolvedSvgFontDb {
    db: Arc<usvg::fontdb::Database>,
    aliases: Vec<(String, String)>,
    identity: u64,
}

#[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
fn promote_generic_system_faces(db: usvg::fontdb::Database) -> usvg::fontdb::Database {
    use usvg::fontdb::{Family, Source};

    let serif = db.family_name(&Family::Serif).to_owned();
    let sans = db.family_name(&Family::SansSerif).to_owned();
    let mono = db.family_name(&Family::Monospace).to_owned();
    let cursive = db.family_name(&Family::Cursive).to_owned();
    let fantasy = db.family_name(&Family::Fantasy).to_owned();

    let mut target_families: Vec<&str> = Vec::with_capacity(3);
    for fam in [sans.as_str(), serif.as_str(), mono.as_str()] {
        if !fam.is_empty()
            && !target_families
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(fam))
        {
            target_families.push(fam);
        }
    }
    if target_families.is_empty() {
        return db;
    }

    let mut file_cache: HashMap<std::path::PathBuf, Arc<dyn AsRef<[u8]> + Send + Sync>> =
        HashMap::new();
    let mut rebuilt = usvg::fontdb::Database::new();
    for face in db.faces() {
        let mut info = face.clone();
        if let Source::File(ref path) = face.source
            && face.families.iter().any(|(name, _)| {
                target_families
                    .iter()
                    .any(|target| name.eq_ignore_ascii_case(target))
            })
        {
            if let Some(cached) = file_cache.get(path) {
                info.source = Source::Binary(Arc::clone(cached));
            } else if let Ok(bytes) = std::fs::read(path) {
                let shared: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(bytes);
                file_cache.insert(path.clone(), Arc::clone(&shared));
                info.source = Source::Binary(shared);
            }
        }
        rebuilt.push_face_info(info);
    }

    if !serif.is_empty() {
        rebuilt.set_serif_family(serif);
    }
    if !sans.is_empty() {
        rebuilt.set_sans_serif_family(sans);
    }
    if !mono.is_empty() {
        rebuilt.set_monospace_family(mono);
    }
    if !cursive.is_empty() {
        rebuilt.set_cursive_family(cursive);
    }
    if !fantasy.is_empty() {
        rebuilt.set_fantasy_family(fantasy);
    }
    rebuilt
}

fn shared_svg_fontdb() -> &'static Arc<usvg::fontdb::Database> {
    static FONTDB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    FONTDB.get_or_init(|| {
        #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
        let db = {
            let mut db = usvg::fontdb::Database::new();
            db.load_system_fonts();
            promote_generic_system_faces(db)
        };
        #[cfg(not(all(feature = "system-fonts", not(target_arch = "wasm32"))))]
        let db = usvg::fontdb::Database::new();
        Arc::new(db)
    })
}

fn resolve_svg_fontdb<'a>(
    metadata: &PdfDocumentMetadata,
    cache: &'a mut Option<ResolvedSvgFontDb>,
) -> &'a ResolvedSvgFontDb {
    cache.get_or_insert_with(|| {
        if metadata.svg_fonts.is_empty()
            && metadata.svg_font_aliases.is_empty()
            && !metadata.svg_disable_system_fonts
        {
            return ResolvedSvgFontDb {
                db: Arc::clone(shared_svg_fontdb()),
                aliases: Vec::new(),
                identity: 0,
            };
        }

        #[cfg(all(feature = "system-fonts", not(target_arch = "wasm32")))]
        let mut db = if metadata.svg_disable_system_fonts {
            usvg::fontdb::Database::new()
        } else {
            (**shared_svg_fontdb()).clone()
        };
        #[cfg(not(all(feature = "system-fonts", not(target_arch = "wasm32"))))]
        let mut db = usvg::fontdb::Database::new();

        let mut first_family: Option<String> = None;
        let mut ptr_hashes: HashMap<usize, (usize, u64)> = HashMap::new();
        let mut loaded_families: HashMap<(usize, u64), String> = HashMap::new();

        let mut blob_key_for = |blob: &Arc<[u8]>| -> (usize, u64) {
            let ptr = Arc::as_ptr(blob).cast::<u8>() as usize;
            *ptr_hashes
                .entry(ptr)
                .or_insert_with(|| (blob.len(), fnv1a_64(blob)))
        };

        for blob in &metadata.svg_fonts {
            let blob_key = blob_key_for(blob);
            if loaded_families.contains_key(&blob_key) {
                continue;
            }
            let ids = db.load_font_source(usvg::fontdb::Source::Binary(Arc::new(Arc::clone(blob))));
            if let Some(face) = ids.first().and_then(|id| db.face(*id))
                && let Some((name, _)) = face.families.first()
            {
                if first_family.is_none() {
                    first_family = Some(name.clone());
                }
                loaded_families.insert(blob_key, name.clone());
            }
        }
        let mut aliases: Vec<(String, String)> = Vec::new();
        for (alias, blob) in &metadata.svg_font_aliases {
            let trimmed = alias.trim();
            if trimmed.is_empty() {
                continue;
            }
            let blob_key = blob_key_for(blob);
            let real_name = if let Some(name) = loaded_families.get(&blob_key) {
                Some(name.clone())
            } else {
                let ids =
                    db.load_font_source(usvg::fontdb::Source::Binary(Arc::new(Arc::clone(blob))));
                ids.first()
                    .and_then(|id| db.face(*id))
                    .and_then(|face| face.families.first())
                    .map(|(name, _)| {
                        if first_family.is_none() {
                            first_family = Some(name.clone());
                        }
                        loaded_families.insert(blob_key, name.clone());
                        name.clone()
                    })
            };
            if let Some(real) = real_name
                && !trimmed.eq_ignore_ascii_case(&real)
                && !aliases
                    .iter()
                    .any(|(existing, _)| existing.eq_ignore_ascii_case(trimmed))
            {
                aliases.push((trimmed.to_string(), real));
            }
        }
        if let Some(fam) = first_family
            && (metadata.svg_disable_system_fonts
                || !cfg!(all(feature = "system-fonts", not(target_arch = "wasm32"))))
        {
            db.set_sans_serif_family(fam.clone());
            db.set_serif_family(fam.clone());
            db.set_monospace_family(fam);
        }
        ResolvedSvgFontDb {
            db: Arc::new(db),
            aliases,
            identity: 1,
        }
    })
}

/// ASCII case-insensitive prefix check that never panics on multi-byte UTF-8 boundaries.
fn starts_with_ascii_ci(s: &str, prefix: &[u8]) -> bool {
    s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn is_css_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Rewrites CSS `font-family` attributes and `<style>` declarations inside an SVG
/// document so author `@font-face` / `register_font_with_family` aliases resolve to
/// the real SFNT family names inside `usvg::fontdb`. Returns `None` if nothing changed.
#[allow(clippy::too_many_lines)]
fn rewrite_svg_font_family_aliases(
    svg_bytes: &[u8],
    aliases: &[(String, String)],
) -> Option<Vec<u8>> {
    if aliases.is_empty() {
        return None;
    }
    let text = std::str::from_utf8(svg_bytes).ok()?;
    let mut changed = false;
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let bytes = text.as_bytes();
    let mut in_tag = false;
    let mut in_tag_quote: Option<char> = None;
    let mut in_style_element = false;
    let mut in_style_open_tag = false;
    let mut in_style_attr: Option<char> = None;

    while pos < bytes.len() {
        let rest = &text[pos..];

        // Skip XML comments outside tags and `<style>` blocks verbatim.
        if !in_tag && !in_style_element && rest.starts_with("<!--") {
            let skip = rest.find("-->").map_or(rest.len(), |idx| idx + 3);
            out.push_str(&rest[..skip]);
            pos += skip;
            continue;
        }

        // Inside a non-`style` quoted XML attribute value: copy verbatim until matching quote.
        if let Some(q) = in_tag_quote {
            if rest.starts_with(q) {
                in_tag_quote = None;
                out.push(q);
                pos += 1;
                continue;
            }
            let ch = rest.chars().next()?;
            out.push(ch);
            pos += ch.len_utf8();
            continue;
        }

        // Track entering/exiting `<style>...</style>` elements and XML tags.
        if in_style_element {
            if starts_with_ascii_ci(rest, b"</style")
                && rest
                    .as_bytes()
                    .get(7)
                    .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>')
            {
                in_style_element = false;
                in_tag = true;
                out.push_str(&rest[..7]);
                pos += 7;
                continue;
            }
        } else if let Some(q) = in_style_attr {
            if rest.starts_with(q) {
                in_style_attr = None;
                out.push(q);
                pos += 1;
                continue;
            }
        } else if !in_tag {
            if starts_with_ascii_ci(rest, b"<style")
                && rest
                    .as_bytes()
                    .get(6)
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
            {
                in_tag = true;
                in_style_open_tag = true;
                out.push_str(&rest[..6]);
                pos += 6;
                continue;
            }
            if rest.starts_with('<')
                && rest
                    .as_bytes()
                    .get(1)
                    .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_' || *b == b':')
            {
                in_tag = true;
                out.push('<');
                pos += 1;
                continue;
            }
        } else {
            // Inside an XML tag, outside any attribute quote.
            if rest.starts_with("/>") {
                in_tag = false;
                in_style_open_tag = false;
                out.push_str("/>");
                pos += 2;
                continue;
            }
            if rest.starts_with('>') {
                in_tag = false;
                if in_style_open_tag {
                    in_style_open_tag = false;
                    in_style_element = true;
                }
                out.push('>');
                pos += 1;
                continue;
            }
            if rest.starts_with('"') || rest.starts_with('\'') {
                let q = rest.chars().next()?;
                in_tag_quote = Some(q);
                out.push(q);
                pos += 1;
                continue;
            }
            if starts_with_ascii_ci(rest, b"style")
                && pos > 0
                && bytes[pos - 1].is_ascii_whitespace()
            {
                let after = &rest[5..];
                let ws_len = after.bytes().take_while(u8::is_ascii_whitespace).count();
                if let Some(after_eq) = after[ws_len..].strip_prefix('=') {
                    let eq_ws = after_eq.bytes().take_while(u8::is_ascii_whitespace).count();
                    let val_start = &after_eq[eq_ws..];
                    if let Some(q) = val_start.chars().next()
                        && (q == '"' || q == '\'')
                    {
                        let prefix_len = 5 + ws_len + 1 + eq_ws + 1;
                        out.push_str(&rest[..prefix_len]);
                        pos += prefix_len;
                        in_style_attr = Some(q);
                        continue;
                    }
                }
            }
        }

        if starts_with_ascii_ci(rest, b"font-family") {
            let valid_boundary = if in_style_attr.is_some() || in_style_element {
                pos == 0 || !is_css_ident_byte(bytes[pos - 1])
            } else {
                in_tag && pos > 0 && bytes[pos - 1].is_ascii_whitespace()
            };
            if valid_boundary {
                let after_name = &rest[11..];
                let ws_len = after_name
                    .bytes()
                    .take_while(u8::is_ascii_whitespace)
                    .count();
                let after_ws = &after_name[ws_len..];

                if in_tag
                    && in_style_attr.is_none()
                    && !in_style_element
                    && let Some(after_eq) = after_ws.strip_prefix('=')
                {
                    // XML attribute: font-family="value" or font-family='value'
                    let eq_ws = after_eq.bytes().take_while(u8::is_ascii_whitespace).count();
                    let val_start = &after_eq[eq_ws..];
                    if let Some(quote) = val_start.chars().next()
                        && (quote == '"' || quote == '\'')
                        && let Some(end_idx) = val_start[1..].find(quote)
                    {
                        let inner = &val_start[1..=end_idx];
                        if let Some(replaced) =
                            rewrite_font_family_list(inner, aliases, Some(quote))
                        {
                            out.push_str(&rest[..11 + ws_len + 1 + eq_ws]);
                            out.push(quote);
                            out.push_str(&replaced);
                            out.push(quote);
                            pos += 11 + ws_len + 1 + eq_ws + 1 + end_idx + 1;
                            changed = true;
                            continue;
                        }
                        // Unchanged attribute value: copy whole attribute to stay in sync with tag quotes.
                        let attr_len = 11 + ws_len + 1 + eq_ws + 1 + end_idx + 1;
                        out.push_str(&rest[..attr_len]);
                        pos += attr_len;
                        continue;
                    }
                } else if let Some(after_colon) = after_ws.strip_prefix(':') {
                    if let Some(attr_q) = in_style_attr {
                        // Inside XML `style="..."` or `style='...'`: quote-aware scan stopping
                        // on closing `attr_q` (unconditionally), or unquoted `;`, `<`, `>`.
                        let mut end_idx = after_colon.len();
                        let mut inner_q: Option<char> = None;
                        for (i, ch) in after_colon.char_indices() {
                            if ch == attr_q {
                                end_idx = i;
                                break;
                            }
                            match inner_q {
                                Some(q) if ch == q => inner_q = None,
                                None if ch == '\'' || ch == '"' => inner_q = Some(ch),
                                None if ch == ';' || ch == '<' || ch == '>' => {
                                    end_idx = i;
                                    break;
                                }
                                Some(_) | None => {}
                            }
                        }
                        let raw_val = &after_colon[..end_idx];
                        if let Some(replaced) =
                            rewrite_font_family_list(raw_val, aliases, Some(attr_q))
                        {
                            out.push_str(&rest[..=(11 + ws_len)]);
                            out.push_str(&replaced);
                            pos += 11 + ws_len + 1 + end_idx;
                            changed = true;
                            continue;
                        }
                    } else if in_style_element {
                        // Inside `<style>...</style>`: quote-aware scan stopping on `;`, `}`, or `</style`.
                        let mut end_idx = after_colon.len();
                        let mut in_q: Option<char> = None;
                        for (i, ch) in after_colon.char_indices() {
                            match in_q {
                                Some(q) if ch == q => in_q = None,
                                None if ch == '\'' || ch == '"' => in_q = Some(ch),
                                None if ch == ';' || ch == '}' => {
                                    end_idx = i;
                                    break;
                                }
                                None if ch == '<'
                                    && starts_with_ascii_ci(&after_colon[i..], b"</style") =>
                                {
                                    end_idx = i;
                                    break;
                                }
                                Some(_) | None => {}
                            }
                        }
                        let raw_val = &after_colon[..end_idx];
                        if let Some(replaced) = rewrite_font_family_list(raw_val, aliases, None) {
                            out.push_str(&rest[..=(11 + ws_len)]);
                            out.push_str(&replaced);
                            pos += 11 + ws_len + 1 + end_idx;
                            changed = true;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = rest.chars().next()?;
        out.push(ch);
        pos += ch.len_utf8();
    }

    if changed {
        Some(out.into_bytes())
    } else {
        None
    }
}

fn xml_escape_for_attr(s: &str, outer_quote: char) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if outer_quote == '"' => out.push_str("&quot;"),
            '\'' if outer_quote == '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn rewrite_font_family_list(
    value: &str,
    aliases: &[(String, String)],
    outer_attr_quote: Option<char>,
) -> Option<String> {
    let mut changed = false;
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quote: Option<char> = None;

    for ch in value.chars() {
        match in_quote {
            Some(q) if ch == q => {
                in_quote = None;
                current.push(ch);
            }
            None if ch == '\'' || ch == '"' => {
                in_quote = Some(ch);
                current.push(ch);
            }
            None if ch == ',' => {
                parts.push(std::mem::take(&mut current));
            }
            Some(_) | None => current.push(ch),
        }
    }
    parts.push(current);

    for part in &mut parts {
        let leading_ws = part.len() - part.trim_start().len();
        let trailing_ws = part.len() - part.trim_end().len();
        let core = part.trim();
        let unquoted = core
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| core.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(core);
        if let Some((_, real)) = aliases
            .iter()
            .find(|(alias, _)| alias.eq_ignore_ascii_case(unquoted.trim()))
        {
            let lead = &part[..leading_ws];
            let trail = &part[part.len() - trailing_ws..];
            let needs_quotes = real.contains(' ') || real.contains(',');
            let formatted = match outer_attr_quote {
                Some('\'') => {
                    let safe = xml_escape_for_attr(real, '\'');
                    if real.contains(',') {
                        // Inside single-quoted XML attr, use double quotes to protect commas.
                        let inner = safe.replace('"', "&quot;");
                        format!("\"{inner}\"")
                    } else {
                        safe
                    }
                }
                Some('"') => {
                    let safe = xml_escape_for_attr(real, '"');
                    if needs_quotes {
                        if safe.contains('\'') {
                            format!("&quot;{safe}&quot;")
                        } else {
                            format!("'{safe}'")
                        }
                    } else {
                        safe
                    }
                }
                Some(_) | None => {
                    let safe = real.replace('<', "\\3c ");
                    if needs_quotes {
                        if !safe.contains('\'') {
                            format!("'{safe}'")
                        } else if !safe.contains('"') {
                            format!("\"{safe}\"")
                        } else {
                            let escaped = safe.replace('\\', "\\\\").replace('\'', "\\'");
                            format!("'{escaped}'")
                        }
                    } else {
                        safe
                    }
                }
            };
            *part = format!("{lead}{formatted}{trail}");
            changed = true;
        }
    }

    if changed { Some(parts.join(",")) } else { None }
}

fn make_gradient_stops(stops: &[(f32, Color)]) -> Vec<Stop> {
    stops
        .iter()
        .map(|&(offset, color)| {
            let clamped = if offset.is_finite() {
                offset.clamp(0.0, 1.0)
            } else {
                0.0
            };
            Stop {
                offset: NormalizedF32::new(clamped).unwrap_or(NormalizedF32::ZERO),
                color: rgb::Color::new(color.r, color.g, color.b).into(),
                opacity: NormalizedF32::new(f32::from(color.a) / 255.0)
                    .unwrap_or(NormalizedF32::ONE),
            }
        })
        .collect()
}

fn build_box_path(rect: Rect, radii: CornerRadii) -> Option<Path> {
    if radii.is_zero() {
        let krect = KrillaRect::from_xywh(
            rect.x.raw(),
            rect.y.raw(),
            rect.width.raw(),
            rect.height.raw(),
        )?;
        let mut pb = PathBuilder::new();
        pb.push_rect(krect);
        pb.finish()
    } else {
        build_rounded_rect_path(rect, radii)
    }
}

fn build_ring_path(
    outer_rect: Rect,
    outer_radii: CornerRadii,
    inner_rect: Rect,
    inner_radii: CornerRadii,
) -> Option<Path> {
    let mut pb = PathBuilder::new();
    if !push_rounded_rect(&mut pb, outer_rect, outer_radii) {
        return None;
    }
    let _ = push_rounded_rect(&mut pb, inner_rect, inner_radii);
    pb.finish()
}

fn build_wavy_line_path(x1: f32, y: f32, x2: f32, width: f32) -> Option<Path> {
    const MAX_WAVE_SEGMENTS: usize = 4096;
    if !x1.is_finite() || !y.is_finite() || !x2.is_finite() || !width.is_finite() {
        return None;
    }
    let span = x2 - x1;
    if !span.is_finite() || span <= 0.0 || width <= 0.0 {
        return None;
    }
    let min_step_for_cap = span / (MAX_WAVE_SEGMENTS as f32);
    let half_wave = (width * 2.2).max(2.0).max(min_step_for_cap);
    let amp = (width * 1.1).max(0.8);
    if !half_wave.is_finite() || half_wave <= 0.0 || !amp.is_finite() {
        return None;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(x1, y);
    let mut x = x1;
    let mut dir = -1.0_f32;
    let mut segs = 0_usize;
    while x < x2 && segs < MAX_WAVE_SEGMENTS {
        let next_x = (x + half_wave).min(x2);
        if next_x <= x || !next_x.is_finite() {
            // Precision stall at very large coordinates: finish with a straight segment.
            pb.line_to(x2, y);
            break;
        }
        let mid_x = f32::midpoint(x, next_x);
        let frac = (next_x - x) / half_wave;
        let ctrl_y = y + dir * amp * frac;
        if !mid_x.is_finite() || !ctrl_y.is_finite() {
            break;
        }
        pb.quad_to(mid_x, ctrl_y, next_x, y);
        x = next_x;
        dir = -dir;
        segs += 1;
    }
    pb.finish()
}

fn push_rounded_rect(pb: &mut PathBuilder, rect: Rect, radii: CornerRadii) -> bool {
    const KAPPA: f32 = 0.552_284_8;

    let x = rect.x.raw();
    let y = rect.y.raw();
    let w = rect.width.raw();
    let h = rect.height.raw();
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0
    {
        return false;
    }

    if radii.is_zero() {
        if let Some(krect) = KrillaRect::from_xywh(x, y, w, h) {
            pb.push_rect(krect);
            return true;
        }
        return false;
    }

    let sanitize_radius = |rad: Pt| {
        let val = rad.raw();
        if val.is_finite() { val.max(0.0) } else { 0.0 }
    };
    let mut tl = sanitize_radius(radii.top_left);
    let mut tr = sanitize_radius(radii.top_right);
    let mut br = sanitize_radius(radii.bottom_right);
    let mut bl = sanitize_radius(radii.bottom_left);

    // Scale down proportionally if adjacent corner radii exceed box dimensions.
    let mut scale = 1.0_f32;
    if tl + tr > w && (tl + tr) > 0.0 {
        scale = scale.min(w / (tl + tr));
    }
    if bl + br > w && (bl + br) > 0.0 {
        scale = scale.min(w / (bl + br));
    }
    if tl + bl > h && (tl + bl) > 0.0 {
        scale = scale.min(h / (tl + bl));
    }
    if tr + br > h && (tr + br) > 0.0 {
        scale = scale.min(h / (tr + br));
    }
    tl *= scale;
    tr *= scale;
    br *= scale;
    bl *= scale;

    pb.move_to(x + tl, y);
    pb.line_to(x + w - tr, y);
    if tr > 0.0 {
        let ctrl = tr * KAPPA;
        pb.cubic_to(x + w - tr + ctrl, y, x + w, y + tr - ctrl, x + w, y + tr);
    }
    pb.line_to(x + w, y + h - br);
    if br > 0.0 {
        let ctrl = br * KAPPA;
        pb.cubic_to(
            x + w,
            y + h - br + ctrl,
            x + w - br + ctrl,
            y + h,
            x + w - br,
            y + h,
        );
    }
    pb.line_to(x + bl, y + h);
    if bl > 0.0 {
        let ctrl = bl * KAPPA;
        pb.cubic_to(x + bl - ctrl, y + h, x, y + h - bl + ctrl, x, y + h - bl);
    }
    pb.line_to(x, y + tl);
    if tl > 0.0 {
        let ctrl = tl * KAPPA;
        pb.cubic_to(x, y + tl - ctrl, x + tl - ctrl, y, x + tl, y);
    }
    pb.close();
    true
}

/// Builds a CSS rounded-rectangle path using cubic Bezier quarter-circle arcs,
/// clamping corner radii per CSS Backgrounds & Borders Level 3 §5.5.
fn build_rounded_rect_path(rect: Rect, radii: CornerRadii) -> Option<Path> {
    let mut pb = PathBuilder::new();
    if !push_rounded_rect(&mut pb, rect, radii) {
        return None;
    }
    pb.finish()
}

fn resolve_clip_radius(r: ShapeRadius, dist_closest: f32, dist_farthest: f32, ref_len: f32) -> f32 {
    match r {
        ShapeRadius::ClosestSide => dist_closest.max(0.0),
        ShapeRadius::FarthestSide => dist_farthest.max(0.0),
        ShapeRadius::Length(len) => len.resolve(Pt(ref_len)).raw().max(0.0),
    }
}

fn push_ellipse_path(pb: &mut PathBuilder, cx: f32, cy: f32, rx: f32, ry: f32) {
    const KAPPA: f32 = 0.552_284_8;
    let kx = rx * KAPPA;
    let ky = ry * KAPPA;
    pb.move_to(cx + rx, cy);
    pb.cubic_to(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry);
    pb.cubic_to(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy);
    pb.cubic_to(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry);
    pb.cubic_to(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy);
    pb.close();
}

fn empty_clip_path() -> Option<(Path, FillRule)> {
    let mut pb = PathBuilder::new();
    pb.move_to(0.0, 0.0);
    pb.line_to(0.0, 0.0);
    pb.close();
    pb.finish().map(|p| (p, FillRule::NonZero))
}

/// Converts a CSS `clip-path` basic shape into a `krilla` [`Path`] and [`FillRule`]
/// relative to `rect` (the element's border box).
///
/// Degenerate shapes (`inset(60%)`, `circle(0)`, `ellipse(0, 10pt)`, `< 3`-point polygon,
/// zero-size box) return an empty zero-area clip path so the element is clipped out per
/// CSS Masking Level 1 rather than left unclipped.
#[allow(clippy::too_many_lines)]
fn build_clip_path(rect: Rect, shape: &ClipPath) -> Option<(Path, FillRule)> {
    if matches!(shape, ClipPath::None) {
        return None;
    }
    let x = rect.x.raw();
    let y = rect.y.raw();
    let w = rect.width.raw();
    let h = rect.height.raw();
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0
    {
        return empty_clip_path();
    }

    match shape {
        ClipPath::None => None,
        ClipPath::Inset {
            top,
            right,
            bottom,
            left,
            round,
        } => {
            let pad_top = top.resolve(Pt(h)).raw();
            let pad_right = right.resolve(Pt(w)).raw();
            let pad_bottom = bottom.resolve(Pt(h)).raw();
            let pad_left = left.resolve(Pt(w)).raw();
            if !pad_top.is_finite()
                || !pad_right.is_finite()
                || !pad_bottom.is_finite()
                || !pad_left.is_finite()
            {
                return empty_clip_path();
            }
            let iw = (w - pad_left - pad_right).max(0.0);
            let ih = (h - pad_top - pad_bottom).max(0.0);
            if !iw.is_finite() || !ih.is_finite() || iw <= 0.0 || ih <= 0.0 {
                return empty_clip_path();
            }
            let inset_rect = Rect {
                x: Pt(x + pad_left),
                y: Pt(y + pad_top),
                width: Pt(iw),
                height: Pt(ih),
            };
            let rad_ref = Pt(iw.min(ih));
            let radii = CornerRadii {
                top_left: Pt(round.top_left.resolve(rad_ref).raw().max(0.0)),
                top_right: Pt(round.top_right.resolve(rad_ref).raw().max(0.0)),
                bottom_right: Pt(round.bottom_right.resolve(rad_ref).raw().max(0.0)),
                bottom_left: Pt(round.bottom_left.resolve(rad_ref).raw().max(0.0)),
            };
            build_box_path(inset_rect, radii)
                .map(|p| (p, FillRule::NonZero))
                .or_else(empty_clip_path)
        }
        ClipPath::Circle { radius, center } => {
            let cx = x + center.x.resolve(Pt(w)).raw();
            let cy = y + center.y.resolve(Pt(h)).raw();
            let dx_l = (cx - x).abs();
            let dx_r = (x + w - cx).abs();
            let dy_t = (cy - y).abs();
            let dy_b = (y + h - cy).abs();
            let closest = dx_l.min(dx_r).min(dy_t).min(dy_b);
            let farthest = dx_l.max(dx_r).max(dy_t).max(dy_b);
            let ref_diag = (w * w + h * h).sqrt() * std::f32::consts::FRAC_1_SQRT_2;
            let radius_pt = resolve_clip_radius(*radius, closest, farthest, ref_diag);
            if !cx.is_finite() || !cy.is_finite() || !radius_pt.is_finite() || radius_pt <= 0.0 {
                return empty_clip_path();
            }
            let mut pb = PathBuilder::new();
            push_ellipse_path(&mut pb, cx, cy, radius_pt, radius_pt);
            pb.finish()
                .map(|p| (p, FillRule::NonZero))
                .or_else(empty_clip_path)
        }
        ClipPath::Ellipse { rx, ry, center } => {
            let cx = x + center.x.resolve(Pt(w)).raw();
            let cy = y + center.y.resolve(Pt(h)).raw();
            let dx_l = (cx - x).abs();
            let dx_r = (x + w - cx).abs();
            let dy_t = (cy - y).abs();
            let dy_b = (y + h - cy).abs();
            let rad_h = resolve_clip_radius(*rx, dx_l.min(dx_r), dx_l.max(dx_r), w);
            let rad_v = resolve_clip_radius(*ry, dy_t.min(dy_b), dy_t.max(dy_b), h);
            if !cx.is_finite()
                || !cy.is_finite()
                || !rad_h.is_finite()
                || !rad_v.is_finite()
                || rad_h <= 0.0
                || rad_v <= 0.0
            {
                return empty_clip_path();
            }
            let mut pb = PathBuilder::new();
            push_ellipse_path(&mut pb, cx, cy, rad_h, rad_v);
            pb.finish()
                .map(|p| (p, FillRule::NonZero))
                .or_else(empty_clip_path)
        }
        ClipPath::Polygon { fill_rule, points } => {
            if points.len() < 3 {
                return empty_clip_path();
            }
            let mut pb = PathBuilder::new();
            for (i, (px, py)) in points.iter().enumerate() {
                let abs_x = x + px.resolve(Pt(w)).raw();
                let abs_y = y + py.resolve(Pt(h)).raw();
                if !abs_x.is_finite() || !abs_y.is_finite() {
                    return empty_clip_path();
                }
                if i == 0 {
                    pb.move_to(abs_x, abs_y);
                } else {
                    pb.line_to(abs_x, abs_y);
                }
            }
            pb.close();
            let rule = match fill_rule {
                ClipFillRule::NonZero => FillRule::NonZero,
                ClipFillRule::EvenOdd => FillRule::EvenOdd,
            };
            pb.finish().map(|p| (p, rule)).or_else(empty_clip_path)
        }
    }
}

fn cmyk_channel_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn make_paint_and_opacity(
    color: Color,
    cmyk: Option<CmykColor>,
    allow_device_cmyk: bool,
) -> (krilla::paint::Paint, NormalizedF32) {
    if allow_device_cmyk && let Some(c) = cmyk {
        let paint = krilla_cmyk::Color::new(
            cmyk_channel_u8(c.c),
            cmyk_channel_u8(c.m),
            cmyk_channel_u8(c.y),
            cmyk_channel_u8(c.k),
        )
        .into();
        let opacity = NormalizedF32::new(c.a.clamp(0.0, 1.0)).unwrap_or(NormalizedF32::ONE);
        (paint, opacity)
    } else {
        let paint = rgb::Color::new(color.r, color.g, color.b).into();
        let opacity = NormalizedF32::new(f32::from(color.a) / 255.0).unwrap_or(NormalizedF32::ONE);
        (paint, opacity)
    }
}

fn make_fill(color: Color, cmyk: Option<CmykColor>, allow_device_cmyk: bool) -> Fill {
    let (paint, opacity) = make_paint_and_opacity(color, cmyk, allow_device_cmyk);
    Fill {
        paint,
        opacity,
        rule: FillRule::NonZero,
    }
}

fn make_stroke(
    color: Color,
    width: f32,
    style: BorderStyle,
    cmyk: Option<CmykColor>,
    allow_device_cmyk: bool,
) -> Stroke {
    let (line_cap, dash) = match style {
        BorderStyle::Dashed => (
            LineCap::Butt,
            Some(StrokeDash {
                array: vec![(width * 3.0).max(2.0), (width * 2.0).max(1.5)],
                offset: 0.0,
            }),
        ),
        BorderStyle::Dotted => (
            LineCap::Round,
            Some(StrokeDash {
                array: vec![0.01, (width * 2.0).max(1.5)],
                offset: 0.0,
            }),
        ),
        BorderStyle::None | BorderStyle::Hidden | BorderStyle::Solid | BorderStyle::Double => {
            (LineCap::Butt, None)
        }
    };
    let (paint, opacity) = make_paint_and_opacity(color, cmyk, allow_device_cmyk);

    Stroke {
        paint,
        width,
        miter_limit: 4.0,
        line_cap,
        line_join: LineJoin::Miter,
        opacity,
        dash,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pagedom_css::{Color, PageSize, Pt};
    use pagedom_layout::Rect;

    #[test]
    fn emits_valid_deterministic_pdf_with_krilla() {
        let page = PageDisplayList {
            page_number: 1,
            display_page_number: 1,
            page_counter_style: CounterStyle::Decimal,
            size: PageSize::A4,
            trim_box: None,
            bleed_box: None,
            links: Vec::new(),
            commands: vec![
                DrawCommand::FillRect {
                    rect: Rect {
                        x: Pt(36.0),
                        y: Pt(36.0),
                        width: Pt(200.0),
                        height: Pt(40.0),
                    },
                    color: Color::rgb(37, 99, 235),
                    cmyk: None,
                    tag: FragmentTag::None,
                },
                DrawCommand::FillRoundedRect {
                    rect: Rect {
                        x: Pt(36.0),
                        y: Pt(110.0),
                        width: Pt(120.0),
                        height: Pt(32.0),
                    },
                    radii: CornerRadii::uniform(Pt(6.0)),
                    color: Color::rgb(241, 245, 249),
                    cmyk: None,
                    tag: FragmentTag::None,
                },
                DrawCommand::StrokeRoundedRect {
                    rect: Rect {
                        x: Pt(36.5),
                        y: Pt(110.5),
                        width: Pt(119.0),
                        height: Pt(31.0),
                    },
                    radii: CornerRadii::uniform(Pt(5.5)),
                    width: Pt(1.0),
                    style: BorderStyle::Solid,
                    color: Color::rgb(148, 163, 184),
                    cmyk: None,
                    tag: FragmentTag::None,
                },
                DrawCommand::DrawImage {
                    rect: Rect {
                        x: Pt(36.0),
                        y: Pt(160.0),
                        width: Pt(120.0),
                        height: Pt(60.0),
                    },
                    clip_rect: None,
                    source: ImageSource::Svg(Arc::new(
                        br##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="60" viewBox="0 0 120 60"><rect x="4" y="4" width="112" height="52" rx="6" fill="#2563eb"/></svg>"##.to_vec(),
                    )),
                    tag: FragmentTag::None,
                },
                DrawCommand::StrokeLine {
                    x1: Pt(36.0),
                    y1: Pt(90.0),
                    x2: Pt(236.0),
                    y2: Pt(90.0),
                    width: Pt(1.5),
                    style: BorderStyle::Dashed,
                    color: Color::BLACK,
                    cmyk: None,
                    tag: FragmentTag::None,
                },
            ],
        };

        let first = emit_pdf(std::slice::from_ref(&page)).unwrap();
        let second = emit_pdf(&[page]).unwrap();

        assert!(first.starts_with(b"%PDF-1."));
        assert!(first.ends_with(b"%%EOF") || first.ends_with(b"%%EOF\n"));
        assert_eq!(
            first, second,
            "PDF output must be byte-for-byte deterministic"
        );
    }

    #[test]
    fn fnv1a_128_is_deterministic_and_distinct() {
        let a = fnv1a_128(b"pagedom-image-a");
        let b = fnv1a_128(b"pagedom-image-b");
        assert_eq!(a, fnv1a_128(b"pagedom-image-a"));
        assert_ne!(a, b);
    }

    #[test]
    fn image_cache_key_isolates_interpolate_flag() {
        let k_std = ImageCacheKey::new(ImageCacheKind::Png, b"same-bytes", true);
        let k_pdfa = ImageCacheKey::new(ImageCacheKind::Png, b"same-bytes", false);
        assert_ne!(k_std, k_pdfa);
        assert_eq!(
            k_std,
            ImageCacheKey::new(ImageCacheKind::Png, b"same-bytes", true)
        );
    }

    #[test]
    fn svg_font_alias_rewrites_attr_and_style() {
        let svg = br#"<svg><style>.t { font-family: "CustomAlias", sans-serif; }</style><text font-family='customalias, serif'>Hi</text></svg>"#;
        let aliases = vec![(String::from("CustomAlias"), String::from("Noto Sans"))];
        let rewritten = rewrite_svg_font_family_aliases(svg, &aliases).expect("should rewrite");
        let s = std::str::from_utf8(&rewritten).expect("utf8");
        assert!(
            s.contains(r"font-family: 'Noto Sans', sans-serif"),
            "got: {s}"
        );
        assert!(s.contains(r"font-family='Noto Sans, serif'"), "got: {s}");
        assert!(
            rewrite_svg_font_family_aliases(
                br#"<svg><text font-family="Other">Hi</text></svg>"#,
                &aliases
            )
            .is_none()
        );
    }

    #[test]
    fn svg_font_alias_rewrites_inline_style_without_semicolon() {
        let aliases = vec![(String::from("CustomAlias"), String::from("Noto Sans"))];
        let double_svg = br#"<svg><text style="font-family: CustomAlias">Hi</text><text id="next">Ok</text></svg>"#;
        let double_out =
            rewrite_svg_font_family_aliases(double_svg, &aliases).expect("rewrite double quote");
        let double_str = std::str::from_utf8(&double_out).expect("utf8");
        assert_eq!(
            double_str,
            r#"<svg><text style="font-family: 'Noto Sans'">Hi</text><text id="next">Ok</text></svg>"#
        );

        let single_svg = br"<svg><text style='font-family: CustomAlias'>Hi</text></svg>";
        let single_out =
            rewrite_svg_font_family_aliases(single_svg, &aliases).expect("rewrite single quote");
        let single_str = std::str::from_utf8(&single_out).expect("utf8");
        assert_eq!(
            single_str,
            r"<svg><text style='font-family: Noto Sans'>Hi</text></svg>"
        );
    }

    #[test]
    fn rejects_empty_document() {
        assert!(matches!(emit_pdf(&[]), Err(PdfError::EmptyDocument)));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn emits_links_named_destinations_and_hierarchical_outlines() {
        use pagedom_layout::LinkAnnotation;

        let p1 = PageDisplayList {
            page_number: 1,
            display_page_number: 1,
            page_counter_style: CounterStyle::Decimal,
            size: PageSize::A4,
            trim_box: None,
            bleed_box: None,
            commands: Vec::new(),
            links: vec![
                LinkAnnotation {
                    rect: Rect {
                        x: Pt(40.0),
                        y: Pt(80.0),
                        width: Pt(120.0),
                        height: Pt(14.0),
                    },
                    target: LinkTarget::Uri(String::from("https://pagedom.dev")),
                    alt_text: Some(String::from("Pagedom Website")),
                    struct_node: None,
                },
                LinkAnnotation {
                    rect: Rect {
                        x: Pt(40.0),
                        y: Pt(100.0),
                        width: Pt(100.0),
                        height: Pt(14.0),
                    },
                    target: LinkTarget::Internal {
                        page_index: 1,
                        x: Pt(40.0),
                        y: Pt(60.0),
                        anchor: Some(String::from("chapter-2")),
                    },
                    alt_text: None,
                    struct_node: None,
                },
            ],
        };
        let p2 = PageDisplayList {
            page_number: 2,
            display_page_number: 2,
            page_counter_style: CounterStyle::Decimal,
            size: PageSize::A4.landscape(),
            trim_box: None,
            bleed_box: None,
            commands: Vec::new(),
            links: Vec::new(),
        };

        let meta = PdfDocumentMetadata {
            title: Some(String::from("Pagedom Paged Media")),
            bookmarks: vec![
                BookmarkItem {
                    title: String::from("Chapter 1"),
                    level: 1,
                    page_index: 0,
                    x: Pt(40.0),
                    y: Pt(40.0),
                    open: true,
                },
                BookmarkItem {
                    title: String::from("Section 1.1"),
                    level: 2,
                    page_index: 0,
                    x: Pt(40.0),
                    y: Pt(120.0),
                    open: true,
                },
                BookmarkItem {
                    title: String::from("Chapter 2"),
                    level: 1,
                    page_index: 1,
                    x: Pt(40.0),
                    y: Pt(60.0),
                    open: false,
                },
            ],
            anchors: vec![NamedAnchor {
                name: String::from("chapter-2"),
                page_index: 1,
                x: Pt(40.0),
                y: Pt(60.0),
            }],
            ..PdfDocumentMetadata::default()
        };

        let pages = [p1, p2];
        let pdf1 = emit_pdf_with_metadata(&pages, &meta).unwrap();
        let pdf2 = emit_pdf_with_metadata(&pages, &meta).unwrap();
        assert_eq!(
            pdf1, pdf2,
            "annotated PDF must be byte-for-byte deterministic"
        );

        let lossy = String::from_utf8_lossy(&pdf1);
        assert!(lossy.contains("/Subtype /Link") || lossy.contains("/Subtype/Link"));
        assert!(lossy.contains("https://pagedom.dev"));
        assert!(lossy.contains("/Outlines"));
        assert!(
            lossy.contains("/Title (Pagedom Paged Media)")
                || lossy.contains("/Title(Pagedom Paged Media)")
        );
        assert!(lossy.contains("chapter-2"));
    }

    #[test]
    fn degenerate_clip_path_returns_empty_path_instead_of_unclipped() {
        use pagedom_css::{BackgroundPosition, ClipCornerRadii, LengthOrPercent};

        let box_rect = Rect {
            x: Pt(10.0),
            y: Pt(10.0),
            width: Pt(100.0),
            height: Pt(60.0),
        };
        assert!(build_clip_path(box_rect, &ClipPath::None).is_none());

        let inset_over = ClipPath::Inset {
            top: LengthOrPercent::Percent(60.0),
            right: LengthOrPercent::Percent(0.0),
            bottom: LengthOrPercent::Percent(60.0),
            left: LengthOrPercent::Percent(0.0),
            round: ClipCornerRadii::default(),
        };
        assert!(
            build_clip_path(box_rect, &inset_over).is_some(),
            "inset(60%) must clip out element"
        );

        let circle_zero = ClipPath::Circle {
            radius: ShapeRadius::Length(LengthOrPercent::Length(Pt::ZERO)),
            center: BackgroundPosition::default(),
        };
        assert!(
            build_clip_path(box_rect, &circle_zero).is_some(),
            "circle(0) must clip out element"
        );

        let poly_tiny = ClipPath::Polygon {
            fill_rule: ClipFillRule::NonZero,
            points: vec![(LengthOrPercent::Percent(0.0), LengthOrPercent::Percent(0.0))],
        };
        assert!(
            build_clip_path(box_rect, &poly_tiny).is_some(),
            "degenerate polygon must clip out element"
        );
    }

    #[test]
    fn pointer_fast_path_preserves_content_hash_deduplication() {
        let mut ptr_keys = HashMap::new();
        let buf_a = Arc::new(b"identical-png-bytes".to_vec());
        let buf_a_clone = Arc::clone(&buf_a);
        let buf_b = Arc::new(b"identical-png-bytes".to_vec());
        let buf_c = Arc::new(b"different-png-bytes".to_vec());

        let k1 = resolve_image_cache_key(ImageCacheKind::Png, &buf_a, true, &mut ptr_keys);
        let k2 = resolve_image_cache_key(ImageCacheKind::Png, &buf_a_clone, true, &mut ptr_keys);
        let k3 = resolve_image_cache_key(ImageCacheKind::Png, &buf_b, true, &mut ptr_keys);
        let k4 = resolve_image_cache_key(ImageCacheKind::Png, &buf_c, true, &mut ptr_keys);

        assert_eq!(k1, k2);
        assert_eq!(
            k1, k3,
            "distinct Arc buffers with identical bytes must share cache key"
        );
        assert_ne!(k1, k4);
        assert_eq!(ptr_keys.len(), 3, "only unique Arc pointers inserted");
    }

    #[test]
    fn font_variations_key_handles_inline_and_heap_axes() {
        let empty = FontVariationsKey::from_slice(&[]);
        let wght = FontVariationsKey::from_slice(&[(*b"wght", 700.0)]);
        let wght_same = FontVariationsKey::from_slice(&[(*b"wght", 700.0)]);
        let wght_other = FontVariationsKey::from_slice(&[(*b"wght", 400.0)]);
        let four = FontVariationsKey::from_slice(&[
            (*b"wght", 700.0),
            (*b"wdth", 100.0),
            (*b"ital", 1.0),
            (*b"opsz", 14.0),
        ]);
        let five = FontVariationsKey::from_slice(&[
            (*b"wght", 700.0),
            (*b"wdth", 100.0),
            (*b"ital", 1.0),
            (*b"opsz", 14.0),
            (*b"GRAD", 0.0),
        ]);

        assert!(matches!(empty, FontVariationsKey::Inline { len: 0, .. }));
        assert!(matches!(four, FontVariationsKey::Inline { len: 4, .. }));
        assert!(matches!(five, FontVariationsKey::Heap(_)));
        assert_eq!(wght, wght_same);
        assert_ne!(wght, wght_other);
        assert_ne!(four, five);
    }

    #[test]
    fn pdf_attachment_shares_arc_payload_zero_copy() {
        let payload: Arc<[u8]> = Arc::from(b"<Invoice/>".as_slice());
        let att = PdfAttachment::from_shared("invoice.xml", Arc::clone(&payload));
        let cloned = att.clone();
        assert!(Arc::ptr_eq(&payload, &att.data));
        assert!(Arc::ptr_eq(&att.data, &cloned.data));
    }

    #[test]
    fn multi_svg_emission_is_deterministic() {
        let mut cmds = Vec::new();
        for i in 0..6 {
            let svg = format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="80" height="40" viewBox="0 0 80 40"><rect x="2" y="2" width="{}" height="36" fill="#2563eb"/></svg>"##,
                20 + i * 8
            );
            cmds.push(DrawCommand::DrawImage {
                rect: Rect {
                    x: Pt(20.0),
                    y: Pt(20.0 + (i as f32) * 50.0),
                    width: Pt(80.0),
                    height: Pt(40.0),
                },
                clip_rect: None,
                source: ImageSource::Svg(Arc::new(svg.into_bytes())),
                tag: FragmentTag::None,
            });
        }
        let page = PageDisplayList {
            page_number: 1,
            display_page_number: 1,
            page_counter_style: CounterStyle::Decimal,
            size: PageSize::A4,
            trim_box: None,
            bleed_box: None,
            links: Vec::new(),
            commands: cmds,
        };
        let pdf1 = emit_pdf(std::slice::from_ref(&page)).unwrap();
        let pdf2 = emit_pdf(&[page]).unwrap();
        assert_eq!(pdf1, pdf2);
    }

    #[test]
    fn svg_font_alias_handles_non_ascii_utf8_and_tag_boundaries() {
        // Multi-byte UTF-8 characters (`é`, `日本語`, `🚀`) straddling byte offsets 5/6/7/11
        // must never panic, text content must not be rewritten, and outer quotes must stay valid.
        let svg = concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg">"#,
            r#"<!-- style="font-family: CustomAlias" -->"#,
            r#"<style>.a { font-family: "CustomAlias"; } /* 日本語🚀 */</style>"#,
            r#"<text title="a>b style='font-family: CustomAlias'" font-family="CustomAlias">日本語🚀 style="font-family: CustomAlias" font-family="CustomAlias"</text>"#,
            r#"<text style="font-family: CustomAlias">ééé</text>"#,
            r#"</svg>"#,
        );
        let aliases = vec![(String::from("CustomAlias"), String::from("O'Brien, Sans"))];
        let rewritten =
            rewrite_svg_font_family_aliases(svg.as_bytes(), &aliases).expect("should rewrite");
        let out = std::str::from_utf8(&rewritten).expect("valid utf8");
        // Comment and text body remain untouched.
        assert!(out.contains(r#"<!-- style="font-family: CustomAlias" -->"#));
        assert!(out.contains(r#"title="a>b style='font-family: CustomAlias'""#));
        assert!(out.contains(
            r#">日本語🚀 style="font-family: CustomAlias" font-family="CustomAlias"</text>"#
        ));
        // `<style>` block quotes with double quotes when real name contains `'`.
        assert!(out.contains(r#".a { font-family: "O'Brien, Sans"; }"#));
        // Double-quoted attributes escape properly instead of emitting broken `'O'Brien, Sans'`.
        assert!(out.contains(r#"font-family="&quot;O'Brien, Sans&quot;""#));
        assert!(out.contains(r#"style="font-family: &quot;O'Brien, Sans&quot;""#));
    }

    #[test]
    fn wavy_line_and_non_finite_or_singular_commands_never_hang_or_panic() {
        // Precision stall / extreme span / non-finite values in build_wavy_line_path.
        assert!(build_wavy_line_path(f32::NAN, 10.0, 100.0, 1.0).is_none());
        assert!(build_wavy_line_path(0.0, 10.0, f32::INFINITY, 1.0).is_none());
        assert!(build_wavy_line_path(1e8, 10.0, 1e8 + 20.0, 1.0).is_some());
        assert!(build_wavy_line_path(0.0, 10.0, 1e7, 1.0).is_some());

        // Non-finite coords/widths/opacity + singular transform matrix (`scale(0)`).
        let page = PageDisplayList {
            page_number: 1,
            display_page_number: 1,
            page_counter_style: CounterStyle::Decimal,
            size: PageSize::A4,
            trim_box: None,
            bleed_box: None,
            links: Vec::new(),
            commands: vec![
                DrawCommand::PushTransform([0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
                DrawCommand::FillRect {
                    rect: Rect {
                        x: Pt(10.0),
                        y: Pt(10.0),
                        width: Pt(50.0),
                        height: Pt(20.0),
                    },
                    color: Color::rgb(255, 0, 0),
                    cmyk: None,
                    tag: FragmentTag::None,
                },
                DrawCommand::PopTransform,
                DrawCommand::PushOpacity(f32::NAN),
                DrawCommand::StrokeLine {
                    x1: Pt(f32::NAN),
                    y1: Pt(0.0),
                    x2: Pt(100.0),
                    y2: Pt(0.0),
                    width: Pt(f32::INFINITY),
                    style: BorderStyle::Solid,
                    color: Color::BLACK,
                    cmyk: None,
                    tag: FragmentTag::None,
                },
                DrawCommand::StrokeWavyLine {
                    x1: Pt(1e8),
                    y1: Pt(20.0),
                    x2: Pt(1e8 + 30.0),
                    width: Pt(1.0),
                    color: Color::BLACK,
                    cmyk: None,
                    tag: FragmentTag::None,
                },
                DrawCommand::PopOpacity,
            ],
        };
        let pdf1 = emit_pdf(std::slice::from_ref(&page)).expect("pdf 1");
        let pdf2 = emit_pdf(&[page]).expect("pdf 2");
        assert!(pdf1.starts_with(b"%PDF-"));
        assert_eq!(pdf1, pdf2);
    }

    #[test]
    fn pdf_datetime_parse_iso8601_edge_cases() {
        // Valid leap day and normal dates
        let leap = PdfDateTime::parse_iso8601("2024-02-29T12:30:00Z").expect("leap day valid");
        assert_eq!(leap.year, 2024);
        assert_eq!(leap.month, Some(2));
        assert_eq!(leap.day, Some(29));
        assert_eq!(leap.utc_offset_hour, Some(0));
        assert!(!leap.utc_offset_negative);

        // Negative zero-hour offset preserved
        let neg_zero =
            PdfDateTime::parse_iso8601("2025-05-10T10:00:00-00:30").expect("-00:30 should parse");
        assert_eq!(neg_zero.utc_offset_hour, Some(0));
        assert_eq!(neg_zero.utc_offset_minute, 30);
        assert!(neg_zero.utc_offset_negative);

        // Reject embedded signs inside numeric fields
        assert!(PdfDateTime::parse_iso8601("2025-+1-01").is_none());
        assert!(PdfDateTime::parse_iso8601("2025-01-+1").is_none());
        assert!(PdfDateTime::parse_iso8601("2025-01-01T00:00:00+-1:00").is_none());

        // Reject invalid calendar days & non-leap Feb 29
        assert!(PdfDateTime::parse_iso8601("2025-02-29").is_none());
        assert!(PdfDateTime::parse_iso8601("2025-02-30").is_none());
        assert!(PdfDateTime::parse_iso8601("2025-04-31").is_none());
        assert!(PdfDateTime::parse_iso8601("1900-02-29").is_none());
        assert!(PdfDateTime::parse_iso8601("2000-02-29").is_some());

        // Reject empty fractional seconds
        assert!(PdfDateTime::parse_iso8601("2025-01-01T00:00:00.Z").is_none());
    }

    #[test]
    fn pdf_ua_variants_emit_outlines_when_heading_free() {
        for std in [
            PdfStandard::PdfUa1,
            PdfStandard::PdfA2aUa1,
            PdfStandard::PdfA3aUa1,
        ] {
            assert!(std.is_pdf_ua());
            let page = PageDisplayList {
                page_number: 1,
                display_page_number: 1,
                page_counter_style: CounterStyle::Decimal,
                size: PageSize::A4,
                trim_box: None,
                bleed_box: None,
                links: Vec::new(),
                commands: vec![DrawCommand::FillRect {
                    rect: Rect {
                        x: Pt(10.0),
                        y: Pt(10.0),
                        width: Pt(40.0),
                        height: Pt(20.0),
                    },
                    color: Color::rgb(20, 40, 80),
                    cmyk: None,
                    tag: FragmentTag::None,
                }],
            };
            let meta = PdfDocumentMetadata {
                title: Some("Heading Free".to_owned()),
                standard: std,
                document_metadata: DocumentMetadata {
                    title: Some("Heading Free".to_owned()),
                    language: Some("en".to_owned()),
                    ..DocumentMetadata::default()
                },
                creation_date: Some(PdfDateTime::EPOCH),
                ..PdfDocumentMetadata::default()
            };
            let pdf = emit_pdf_with_metadata(&[page], &meta).expect("emit pdf/ua");
            let lossy = String::from_utf8_lossy(&pdf);
            assert!(
                lossy.contains("/Outlines"),
                "{std:?} must emit empty /Outlines when heading-free"
            );
        }
    }

    #[test]
    fn struct_tree_cycle_and_detached_node_do_not_panic_or_drop_leaves() {
        let mut tree = StructTree::default();
        let root = tree.alloc(None, StructRole::Document);
        let child = tree.alloc(Some(root), StructRole::Paragraph);
        // Introduce a cycle: child -> root
        tree.nodes[child.index()].children.push(root);
        // Create a detached node not reachable from root
        let detached = tree.alloc(None, StructRole::Paragraph);

        let page = PageDisplayList {
            page_number: 1,
            display_page_number: 1,
            page_counter_style: CounterStyle::Decimal,
            size: PageSize::A4,
            trim_box: None,
            bleed_box: None,
            links: Vec::new(),
            commands: vec![
                DrawCommand::FillRect {
                    rect: Rect {
                        x: Pt(10.0),
                        y: Pt(10.0),
                        width: Pt(20.0),
                        height: Pt(20.0),
                    },
                    color: Color::BLACK,
                    cmyk: None,
                    tag: FragmentTag::Struct(child),
                },
                DrawCommand::FillRect {
                    rect: Rect {
                        x: Pt(40.0),
                        y: Pt(10.0),
                        width: Pt(20.0),
                        height: Pt(20.0),
                    },
                    color: Color::rgb(255, 0, 0),
                    cmyk: None,
                    tag: FragmentTag::Struct(detached),
                },
                // Zero-size PushClip should clip safely without panic
                DrawCommand::PushClip {
                    rect: Rect {
                        x: Pt(10.0),
                        y: Pt(10.0),
                        width: Pt(0.0),
                        height: Pt(20.0),
                    },
                    radii: pagedom_css::CornerRadii::default(),
                },
                DrawCommand::FillRect {
                    rect: Rect {
                        x: Pt(10.0),
                        y: Pt(10.0),
                        width: Pt(20.0),
                        height: Pt(20.0),
                    },
                    color: Color::rgb(0, 255, 0),
                    cmyk: None,
                    tag: FragmentTag::None,
                },
                DrawCommand::PopClip,
            ],
        };
        let meta = PdfDocumentMetadata {
            title: Some("Cycle Guard".to_owned()),
            standard: PdfStandard::Tagged,
            document_metadata: DocumentMetadata {
                title: Some("Cycle Guard".to_owned()),
                language: Some("en".to_owned()),
                ..DocumentMetadata::default()
            },
            struct_tree: tree,
            creation_date: Some(PdfDateTime::EPOCH),
            ..PdfDocumentMetadata::default()
        };
        let pdf = emit_pdf_with_metadata(&[page], &meta).expect("emit tagged pdf");
        assert!(pdf.starts_with(b"%PDF-"));
        assert!(String::from_utf8_lossy(&pdf).contains("/StructTreeRoot"));
    }

    #[test]
    fn graphics_state_pops_are_strictly_lifo() {
        use GraphicsStateKind::{Clip, Opacity, Transform};

        let mut stack = vec![(Clip, true), (Opacity, false), (Transform, true)];
        // A mismatched pop must not reach past the top of the stack.
        assert!(!pop_graphics_state(&mut stack, Clip));
        assert_eq!(stack.len(), 3);
        assert!(pop_graphics_state(&mut stack, Transform));
        // Matched, but nothing was pushed onto the surface.
        assert!(!pop_graphics_state(&mut stack, Opacity));
        assert!(pop_graphics_state(&mut stack, Clip));
        assert!(!pop_graphics_state(&mut stack, Clip));
        assert_eq!(stack, []);
    }
}
