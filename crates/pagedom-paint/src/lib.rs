//! Per-page Display List builder for Pagedom.
//!
//! Each page produces an independent [`PageDisplayList`] of low-level draw
//! commands, making page rendering trivially parallelizable in later phases.

use std::sync::Arc;

use pagedom_css::{
    BackgroundClip, BackgroundOrigin, BackgroundPosition, BackgroundRepeat, BackgroundSize,
    BorderCmykColors, BorderSide, BorderStyle, Borders, BoxShadow, ClipPath, CmykColor, Color,
    CornerRadii, CounterStyle, Edges, GradientDirection, GradientStop, HorizontalSide,
    MixBlendMode, PageMarks, PageSize, Pt, RadialShape, RadialSize, TextDecorationStyle,
    VerticalSide,
};
use pagedom_layout::{
    ArtifactKind, FontRef, FragmentKind, FragmentTag, ImageSource, LayoutDocument, LinkAnnotation,
    PageFragment, Rect, ResolvedBackgroundLayer, RunDecorationLine, ShapedGlyph, ShapedGlyphRun,
};
#[cfg(feature = "parallel")]
use rayon::prelude::*;

/// Maximum background image tiles emitted along a single axis (defends against tiny-image abuse).
const MAX_BG_TILES_PER_AXIS: usize = 256;

/// Shared immutable glyph geometry and font metadata for a painted glyph run.
///
/// Wrapped in an [`Arc`] so blurred CSS `text-shadow` passes and the primary text
/// run share the same `font`, `text`, and `glyphs` buffer with zero deep clones.
#[derive(Debug, Clone, PartialEq)]
pub struct GlyphRunData {
    pub font: FontRef,
    pub font_size: Pt,
    pub text: String,
    pub glyphs: Vec<ShapedGlyph>,
}

/// Compact, paint-ready glyph run omitting layout-only fields (`x_offset`,
/// `baseline_offset`, `advance`, `decorations`, `visible`, `text_shadows`,
/// `link_href`, `struct_node`, `link_struct_node`).
#[derive(Debug, Clone, PartialEq)]
pub struct PaintedGlyphRun {
    pub data: Arc<GlyphRunData>,
    pub color: Color,
    /// Optional exact `DeviceCMYK` text color (when authored with `device-cmyk(...)`).
    pub cmyk_color: Option<Box<CmykColor>>,
}

/// Payload for [`DrawCommand::FillLinearGradient`].
#[derive(Debug, Clone, PartialEq)]
pub struct LinearGradientCommand {
    pub rect: Rect,
    pub radii: CornerRadii,
    pub x1: Pt,
    pub y1: Pt,
    pub x2: Pt,
    pub y2: Pt,
    pub stops: Vec<(f32, Color)>,
    pub repeating: bool,
    pub tag: FragmentTag,
}

/// Payload for [`DrawCommand::FillRadialGradient`].
///
/// Stop offsets run from the center (`0.0`) to the `(rx, ry)` ellipse (`1.0`). Repeating gradients
/// arrive with their cycles already unrolled into `stops`, because PDF radial shadings cannot repeat.
#[derive(Debug, Clone, PartialEq)]
pub struct RadialGradientCommand {
    pub rect: Rect,
    pub radii: CornerRadii,
    pub cx: Pt,
    pub cy: Pt,
    pub rx: Pt,
    pub ry: Pt,
    pub stops: Vec<(f32, Color)>,
    pub repeating: bool,
    pub tag: FragmentTag,
}

/// Payload for [`DrawCommand::FillConicGradient`].
#[derive(Debug, Clone, PartialEq)]
pub struct ConicGradientCommand {
    pub rect: Rect,
    pub radii: CornerRadii,
    pub cx: Pt,
    pub cy: Pt,
    /// CSS `from <angle>` rotation (`0deg` = up, clockwise).
    pub start_angle_deg: f32,
    /// Angle of stop offset `0.0`, relative to `start_angle_deg`.
    pub sweep_start_deg: f32,
    /// Angle of stop offset `1.0`; `sweep_end_deg - sweep_start_deg` is the repeat period.
    pub sweep_end_deg: f32,
    pub stops: Vec<(f32, Color)>,
    pub repeating: bool,
    pub tag: FragmentTag,
}

/// Payload for [`DrawCommand::FillRoundedRing`].
#[derive(Debug, Clone, PartialEq)]
pub struct RoundedRingCommand {
    pub outer_rect: Rect,
    pub outer_radii: CornerRadii,
    pub inner_rect: Rect,
    pub inner_radii: CornerRadii,
    pub color: Color,
    pub cmyk: Option<Box<CmykColor>>,
    pub tag: FragmentTag,
}

/// A backend-agnostic drawing primitive on a single page (top-left origin, PDF points).
#[derive(Debug, Clone, PartialEq)]
pub enum DrawCommand {
    /// Solid axis-aligned rectangle fill.
    FillRect {
        rect: Rect,
        color: Color,
        cmyk: Option<Box<CmykColor>>,
        tag: FragmentTag,
    },
    /// Solid rounded rectangle fill.
    FillRoundedRect {
        rect: Rect,
        radii: CornerRadii,
        color: Color,
        cmyk: Option<Box<CmykColor>>,
        tag: FragmentTag,
    },
    /// Linear gradient fill clipped to a rectangle or rounded rectangle.
    FillLinearGradient(Box<LinearGradientCommand>),
    /// Radial (circular or elliptical) gradient fill clipped to a rectangle or rounded rectangle.
    FillRadialGradient(Box<RadialGradientCommand>),
    /// Conic (sweep) gradient fill clipped to a rectangle or rounded rectangle.
    FillConicGradient(Box<ConicGradientCommand>),
    /// Even-odd ring between an outer rounded rect and an inner rounded rect (used for inset shadows).
    FillRoundedRing(Box<RoundedRingCommand>),
    /// Stroked rounded rectangle border (for uniform borders with `border-radius`).
    StrokeRoundedRect {
        rect: Rect,
        radii: CornerRadii,
        width: Pt,
        style: BorderStyle,
        color: Color,
        cmyk: Option<Box<CmykColor>>,
        tag: FragmentTag,
    },
    /// Stroked straight line segment (used for dashed/dotted borders, rules, and text decorations).
    StrokeLine {
        x1: Pt,
        y1: Pt,
        x2: Pt,
        y2: Pt,
        width: Pt,
        style: BorderStyle,
        color: Color,
        cmyk: Option<Box<CmykColor>>,
        tag: FragmentTag,
    },
    /// Stroked wavy horizontal line segment (used for `text-decoration-style: wavy`).
    StrokeWavyLine {
        x1: Pt,
        y1: Pt,
        x2: Pt,
        width: Pt,
        color: Color,
        cmyk: Option<Box<CmykColor>>,
        tag: FragmentTag,
    },
    /// Shaped OpenType glyph run positioned at its baseline origin `(x, y)`.
    DrawGlyphRun {
        x: Pt,
        y: Pt,
        run: PaintedGlyphRun,
        tag: FragmentTag,
    },
    /// Raster PNG/JPEG/WebP image or inline vector SVG drawn into `rect` (optionally clipped).
    DrawImage {
        rect: Rect,
        clip_rect: Option<Box<Rect>>,
        source: ImageSource,
        tag: FragmentTag,
    },
    /// Pushes a rectangular or rounded-rectangle clipping region.
    PushClip { rect: Rect, radii: CornerRadii },
    /// Pushes a CSS `clip-path` basic shape clipped against `rect` (popped by [`Self::PopClip`]).
    PushClipPath { rect: Rect, shape: Box<ClipPath> },
    /// Pushes an even-odd inverse clip (`bounds` minus `hole_rect`, used for outset `box-shadow`).
    PushClipOut {
        bounds: Rect,
        hole_rect: Rect,
        hole_radii: CornerRadii,
    },
    /// Pops the most recently pushed clipping region.
    PopClip,
    /// Pushes an isolated opacity transparency group (`0.0..=1.0`).
    PushOpacity(f32),
    /// Pops the most recently pushed opacity group.
    PopOpacity,
    /// Pushes a PDF blend mode (`mix-blend-mode`).
    PushBlendMode(MixBlendMode),
    /// Pops the most recently pushed blend mode.
    PopBlendMode,
    /// Pushes a 2D affine transformation matrix `[a, b, c, d, tx, ty]` in PDF points.
    PushTransform([f32; 6]),
    /// Pops the most recently pushed transformation matrix.
    PopTransform,
}

/// Ordered draw commands and interactive link annotations for one physical page.
#[derive(Debug, Clone, PartialEq)]
pub struct PageDisplayList {
    pub page_number: usize,
    /// Display page number (`counter(page)` respecting `counter-reset: page`).
    pub display_page_number: i32,
    /// CSS counter style used for native PDF `/PageLabels`.
    pub page_counter_style: CounterStyle,
    pub size: PageSize,
    /// Finished PDF `/TrimBox` when pre-press `bleed` or `marks` expand the `MediaBox`.
    pub trim_box: Option<Rect>,
    /// Production PDF `/BleedBox` when pre-press `bleed` or `marks` expand the `MediaBox`.
    pub bleed_box: Option<Rect>,
    pub commands: Vec<DrawCommand>,
    pub links: Vec<LinkAnnotation>,
}

/// Converts a laid-out [`PageFragment`] into a [`PageDisplayList`].
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn paint_page(page: &PageFragment) -> PageDisplayList {
    let mut commands = Vec::with_capacity(page.fragments.len());
    let mut cmyk_stack: Vec<(Option<CmykColor>, BorderCmykColors)> = Vec::new();
    let mut bg_clip_stack: Vec<(BackgroundClip, Edges)> = Vec::new();
    let mut bg_origin_stack: Vec<(BackgroundOrigin, Edges)> = Vec::new();

    let prepress = page.prepress;
    let has_prepress = !prepress.is_empty();
    let (offset_x, offset_y, media_w, media_h) = prepress.page_geometry(page.style.size);
    let (trim_box, bleed_box, page_size, links) = if has_prepress {
        let tw = page.style.size.width.raw();
        let th = page.style.size.height.raw();
        let bleed = prepress.bleed.raw().max(0.0);
        let trim = Rect {
            x: Pt(offset_x),
            y: Pt(offset_y),
            width: Pt(tw),
            height: Pt(th),
        };
        let bleed_rect = Rect {
            x: Pt((offset_x - bleed).max(0.0)),
            y: Pt((offset_y - bleed).max(0.0)),
            width: Pt((tw + 2.0 * bleed).min(media_w)),
            height: Pt((th + 2.0 * bleed).min(media_h)),
        };
        let shifted_links = page
            .links
            .iter()
            .map(|l| {
                let mut cloned = l.clone();
                cloned.rect.x = Pt(cloned.rect.x.raw() + offset_x);
                cloned.rect.y = Pt(cloned.rect.y.raw() + offset_y);
                cloned
            })
            .collect();
        commands.push(DrawCommand::PushTransform([
            1.0, 0.0, 0.0, 1.0, offset_x, offset_y,
        ]));
        (
            Some(trim),
            Some(bleed_rect),
            PageSize {
                width: Pt(media_w),
                height: Pt(media_h),
            },
            shifted_links,
        )
    } else {
        (None, None, page.style.size, page.links.clone())
    };

    let mut filter_stack: Vec<(usize, pagedom_css::ColorMatrix)> = Vec::new();
    for fragment in &page.fragments {
        match &fragment.kind {
            FragmentKind::Box {
                background,
                background_layers,
                borders,
                border_radius,
                box_shadows,
            } => {
                let (bg_cmyk, border_cmyk) = cmyk_stack.last().copied().unwrap_or_default();
                if fragment.rect.width.raw() > 0.0 && fragment.rect.height.raw() > 0.0 {
                    // 1. Outset box-shadows (painted behind background, in reverse CSS order).
                    emit_outset_shadows(
                        fragment.rect,
                        *border_radius,
                        box_shadows,
                        fragment.tag,
                        &mut commands,
                    );

                    let bg_clip_spec = bg_clip_stack.last().copied();
                    let bg_clip_rect_radii = bg_clip_spec.and_then(|(clip, padding)| {
                        compute_background_clip_rect(
                            fragment.rect,
                            *borders,
                            padding,
                            *border_radius,
                            clip,
                        )
                    });
                    if let Some((clip_rect, clip_radii)) = bg_clip_rect_radii {
                        commands.push(DrawCommand::PushClip {
                            rect: clip_rect,
                            radii: clip_radii,
                        });
                    }

                    // 2. Solid background-color fill.
                    if background.a > 0 {
                        let cmyk = bg_cmyk.map(Box::new);
                        if border_radius.is_zero() {
                            commands.push(DrawCommand::FillRect {
                                rect: fragment.rect,
                                color: *background,
                                cmyk,
                                tag: fragment.tag,
                            });
                        } else {
                            commands.push(DrawCommand::FillRoundedRect {
                                rect: fragment.rect,
                                radii: *border_radius,
                                color: *background,
                                cmyk,
                                tag: fragment.tag,
                            });
                        }
                    }

                    // 3. `background-image` layers (CSS paints last-listed layer at the bottom).
                    let bg_origin_rect = bg_origin_stack.last().copied().map_or(
                        fragment.rect,
                        |(origin, padding)| {
                            compute_background_origin_rect(fragment.rect, *borders, padding, origin)
                        },
                    );
                    for layer in background_layers.iter().rev() {
                        emit_background_layer(
                            fragment.rect,
                            bg_origin_rect,
                            *border_radius,
                            layer,
                            fragment.tag,
                            &mut commands,
                        );
                    }

                    if bg_clip_rect_radii.is_some() {
                        commands.push(DrawCommand::PopClip);
                    }

                    // 4. Inset box-shadows (painted above background, below borders, clipped to padding box).
                    emit_inset_shadows(
                        fragment.rect,
                        *borders,
                        *border_radius,
                        box_shadows,
                        fragment.tag,
                        &mut commands,
                    );
                }

                // 5. Borders.
                emit_box_borders_with_cmyk(
                    fragment.rect,
                    *borders,
                    *border_radius,
                    border_cmyk,
                    fragment.tag,
                    &mut commands,
                );
            }
            FragmentKind::Outline {
                side,
                offset,
                border_radius,
                cmyk,
            } => {
                emit_outline(
                    fragment.rect,
                    *side,
                    *offset,
                    *border_radius,
                    *cmyk,
                    fragment.tag,
                    &mut commands,
                );
            }
            FragmentKind::TextLine { runs, .. } => {
                for run in runs {
                    if !run.visible {
                        continue;
                    }
                    let run_x = Pt(fragment.rect.x.raw() + run.x_offset.raw());
                    let base_y = Pt(fragment.rect.y.raw() + run.baseline_offset.raw());

                    if run.color.a > 0 && !run.glyphs.is_empty() {
                        let data = Arc::new(GlyphRunData {
                            font: run.font.clone(),
                            font_size: run.font_size,
                            text: run.text.clone(),
                            glyphs: run.glyphs.clone(),
                        });
                        if !run.text_shadows.is_empty() {
                            emit_text_shadows(run, &data, run_x, base_y, &mut commands);
                        }
                        let cmd_tag = match fragment.tag {
                            FragmentTag::Artifact(kind) => FragmentTag::Artifact(kind),
                            other => run.struct_node.map_or(other, FragmentTag::Struct),
                        };
                        commands.push(DrawCommand::DrawGlyphRun {
                            x: run_x,
                            y: base_y,
                            run: PaintedGlyphRun {
                                data,
                                color: run.color,
                                cmyk_color: run.cmyk_color.map(Box::new),
                            },
                            tag: cmd_tag,
                        });
                    }

                    if !run.decorations.is_empty() && run.advance.raw() > 0.0 {
                        let dec_tag = match fragment.tag {
                            FragmentTag::Artifact(kind) => FragmentTag::Artifact(kind),
                            _ => FragmentTag::Artifact(ArtifactKind::Layout),
                        };
                        for line in [
                            run.decorations.underline,
                            run.decorations.overline,
                            run.decorations.line_through,
                        ]
                        .into_iter()
                        .flatten()
                        {
                            let dec_cmyk = if line.color == run.color {
                                run.cmyk_color.as_ref()
                            } else {
                                None
                            };
                            emit_text_decoration_line(
                                run_x,
                                base_y,
                                run.advance,
                                line,
                                dec_cmyk,
                                dec_tag,
                                &mut commands,
                            );
                        }
                    }
                }
            }
            FragmentKind::Image { source, clip_rect } => {
                if fragment.rect.width.raw() > 0.0 && fragment.rect.height.raw() > 0.0 {
                    commands.push(DrawCommand::DrawImage {
                        rect: fragment.rect,
                        clip_rect: clip_rect.map(Box::new),
                        source: source.clone(),
                        tag: fragment.tag,
                    });
                }
            }
            FragmentKind::PushClip { radii } => {
                commands.push(DrawCommand::PushClip {
                    rect: fragment.rect,
                    radii: *radii,
                });
            }
            FragmentKind::PushClipPath { shape } => {
                commands.push(DrawCommand::PushClipPath {
                    rect: fragment.rect,
                    shape: Box::new(shape.clone()),
                });
            }
            FragmentKind::PopClip => commands.push(DrawCommand::PopClip),
            FragmentKind::PushBoxCmyk {
                background,
                borders,
            } => {
                cmyk_stack.push((*background, *borders));
            }
            FragmentKind::PopBoxCmyk => {
                cmyk_stack.pop();
            }
            FragmentKind::PushBgClip { clip, padding } => {
                bg_clip_stack.push((*clip, *padding));
            }
            FragmentKind::PopBgClip => {
                bg_clip_stack.pop();
            }
            FragmentKind::PushBgOrigin { origin, padding } => {
                bg_origin_stack.push((*origin, *padding));
            }
            FragmentKind::PopBgOrigin => {
                bg_origin_stack.pop();
            }
            FragmentKind::PushOpacity(o) => commands.push(DrawCommand::PushOpacity(*o)),
            FragmentKind::PopOpacity => commands.push(DrawCommand::PopOpacity),
            FragmentKind::PushBlendMode(mode) => commands.push(DrawCommand::PushBlendMode(*mode)),
            FragmentKind::PopBlendMode => commands.push(DrawCommand::PopBlendMode),
            FragmentKind::PushTransform(m) => commands.push(DrawCommand::PushTransform(*m)),
            FragmentKind::PopTransform => commands.push(DrawCommand::PopTransform),
            FragmentKind::PushFilter(mat) => {
                filter_stack.push((commands.len(), *mat));
            }
            FragmentKind::PopFilter => {
                if let Some((start, mat)) = filter_stack.pop() {
                    apply_color_matrix_to_commands(&mut commands[start..], mat);
                }
            }
        }
    }

    if let Some(trim) = trim_box {
        commands.push(DrawCommand::PopTransform);
        emit_prepress_marks(
            trim,
            prepress.bleed.raw().max(0.0),
            prepress.marks,
            &mut commands,
        );
    }

    PageDisplayList {
        page_number: page.page_number,
        display_page_number: page.display_page_number,
        page_counter_style: page.page_counter_style,
        size: page_size,
        trim_box,
        bleed_box,
        commands,
        links,
    }
}

/// Transforms all vector colors inside `cmds` through `mat` and suppresses any CMYK override
/// so filtered elements always honor their CSS filter in both sRGB and CMYK documents.
fn apply_color_matrix_to_commands(cmds: &mut [DrawCommand], mat: pagedom_css::ColorMatrix) {
    for cmd in cmds {
        match cmd {
            DrawCommand::FillRect { color, cmyk, .. }
            | DrawCommand::FillRoundedRect { color, cmyk, .. }
            | DrawCommand::StrokeRoundedRect { color, cmyk, .. }
            | DrawCommand::StrokeLine { color, cmyk, .. }
            | DrawCommand::StrokeWavyLine { color, cmyk, .. } => {
                *color = mat.apply(*color);
                *cmyk = None;
            }
            DrawCommand::FillRoundedRing(ring) => {
                ring.color = mat.apply(ring.color);
                ring.cmyk = None;
            }
            DrawCommand::FillLinearGradient(g) => {
                for (_, c) in &mut g.stops {
                    *c = mat.apply(*c);
                }
            }
            DrawCommand::FillRadialGradient(g) => {
                for (_, c) in &mut g.stops {
                    *c = mat.apply(*c);
                }
            }
            DrawCommand::FillConicGradient(g) => {
                for (_, c) in &mut g.stops {
                    *c = mat.apply(*c);
                }
            }
            DrawCommand::DrawGlyphRun { run, .. } => {
                run.color = mat.apply(run.color);
                run.cmyk_color = None;
            }
            DrawCommand::DrawImage { .. }
            | DrawCommand::PushClip { .. }
            | DrawCommand::PushClipPath { .. }
            | DrawCommand::PushClipOut { .. }
            | DrawCommand::PopClip
            | DrawCommand::PushOpacity(_)
            | DrawCommand::PopOpacity
            | DrawCommand::PushBlendMode(_)
            | DrawCommand::PopBlendMode
            | DrawCommand::PushTransform(_)
            | DrawCommand::PopTransform => {}
        }
    }
}

/// Computes the positioning area rect for `background-origin: border-box | padding-box | content-box`.
fn compute_background_origin_rect(
    rect: Rect,
    borders: Borders,
    padding: Edges,
    origin: BackgroundOrigin,
) -> Rect {
    let bw = borders.widths();
    let (top, right, bottom, left) = match origin {
        BackgroundOrigin::BorderBox => return rect,
        BackgroundOrigin::PaddingBox => {
            (bw.top.raw(), bw.right.raw(), bw.bottom.raw(), bw.left.raw())
        }
        BackgroundOrigin::ContentBox => (
            bw.top.raw() + padding.top.raw(),
            bw.right.raw() + padding.right.raw(),
            bw.bottom.raw() + padding.bottom.raw(),
            bw.left.raw() + padding.left.raw(),
        ),
    };
    Rect {
        x: Pt(rect.x.raw() + left),
        y: Pt(rect.y.raw() + top),
        width: Pt((rect.width.raw() - left - right).max(0.0)),
        height: Pt((rect.height.raw() - top - bottom).max(0.0)),
    }
}

/// Computes the clipped `(rect, radii)` for `background-clip: padding-box | content-box`.
fn compute_background_clip_rect(
    rect: Rect,
    borders: Borders,
    padding: Edges,
    radii: CornerRadii,
    clip: BackgroundClip,
) -> Option<(Rect, CornerRadii)> {
    let bw = borders.widths();
    let (top, right, bottom, left) = match clip {
        BackgroundClip::BorderBox => return None,
        BackgroundClip::PaddingBox => {
            (bw.top.raw(), bw.right.raw(), bw.bottom.raw(), bw.left.raw())
        }
        BackgroundClip::ContentBox => (
            bw.top.raw() + padding.top.raw(),
            bw.right.raw() + padding.right.raw(),
            bw.bottom.raw() + padding.bottom.raw(),
            bw.left.raw() + padding.left.raw(),
        ),
    };
    let cw = (rect.width.raw() - left - right).max(0.0);
    let ch = (rect.height.raw() - top - bottom).max(0.0);
    let clipped = Rect {
        x: Pt(rect.x.raw() + left),
        y: Pt(rect.y.raw() + top),
        width: Pt(cw),
        height: Pt(ch),
    };
    let adjusted_radii = CornerRadii {
        top_left: Pt((radii.top_left.raw() - left.max(top)).max(0.0)),
        top_right: Pt((radii.top_right.raw() - right.max(top)).max(0.0)),
        bottom_right: Pt((radii.bottom_right.raw() - right.max(bottom)).max(0.0)),
        bottom_left: Pt((radii.bottom_left.raw() - left.max(bottom)).max(0.0)),
    };
    Some((clipped, adjusted_radii))
}

/// Emits CSS `text-shadow` passes in reverse author order behind a glyph run, tagged as
/// pagination/decorative artifacts so PDF/UA screen readers never duplicate shadowed text.
fn emit_text_shadows(
    run: &ShapedGlyphRun,
    data: &Arc<GlyphRunData>,
    run_x: Pt,
    base_y: Pt,
    out: &mut Vec<DrawCommand>,
) {
    let shadow_tag = FragmentTag::Artifact(ArtifactKind::Layout);
    for shadow in run.text_shadows.iter().rev() {
        let base_color = shadow.color.unwrap_or(run.color);
        if base_color.a == 0 {
            continue;
        }
        let ox = run_x.raw() + shadow.offset_x.raw();
        let oy = base_y.raw() + shadow.offset_y.raw();
        let blur = shadow.blur_radius.raw().max(0.0);

        if blur <= 0.25 {
            out.push(DrawCommand::DrawGlyphRun {
                x: Pt(ox),
                y: Pt(oy),
                run: PaintedGlyphRun {
                    data: Arc::clone(data),
                    color: base_color,
                    cmyk_color: None,
                },
                tag: shadow_tag,
            });
        } else {
            // Pure-vector soft halo: outer 8-point ring + softer core pass.
            let ring_r = (blur * 0.45).min(6.0);
            let ring_alpha = ((f32::from(base_color.a) * 0.14).round() as u8).max(1);
            let core_alpha = ((f32::from(base_color.a) * 0.35).round() as u8).max(1);
            let diag = ring_r * std::f32::consts::FRAC_1_SQRT_2;
            let offsets = [
                (ring_r, 0.0),
                (-ring_r, 0.0),
                (0.0, ring_r),
                (0.0, -ring_r),
                (diag, diag),
                (-diag, diag),
                (diag, -diag),
                (-diag, -diag),
            ];
            let ring_color = Color::rgba(base_color.r, base_color.g, base_color.b, ring_alpha);
            for (dx, dy) in offsets {
                out.push(DrawCommand::DrawGlyphRun {
                    x: Pt(ox + dx),
                    y: Pt(oy + dy),
                    run: PaintedGlyphRun {
                        data: Arc::clone(data),
                        color: ring_color,
                        cmyk_color: None,
                    },
                    tag: shadow_tag,
                });
            }
            let core_color = Color::rgba(base_color.r, base_color.g, base_color.b, core_alpha);
            out.push(DrawCommand::DrawGlyphRun {
                x: Pt(ox),
                y: Pt(oy),
                run: PaintedGlyphRun {
                    data: Arc::clone(data),
                    color: core_color,
                    cmyk_color: None,
                },
                tag: shadow_tag,
            });
        }
    }
}

fn emit_prepress_marks(trim: Rect, bleed: f32, marks: PageMarks, out: &mut Vec<DrawCommand>) {
    if marks.is_none() {
        return;
    }
    let tag = FragmentTag::Artifact(ArtifactKind::PaginationOther);
    // Registration black (100% CMYK in standard PDF; falls back to sRGB black in PDF/A).
    let reg_cmyk = Some(CmykColor::new(1.0, 1.0, 1.0, 1.0));
    let stroke_w = Pt(0.25);
    let x0 = trim.x.raw();
    let y0 = trim.y.raw();
    let x1 = x0 + trim.width.raw();
    let y1 = y0 + trim.height.raw();
    let gap = bleed + 3.0;
    let available = x0.min(y0);
    let len = (available - gap - 2.0).clamp(4.0, 14.0);

    if marks.crop {
        let lines = [
            // Top-left corner
            (x0 - gap - len, y0, x0 - gap, y0),
            (x0, y0 - gap - len, x0, y0 - gap),
            // Top-right corner
            (x1 + gap, y0, x1 + gap + len, y0),
            (x1, y0 - gap - len, x1, y0 - gap),
            // Bottom-left corner
            (x0 - gap - len, y1, x0 - gap, y1),
            (x0, y1 + gap, x0, y1 + gap + len),
            // Bottom-right corner
            (x1 + gap, y1, x1 + gap + len, y1),
            (x1, y1 + gap, x1, y1 + gap + len),
        ];
        for (lx1, ly1, lx2, ly2) in lines {
            out.push(DrawCommand::StrokeLine {
                x1: Pt(lx1),
                y1: Pt(ly1),
                x2: Pt(lx2),
                y2: Pt(ly2),
                width: stroke_w,
                style: BorderStyle::Solid,
                color: Color::BLACK,
                cmyk: reg_cmyk.map(Box::new),
                tag,
            });
        }
    }

    if marks.cross {
        let mid_x = x0 + trim.width.raw() * 0.5;
        let mid_y = y0 + trim.height.raw() * 0.5;
        let offset = (bleed + 9.0).min((available - 6.0).max(6.0));
        let centers = [
            (mid_x, y0 - offset),
            (mid_x, y1 + offset),
            (x0 - offset, mid_y),
            (x1 + offset, mid_y),
        ];
        let r = 3.5_f32;
        let arm = 5.5_f32;
        for (cx, cy) in centers {
            out.push(DrawCommand::StrokeRoundedRect {
                rect: Rect {
                    x: Pt(cx - r),
                    y: Pt(cy - r),
                    width: Pt(r * 2.0),
                    height: Pt(r * 2.0),
                },
                radii: CornerRadii::uniform(Pt(r)),
                width: stroke_w,
                style: BorderStyle::Solid,
                color: Color::BLACK,
                cmyk: reg_cmyk.map(Box::new),
                tag,
            });
            out.push(DrawCommand::StrokeLine {
                x1: Pt(cx - arm),
                y1: Pt(cy),
                x2: Pt(cx + arm),
                y2: Pt(cy),
                width: stroke_w,
                style: BorderStyle::Solid,
                color: Color::BLACK,
                cmyk: reg_cmyk.map(Box::new),
                tag,
            });
            out.push(DrawCommand::StrokeLine {
                x1: Pt(cx),
                y1: Pt(cy - arm),
                x2: Pt(cx),
                y2: Pt(cy + arm),
                width: stroke_w,
                style: BorderStyle::Solid,
                color: Color::BLACK,
                cmyk: reg_cmyk.map(Box::new),
                tag,
            });
        }
    }
}

fn emit_outline(
    rect: Rect,
    side: BorderSide,
    offset: Pt,
    base_radii: CornerRadii,
    cmyk: Option<CmykColor>,
    tag: FragmentTag,
    out: &mut Vec<DrawCommand>,
) {
    let w = side.effective_width().raw();
    if w <= 0.0
        || side.color.a == 0
        || matches!(side.style, BorderStyle::None | BorderStyle::Hidden)
    {
        return;
    }
    let off = offset.raw();
    let expand = off + w * 0.5;
    let stroke_rect = Rect {
        x: Pt(rect.x.raw() - expand),
        y: Pt(rect.y.raw() - expand),
        width: Pt((rect.width.raw() + 2.0 * expand).max(0.0)),
        height: Pt((rect.height.raw() + 2.0 * expand).max(0.0)),
    };
    if stroke_rect.width.raw() <= 0.0 || stroke_rect.height.raw() <= 0.0 {
        return;
    }
    let adjust_radius = |r: Pt, d: f32| {
        if r.raw() > 0.0 {
            Pt((r.raw() + d).max(0.0))
        } else {
            Pt::ZERO
        }
    };
    let radii = CornerRadii {
        top_left: adjust_radius(base_radii.top_left, expand),
        top_right: adjust_radius(base_radii.top_right, expand),
        bottom_right: adjust_radius(base_radii.bottom_right, expand),
        bottom_left: adjust_radius(base_radii.bottom_left, expand),
    };

    if matches!(side.style, BorderStyle::Double) && w >= 2.25 {
        let stripe = w / 3.0;
        let delta = w / 3.0;
        let inner = Rect {
            x: Pt(stroke_rect.x.raw() + delta),
            y: Pt(stroke_rect.y.raw() + delta),
            width: Pt((stroke_rect.width.raw() - 2.0 * delta).max(0.0)),
            height: Pt((stroke_rect.height.raw() - 2.0 * delta).max(0.0)),
        };
        let outer = Rect {
            x: Pt(stroke_rect.x.raw() - delta),
            y: Pt(stroke_rect.y.raw() - delta),
            width: Pt((stroke_rect.width.raw() + 2.0 * delta).max(0.0)),
            height: Pt((stroke_rect.height.raw() + 2.0 * delta).max(0.0)),
        };
        let outer_radii = CornerRadii {
            top_left: adjust_radius(radii.top_left, delta),
            top_right: adjust_radius(radii.top_right, delta),
            bottom_right: adjust_radius(radii.bottom_right, delta),
            bottom_left: adjust_radius(radii.bottom_left, delta),
        };
        let inner_radii = CornerRadii {
            top_left: adjust_radius(radii.top_left, -delta),
            top_right: adjust_radius(radii.top_right, -delta),
            bottom_right: adjust_radius(radii.bottom_right, -delta),
            bottom_left: adjust_radius(radii.bottom_left, -delta),
        };
        out.push(DrawCommand::StrokeRoundedRect {
            rect: outer,
            radii: outer_radii,
            width: Pt(stripe),
            style: BorderStyle::Solid,
            color: side.color,
            cmyk: cmyk.map(Box::new),
            tag,
        });
        out.push(DrawCommand::StrokeRoundedRect {
            rect: inner,
            radii: inner_radii,
            width: Pt(stripe),
            style: BorderStyle::Solid,
            color: side.color,
            cmyk: cmyk.map(Box::new),
            tag,
        });
        return;
    }

    out.push(DrawCommand::StrokeRoundedRect {
        rect: stroke_rect,
        radii,
        width: Pt(w),
        style: side.style,
        color: side.color,
        cmyk: cmyk.map(Box::new),
        tag,
    });
}

/// Minimum page count before `paint_document` fans out across Rayon worker threads.
#[cfg(feature = "parallel")]
const PARALLEL_PAINT_THRESHOLD: usize = 4;

/// Converts every page in a [`LayoutDocument`] into a [`PageDisplayList`].
///
/// Uses Rayon parallelism for multi-page documents while preserving exact page order.
#[must_use]
pub fn paint_document(layout: &LayoutDocument) -> Vec<PageDisplayList> {
    #[cfg(feature = "parallel")]
    if layout.pages.len() >= PARALLEL_PAINT_THRESHOLD {
        return layout.pages.par_iter().map(paint_page).collect();
    }
    layout.pages.iter().map(paint_page).collect()
}

// ---------------------------------------------------------------------------
// Text Decorations
// ---------------------------------------------------------------------------

fn emit_text_decoration_line(
    run_x: Pt,
    baseline_y: Pt,
    advance: Pt,
    dec: RunDecorationLine,
    cmyk: Option<&CmykColor>,
    tag: FragmentTag,
    out: &mut Vec<DrawCommand>,
) {
    if dec.color.a == 0 || dec.thickness.raw() <= 0.0 || advance.raw() <= 0.0 {
        return;
    }
    let x1 = run_x.raw();
    let x2 = x1 + advance.raw();
    let cy = baseline_y.raw() + dec.y_offset.raw();
    let t = dec.thickness.raw();

    match dec.style {
        TextDecorationStyle::Solid => {
            out.push(DrawCommand::FillRect {
                rect: Rect {
                    x: Pt(x1),
                    y: Pt(cy - t * 0.5),
                    width: advance,
                    height: Pt(t),
                },
                color: dec.color,
                cmyk: cmyk.copied().map(Box::new),
                tag,
            });
        }
        TextDecorationStyle::Double => {
            let line_t = (t * 0.75).max(0.4);
            let gap = (line_t * 1.1).max(0.6);
            out.push(DrawCommand::FillRect {
                rect: Rect {
                    x: Pt(x1),
                    y: Pt(cy - gap * 0.5 - line_t),
                    width: advance,
                    height: Pt(line_t),
                },
                color: dec.color,
                cmyk: cmyk.copied().map(Box::new),
                tag,
            });
            out.push(DrawCommand::FillRect {
                rect: Rect {
                    x: Pt(x1),
                    y: Pt(cy + gap * 0.5),
                    width: advance,
                    height: Pt(line_t),
                },
                color: dec.color,
                cmyk: cmyk.copied().map(Box::new),
                tag,
            });
        }
        TextDecorationStyle::Dashed => {
            out.push(DrawCommand::StrokeLine {
                x1: Pt(x1),
                y1: Pt(cy),
                x2: Pt(x2),
                y2: Pt(cy),
                width: Pt(t),
                style: BorderStyle::Dashed,
                color: dec.color,
                cmyk: cmyk.copied().map(Box::new),
                tag,
            });
        }
        TextDecorationStyle::Dotted => {
            out.push(DrawCommand::StrokeLine {
                x1: Pt(x1),
                y1: Pt(cy),
                x2: Pt(x2),
                y2: Pt(cy),
                width: Pt(t),
                style: BorderStyle::Dotted,
                color: dec.color,
                cmyk: cmyk.copied().map(Box::new),
                tag,
            });
        }
        TextDecorationStyle::Wavy => {
            out.push(DrawCommand::StrokeWavyLine {
                x1: Pt(x1),
                y1: Pt(cy),
                x2: Pt(x2),
                width: Pt(t),
                color: dec.color,
                cmyk: cmyk.copied().map(Box::new),
                tag,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Box Shadows (Outset & Inset, Crisp & Layered Vector Blur)
// ---------------------------------------------------------------------------

fn expand_rect(rect: Rect, delta: f32) -> Rect {
    Rect {
        x: Pt(rect.x.raw() - delta),
        y: Pt(rect.y.raw() - delta),
        width: Pt((rect.width.raw() + 2.0 * delta).max(0.0)),
        height: Pt((rect.height.raw() + 2.0 * delta).max(0.0)),
    }
}

fn adjust_radii(radii: CornerRadii, delta: f32) -> CornerRadii {
    let adj = |r: Pt| {
        if r.raw() <= 0.0 {
            // Keep sharp corners sharp per CSS Backgrounds & Borders §6.1.1 / §7.1.1.
            Pt::ZERO
        } else {
            Pt((r.raw() + delta).max(0.0))
        }
    };
    CornerRadii {
        top_left: adj(radii.top_left),
        top_right: adj(radii.top_right),
        bottom_right: adj(radii.bottom_right),
        bottom_left: adj(radii.bottom_left),
    }
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let min_x = a.x.raw().min(b.x.raw());
    let min_y = a.y.raw().min(b.y.raw());
    let max_x = (a.x.raw() + a.width.raw()).max(b.x.raw() + b.width.raw());
    let max_y = (a.y.raw() + a.height.raw()).max(b.y.raw() + b.height.raw());
    Rect {
        x: Pt(min_x),
        y: Pt(min_y),
        width: Pt((max_x - min_x).max(0.0)),
        height: Pt((max_y - min_y).max(0.0)),
    }
}

fn emit_outset_shadows(
    rect: Rect,
    radii: CornerRadii,
    shadows: &[BoxShadow],
    tag: FragmentTag,
    out: &mut Vec<DrawCommand>,
) {
    for shadow in shadows.iter().rev() {
        if shadow.inset || shadow.color.a == 0 {
            continue;
        }
        let spread = shadow.spread_radius.raw();
        let blur = shadow.blur_radius.raw().max(0.0);
        let shifted = Rect {
            x: Pt(rect.x.raw() + shadow.offset_x.raw()),
            y: Pt(rect.y.raw() + shadow.offset_y.raw()),
            width: rect.width,
            height: rect.height,
        };
        let base_rect = expand_rect(shifted, spread);
        if base_rect.width.raw() + blur * 2.0 <= 0.0 || base_rect.height.raw() + blur * 2.0 <= 0.0 {
            continue;
        }

        let outer_extent = expand_rect(base_rect, blur + 2.0);
        let clip_bounds = expand_rect(union_rect(rect, outer_extent), 2.0);
        out.push(DrawCommand::PushClipOut {
            bounds: clip_bounds,
            hole_rect: rect,
            hole_radii: radii,
        });

        let base_radii = adjust_radii(radii, spread);
        if blur <= 0.1 {
            if base_radii.is_zero() {
                out.push(DrawCommand::FillRect {
                    rect: base_rect,
                    color: shadow.color,
                    cmyk: None,
                    tag,
                });
            } else {
                out.push(DrawCommand::FillRoundedRect {
                    rect: base_rect,
                    radii: base_radii,
                    color: shadow.color,
                    cmyk: None,
                    tag,
                });
            }
        } else {
            // Layered concentric shells approximating Gaussian blur falloff in pure vector PDF.
            let steps = (blur * 0.75).ceil().clamp(6.0, 14.0) as usize;
            let target_alpha = f32::from(shadow.color.a) / 255.0;
            // Solve 1 - (1 - a)^steps == target_alpha so core opacity matches `shadow.color.a`.
            let step_alpha = 1.0 - (1.0 - target_alpha).powf(1.0 / (steps as f32));
            let a_u8 = (step_alpha * 255.0).round().clamp(1.0, 255.0) as u8;
            let layer_color = Color::rgba(shadow.color.r, shadow.color.g, shadow.color.b, a_u8);

            for i in 0..steps {
                // `t` goes from 1.0 (outermost soft edge) down to -0.35 (innermost core).
                let frac = (i as f32) / ((steps - 1).max(1) as f32);
                let delta = blur * (1.0 - frac * 1.35);
                let shell_rect = expand_rect(base_rect, delta);
                if shell_rect.width.raw() <= 0.0 || shell_rect.height.raw() <= 0.0 {
                    continue;
                }
                let shell_radii = adjust_radii(base_radii, delta);
                if shell_radii.is_zero() {
                    out.push(DrawCommand::FillRect {
                        rect: shell_rect,
                        color: layer_color,
                        cmyk: None,
                        tag,
                    });
                } else {
                    out.push(DrawCommand::FillRoundedRect {
                        rect: shell_rect,
                        radii: shell_radii,
                        color: layer_color,
                        cmyk: None,
                        tag,
                    });
                }
            }
        }

        out.push(DrawCommand::PopClip);
    }
}

fn emit_inset_shadows(
    rect: Rect,
    borders: Borders,
    radii: CornerRadii,
    shadows: &[BoxShadow],
    tag: FragmentTag,
    out: &mut Vec<DrawCommand>,
) {
    let has_inset = shadows.iter().any(|s| s.inset && s.color.a > 0);
    if !has_inset {
        return;
    }

    let bw = borders.widths();
    let pad_rect = Rect {
        x: Pt(rect.x.raw() + bw.left.raw()),
        y: Pt(rect.y.raw() + bw.top.raw()),
        width: Pt((rect.width.raw() - bw.horizontal().raw()).max(0.0)),
        height: Pt((rect.height.raw() - bw.vertical().raw()).max(0.0)),
    };
    if pad_rect.width.raw() <= 0.0 || pad_rect.height.raw() <= 0.0 {
        return;
    }
    let pad_radii = CornerRadii {
        top_left: Pt((radii.top_left.raw() - bw.left.raw().max(bw.top.raw())).max(0.0)),
        top_right: Pt((radii.top_right.raw() - bw.right.raw().max(bw.top.raw())).max(0.0)),
        bottom_right: Pt((radii.bottom_right.raw() - bw.right.raw().max(bw.bottom.raw())).max(0.0)),
        bottom_left: Pt((radii.bottom_left.raw() - bw.left.raw().max(bw.bottom.raw())).max(0.0)),
    };

    out.push(DrawCommand::PushClip {
        rect: pad_rect,
        radii: pad_radii,
    });

    for shadow in shadows.iter().rev() {
        if !shadow.inset || shadow.color.a == 0 {
            continue;
        }
        let spread = shadow.spread_radius.raw();
        let blur = shadow.blur_radius.raw().max(0.0);
        let shifted = Rect {
            x: Pt(pad_rect.x.raw() + shadow.offset_x.raw()),
            y: Pt(pad_rect.y.raw() + shadow.offset_y.raw()),
            width: pad_rect.width,
            height: pad_rect.height,
        };
        let outer_bounds = expand_rect(union_rect(pad_rect, shifted), blur + spread.abs() + 4.0);

        if blur <= 0.1 {
            let inner = expand_rect(shifted, -spread);
            let inner_radii = adjust_radii(pad_radii, -spread);
            out.push(DrawCommand::FillRoundedRing(Box::new(RoundedRingCommand {
                outer_rect: outer_bounds,
                outer_radii: CornerRadii::default(),
                inner_rect: inner,
                inner_radii,
                color: shadow.color,
                cmyk: None,
                tag,
            })));
        } else {
            let steps = (blur * 0.75).ceil().clamp(6.0, 14.0) as usize;
            let target_alpha = f32::from(shadow.color.a) / 255.0;
            let step_alpha = 1.0 - (1.0 - target_alpha).powf(1.0 / (steps as f32));
            let a_u8 = (step_alpha * 255.0).round().clamp(1.0, 255.0) as u8;
            let layer_color = Color::rgba(shadow.color.r, shadow.color.g, shadow.color.b, a_u8);

            for i in 0..steps {
                let frac = (i as f32) / ((steps - 1).max(1) as f32);
                let shrink = spread + blur * (1.0 - frac * 1.35);
                let inner = expand_rect(shifted, -shrink);
                let inner_radii = adjust_radii(pad_radii, -shrink);
                out.push(DrawCommand::FillRoundedRing(Box::new(RoundedRingCommand {
                    outer_rect: outer_bounds,
                    outer_radii: CornerRadii::default(),
                    inner_rect: inner,
                    inner_radii,
                    color: layer_color,
                    cmyk: None,
                    tag,
                })));
            }
        }
    }

    out.push(DrawCommand::PopClip);
}

// ---------------------------------------------------------------------------
// Background Images & Gradients
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
fn emit_background_layer(
    paint_rect: Rect,
    origin_rect: Rect,
    radii: CornerRadii,
    layer: &ResolvedBackgroundLayer,
    tag: FragmentTag,
    out: &mut Vec<DrawCommand>,
) {
    let w = origin_rect.width.raw();
    let h = origin_rect.height.raw();
    if paint_rect.width.raw() <= 0.0 || paint_rect.height.raw() <= 0.0 || w <= 0.0 || h <= 0.0 {
        return;
    }

    match layer {
        ResolvedBackgroundLayer::LinearGradient {
            direction,
            stops,
            repeating,
        } => {
            let angle_rad = match *direction {
                GradientDirection::Angle(deg) => deg.to_radians(),
                GradientDirection::ToCorner(hs, vs) => {
                    // CSS Images 3 §3.2.1 magic corner gradient line: perpendicular to corner diagonal.
                    let dx = match hs {
                        HorizontalSide::Right => h,
                        HorizontalSide::Left => -h,
                    };
                    let dy = match vs {
                        VerticalSide::Top => -w,
                        VerticalSide::Bottom => w,
                    };
                    // Convert screen vector (dx, dy) to CSS bearing angle (0 = up, 90 = right).
                    dx.atan2(-dy)
                }
            };
            // CSS bearing: 0rad = up (0, -1), pi/2 = right (1, 0), pi = down (0, 1).
            let ux = angle_rad.sin();
            let uy = -angle_rad.cos();
            let grad_len = (w * ux.abs() + h * uy.abs()).max(1e-3);
            let cx = origin_rect.x.raw() + w * 0.5;
            let cy = origin_rect.y.raw() + h * 0.5;
            let half = grad_len * 0.5;
            let x1 = cx - ux * half;
            let y1 = cy - uy * half;
            let x2 = cx + ux * half;
            let y2 = cy + uy * half;

            let (norm_stops, gx1, gy1, gx2, gy2) =
                normalize_linear_stops(stops, grad_len, x1, y1, x2, y2, *repeating);
            if norm_stops.len() >= 2 {
                out.push(DrawCommand::FillLinearGradient(Box::new(
                    LinearGradientCommand {
                        rect: paint_rect,
                        radii,
                        x1: Pt(gx1),
                        y1: Pt(gy1),
                        x2: Pt(gx2),
                        y2: Pt(gy2),
                        stops: norm_stops,
                        repeating: *repeating,
                        tag,
                    },
                )));
            }
        }
        ResolvedBackgroundLayer::RadialGradient {
            shape,
            size,
            position,
            stops,
            repeating,
        } => {
            let cx = origin_rect.x.raw() + position.x.resolve(origin_rect.width).raw();
            let cy = origin_rect.y.raw() + position.y.resolve(origin_rect.height).raw();
            let (rx, ry) = resolve_radial_radii(origin_rect, cx, cy, *shape, *size);
            let ref_len = rx.max(ry).max(1e-3);
            let (norm_stops, scaled_w, scaled_h) =
                normalize_radial_stops(stops, ref_len, (rx, ry), (cx, cy), paint_rect, *repeating);
            if norm_stops.len() >= 2 && scaled_w > 0.0 && scaled_h > 0.0 {
                out.push(DrawCommand::FillRadialGradient(Box::new(
                    RadialGradientCommand {
                        rect: paint_rect,
                        radii,
                        cx: Pt(cx),
                        cy: Pt(cy),
                        rx: Pt(scaled_w),
                        ry: Pt(scaled_h),
                        stops: norm_stops,
                        repeating: false,
                        tag,
                    },
                )));
            }
        }
        ResolvedBackgroundLayer::ConicGradient {
            from_angle,
            position,
            stops,
            repeating,
        } => {
            let cx = origin_rect.x.raw() + position.x.resolve(origin_rect.width).raw();
            let cy = origin_rect.y.raw() + position.y.resolve(origin_rect.height).raw();
            let (norm_stops, sweep_start_deg, sweep_end_deg) =
                normalize_conic_stops(stops, *repeating);
            if norm_stops.len() >= 2 {
                out.push(DrawCommand::FillConicGradient(Box::new(
                    ConicGradientCommand {
                        rect: paint_rect,
                        radii,
                        cx: Pt(cx),
                        cy: Pt(cy),
                        start_angle_deg: *from_angle,
                        sweep_start_deg,
                        sweep_end_deg,
                        stops: norm_stops,
                        repeating: *repeating,
                        tag,
                    },
                )));
            }
        }
        ResolvedBackgroundLayer::Image {
            source,
            natural_width,
            natural_height,
            size,
            position,
            repeat,
        } => {
            emit_background_image(
                paint_rect,
                origin_rect,
                radii,
                source,
                *natural_width,
                *natural_height,
                *size,
                *position,
                *repeat,
                tag,
                out,
            );
        }
    }
}

fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let ch =
        |x: u8, y: u8| -> u8 { (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8 };
    Color::rgba(ch(a.r, b.r), ch(a.g, b.g), ch(a.b, b.b), ch(a.a, b.a))
}

/// Crops/interpolates unclamped gradient stops onto `[0.0, 1.0]` so stops outside
/// `[0, 1]` accurately interpolate the boundary colors at `0.0` and `1.0`.
fn interpolate_stops_to_unit_range(raw: Vec<(f32, Color)>) -> Vec<(f32, Color)> {
    if raw.len() < 2 {
        return raw
            .into_iter()
            .map(|(p, c)| (p.clamp(0.0, 1.0), c))
            .collect();
    }
    if raw.iter().all(|(p, _)| (0.0..=1.0).contains(p)) {
        return raw;
    }
    let last_idx = raw.len() - 1;
    if raw[last_idx].0 <= 0.0 {
        let c = raw[last_idx].1;
        return vec![(0.0, c), (1.0, c)];
    }
    if raw[0].0 >= 1.0 {
        let c = raw[0].1;
        return vec![(0.0, c), (1.0, c)];
    }

    let mut out = Vec::with_capacity(raw.len() + 2);
    for idx in 0..raw.len() {
        let (p, c) = raw[idx];
        if p < 0.0 {
            if idx + 1 < raw.len() && raw[idx + 1].0 >= 0.0 {
                let (np, nc) = raw[idx + 1];
                let t = if np - p > 1e-6 { -p / (np - p) } else { 1.0 };
                let c0 = lerp_color(c, nc, t);
                out.push((0.0, c0));
                if np > 1.0 {
                    let t1 = if np - p > 1e-6 {
                        (1.0 - p) / (np - p)
                    } else {
                        1.0
                    };
                    out.push((1.0, lerp_color(c, nc, t1)));
                    break;
                }
            }
        } else if p <= 1.0 {
            if out.is_empty() && p > 0.0 {
                out.push((0.0, c));
            }
            out.push((p, c));
        } else {
            if idx > 0 && raw[idx - 1].0 < 1.0 {
                let (pp, pc) = raw[idx - 1];
                let t = if p - pp > 1e-6 {
                    (1.0 - pp) / (p - pp)
                } else {
                    0.0
                };
                out.push((1.0, lerp_color(pc, c, t)));
            }
            break;
        }
    }
    if out.len() == 1 {
        let c = out[0].1;
        return vec![(0.0, c), (1.0, c)];
    }
    out
}

fn normalize_linear_stops(
    stops: &[GradientStop],
    grad_len: f32,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    repeating: bool,
) -> (Vec<(f32, Color)>, f32, f32, f32, f32) {
    let raw = normalize_stops_unclamped(stops, grad_len);
    if !repeating || raw.len() < 2 {
        return (interpolate_stops_to_unit_range(raw), x1, y1, x2, y2);
    }
    let first = raw[0].0;
    let last = raw[raw.len() - 1].0;
    let span = last - first;
    if span <= 1e-4 {
        return (interpolate_stops_to_unit_range(raw), x1, y1, x2, y2);
    }
    let dx = x2 - x1;
    let dy = y2 - y1;
    let nx1 = x1 + dx * first;
    let ny1 = y1 + dy * first;
    let nx2 = x1 + dx * last;
    let ny2 = y1 + dy * last;
    let rescaled = raw
        .into_iter()
        .map(|(p, c)| (((p - first) / span).clamp(0.0, 1.0), c))
        .collect();
    (rescaled, nx1, ny1, nx2, ny2)
}

/// Maximum number of stops a repeating radial gradient may unroll into.
const MAX_UNROLLED_RADIAL_STOPS: f32 = 8192.0;

/// Average color of one gradient cycle, weighted by the distance between stops.
fn average_cycle_color(raw: &[(f32, Color)], span: f32) -> Color {
    let mut acc = [0.0_f32; 4];
    for pair in raw.windows(2) {
        let weight = (pair[1].0 - pair[0].0) / span * 0.5;
        for c in [pair[0].1, pair[1].1] {
            for (slot, ch) in acc.iter_mut().zip([c.r, c.g, c.b, c.a]) {
                *slot += f32::from(ch) * weight;
            }
        }
    }
    let [r, g, b, a] = acc.map(|v| v.round().clamp(0.0, 255.0) as u8);
    Color::rgba(r, g, b, a)
}

/// Resolves radial stops to `[0, 1]` offsets plus the `(rx, ry)` radii that offset `1.0` maps to.
///
/// PDF radial shadings only pad, so repeating gradients are unrolled: the `[first, last]` cycle is
/// tiled in both directions until it covers the center and the farthest corner of `paint_rect`.
fn normalize_radial_stops(
    stops: &[GradientStop],
    ref_len: f32,
    (rx, ry): (f32, f32),
    (cx, cy): (f32, f32),
    paint_rect: Rect,
    repeating: bool,
) -> (Vec<(f32, Color)>, f32, f32) {
    let raw = normalize_stops_unclamped(stops, ref_len);
    if !repeating || raw.len() < 2 || rx <= 0.0 || ry <= 0.0 {
        return (interpolate_stops_to_unit_range(raw), rx, ry);
    }
    let first = raw[0].0;
    let span = raw[raw.len() - 1].0 - first;
    if span <= 1e-4 {
        return (interpolate_stops_to_unit_range(raw), rx, ry);
    }

    let (left, top) = (paint_rect.x.raw(), paint_rect.y.raw());
    let dx = (left - cx)
        .abs()
        .max((left + paint_rect.width.raw() - cx).abs());
    let dy = (top - cy)
        .abs()
        .max((top + paint_rect.height.raw() - cy).abs());
    let outer = (dx / rx).hypot(dy / ry).max(1e-3);
    let first_cycle = (-first / span).floor();
    let last_cycle = ((outer - first) / span).ceil();
    let unrolled = (last_cycle - first_cycle) * raw.len() as f32;
    if !unrolled.is_finite() || unrolled > MAX_UNROLLED_RADIAL_STOPS {
        // Cycles too fine to resolve: paint their average color (CSS Images 3 §3.6).
        let avg = average_cycle_color(&raw, span);
        return (vec![(0.0, avg), (1.0, avg)], rx * outer, ry * outer);
    }

    let cycles = (last_cycle - first_cycle).max(1.0) as usize;
    let mut tiled = Vec::with_capacity(cycles * raw.len());
    let mut prev = f32::NEG_INFINITY;
    for cycle in 0..cycles {
        let shift = (first_cycle + cycle as f32) * span;
        for &(p, c) in &raw {
            // Rounding must not let one cycle's end land past the next cycle's start.
            prev = prev.max((p + shift) / outer);
            tiled.push((prev, c));
        }
    }
    (
        interpolate_stops_to_unit_range(tiled),
        rx * outer,
        ry * outer,
    )
}

/// Resolves conic stops to `[0, 1]` offsets plus the `(start, end)` sweep angles in degrees that
/// those offsets span. A repeating gradient sweeps exactly one cycle, which the backend repeats.
fn normalize_conic_stops(stops: &[GradientStop], repeating: bool) -> (Vec<(f32, Color)>, f32, f32) {
    let raw = normalize_stops_unclamped(stops, 100.0);
    if !repeating || raw.len() < 2 {
        return (interpolate_stops_to_unit_range(raw), 0.0, 360.0);
    }
    let first = raw[0].0;
    let last = raw[raw.len() - 1].0;
    let span = last - first;
    if span <= 1e-4 {
        return (interpolate_stops_to_unit_range(raw), 0.0, 360.0);
    }
    let rescaled = raw
        .into_iter()
        .map(|(p, c)| (((p - first) / span).clamp(0.0, 1.0), c))
        .collect();
    (rescaled, first * 360.0, last * 360.0)
}

fn normalize_stops_unclamped(stops: &[GradientStop], ref_len: f32) -> Vec<(f32, Color)> {
    if stops.len() < 2 {
        return Vec::new();
    }
    let mut positions: Vec<Option<f32>> = stops
        .iter()
        .map(|s| {
            s.position.map(|lp| match lp {
                pagedom_css::LengthOrPercent::Percent(p) => p / 100.0,
                pagedom_css::LengthOrPercent::Length(pt) => {
                    if ref_len > 0.0 {
                        pt.raw() / ref_len
                    } else {
                        0.0
                    }
                }
            })
        })
        .collect();

    if positions[0].is_none() {
        positions[0] = Some(0.0);
    }
    let last_idx = positions.len() - 1;
    if positions[last_idx].is_none() {
        positions[last_idx] = Some(1.0);
    }

    // Ensure non-decreasing specified stops per CSS Images 3 §3.4.3.
    let mut running_max = positions[0].unwrap_or(0.0);
    for slot in &mut positions {
        if let Some(p) = *slot {
            if p < running_max {
                *slot = Some(running_max);
            } else {
                running_max = p;
            }
        }
    }

    // Linearly interpolate any unspecified intermediate stops.
    let mut i = 0;
    while i < positions.len() {
        if positions[i].is_none() {
            let start_idx = i - 1;
            let start_val = positions[start_idx].unwrap_or(0.0);
            let mut end_idx = i + 1;
            while end_idx < positions.len() && positions[end_idx].is_none() {
                end_idx += 1;
            }
            let end_val = positions[end_idx].unwrap_or(1.0);
            let count = (end_idx - start_idx) as f32;
            for (offset, slot) in positions[(start_idx + 1)..end_idx].iter_mut().enumerate() {
                let t = ((offset + 1) as f32) / count;
                *slot = Some(start_val + (end_val - start_val) * t);
            }
            i = end_idx;
        } else {
            i += 1;
        }
    }

    positions
        .into_iter()
        .zip(stops.iter())
        .map(|(p, s)| (p.unwrap_or(0.0), s.color))
        .collect()
}

fn resolve_radial_radii(
    rect: Rect,
    cx: f32,
    cy: f32,
    shape: RadialShape,
    size: RadialSize,
) -> (f32, f32) {
    let left = (cx - rect.x.raw()).abs();
    let right = (rect.x.raw() + rect.width.raw() - cx).abs();
    let top = (cy - rect.y.raw()).abs();
    let bottom = (rect.y.raw() + rect.height.raw() - cy).abs();

    let min_x = left.min(right);
    let max_x = left.max(right);
    let min_y = top.min(bottom);
    let max_y = top.max(bottom);

    match size {
        RadialSize::Explicit(a, b) => {
            let rx = a.resolve(rect.width).raw().max(0.0);
            let ry = match b {
                Some(v) => v.resolve(rect.height).raw().max(0.0),
                None => rx,
            };
            (rx, ry)
        }
        RadialSize::ClosestSide => match shape {
            RadialShape::Circle => {
                let r = min_x.min(min_y);
                (r, r)
            }
            RadialShape::Ellipse => (min_x, min_y),
        },
        RadialSize::FarthestSide => match shape {
            RadialShape::Circle => {
                let r = max_x.max(max_y);
                (r, r)
            }
            RadialShape::Ellipse => (max_x, max_y),
        },
        RadialSize::ClosestCorner => match shape {
            RadialShape::Circle => {
                let r = min_x.hypot(min_y);
                (r, r)
            }
            RadialShape::Ellipse => {
                let scale = std::f32::consts::SQRT_2;
                (min_x * scale, min_y * scale)
            }
        },
        RadialSize::FarthestCorner => match shape {
            RadialShape::Circle => {
                let r = max_x.hypot(max_y);
                (r, r)
            }
            RadialShape::Ellipse => {
                let scale = std::f32::consts::SQRT_2;
                (max_x * scale, max_y * scale)
            }
        },
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn emit_background_image(
    paint_rect: Rect,
    origin_rect: Rect,
    radii: CornerRadii,
    source: &ImageSource,
    natural_w: Pt,
    natural_h: Pt,
    size: BackgroundSize,
    position: BackgroundPosition,
    repeat: BackgroundRepeat,
    tag: FragmentTag,
    out: &mut Vec<DrawCommand>,
) {
    let ow = origin_rect.width.raw();
    let oh = origin_rect.height.raw();
    let pw = paint_rect.width.raw();
    let ph = paint_rect.height.raw();
    if !ow.is_finite()
        || !oh.is_finite()
        || !pw.is_finite()
        || !ph.is_finite()
        || !origin_rect.x.raw().is_finite()
        || !origin_rect.y.raw().is_finite()
        || !paint_rect.x.raw().is_finite()
        || !paint_rect.y.raw().is_finite()
        || pw <= 0.0
        || ph <= 0.0
    {
        return;
    }
    let nw = if natural_w.raw().is_finite() {
        natural_w.raw().max(1.0)
    } else {
        return;
    };
    let nh = if natural_h.raw().is_finite() {
        natural_h.raw().max(1.0)
    } else {
        return;
    };
    let ratio = nw / nh;
    if !ratio.is_finite() || ratio <= 0.0 {
        return;
    }

    let (tile_w, tile_h) = match size {
        BackgroundSize::Auto => (nw, nh),
        BackgroundSize::Cover => {
            let s = (ow / nw).max(oh / nh);
            (nw * s, nh * s)
        }
        BackgroundSize::Contain => {
            let s = (ow / nw).min(oh / nh);
            (nw * s, nh * s)
        }
        BackgroundSize::Explicit(w_opt, h_opt) => match (w_opt, h_opt) {
            (Some(w_lp), Some(h_lp)) => (
                w_lp.resolve(origin_rect.width).raw().max(1.0),
                h_lp.resolve(origin_rect.height).raw().max(1.0),
            ),
            (Some(w_lp), None) => {
                let tw = w_lp.resolve(origin_rect.width).raw().max(1.0);
                (tw, (tw / ratio).max(1.0))
            }
            (None, Some(h_lp)) => {
                let th = h_lp.resolve(origin_rect.height).raw().max(1.0);
                ((th * ratio).max(1.0), th)
            }
            (None, None) => (nw, nh),
        },
    };

    if !tile_w.is_finite() || !tile_h.is_finite() || tile_w <= 0.0 || tile_h <= 0.0 {
        return;
    }

    // CSS `background-position` percentage aligns `p%` of image to `p%` of the origin box.
    let anchor_x = origin_rect.x.raw()
        + match position.x {
            pagedom_css::LengthOrPercent::Percent(p) => (ow - tile_w) * (p / 100.0),
            pagedom_css::LengthOrPercent::Length(pt) => pt.raw(),
        };
    let anchor_y = origin_rect.y.raw()
        + match position.y {
            pagedom_css::LengthOrPercent::Percent(p) => (oh - tile_h) * (p / 100.0),
            pagedom_css::LengthOrPercent::Length(pt) => pt.raw(),
        };
    if !anchor_x.is_finite() || !anchor_y.is_finite() {
        return;
    }

    let repeat_x = matches!(repeat, BackgroundRepeat::Repeat | BackgroundRepeat::RepeatX);
    let repeat_y = matches!(repeat, BackgroundRepeat::Repeat | BackgroundRepeat::RepeatY);

    let start_x = if repeat_x {
        let offset = (anchor_x - paint_rect.x.raw()).rem_euclid(tile_w);
        if offset == 0.0 || offset >= tile_w {
            paint_rect.x.raw()
        } else {
            paint_rect.x.raw() + offset - tile_w
        }
    } else {
        anchor_x
    };
    let start_y = if repeat_y {
        let offset = (anchor_y - paint_rect.y.raw()).rem_euclid(tile_h);
        if offset == 0.0 || offset >= tile_h {
            paint_rect.y.raw()
        } else {
            paint_rect.y.raw() + offset - tile_h
        }
    } else {
        anchor_y
    };

    let end_x = paint_rect.x.raw() + pw;
    let end_y = paint_rect.y.raw() + ph;
    if !start_x.is_finite() || !start_y.is_finite() || !end_x.is_finite() || !end_y.is_finite() {
        return;
    }

    out.push(DrawCommand::PushClip {
        rect: paint_rect,
        radii,
    });

    let mut y = start_y;
    let mut rows = 0_usize;
    while rows < MAX_BG_TILES_PER_AXIS {
        let mut x = start_x;
        let mut cols = 0_usize;
        while cols < MAX_BG_TILES_PER_AXIS {
            out.push(DrawCommand::DrawImage {
                rect: Rect {
                    x: Pt(x),
                    y: Pt(y),
                    width: Pt(tile_w),
                    height: Pt(tile_h),
                },
                clip_rect: None,
                source: source.clone(),
                tag,
            });
            cols += 1;
            if !repeat_x {
                break;
            }
            let next_x = x + tile_w;
            if !next_x.is_finite() || next_x <= x || next_x >= end_x {
                break;
            }
            x = next_x;
        }
        rows += 1;
        if !repeat_y {
            break;
        }
        let next_y = y + tile_h;
        if !next_y.is_finite() || next_y <= y || next_y >= end_y {
            break;
        }
        y = next_y;
    }

    out.push(DrawCommand::PopClip);
}

// ---------------------------------------------------------------------------
// Borders
// ---------------------------------------------------------------------------

fn emit_box_borders_with_cmyk(
    rect: Rect,
    borders: Borders,
    radii: CornerRadii,
    cmyk: BorderCmykColors,
    tag: FragmentTag,
    out: &mut Vec<DrawCommand>,
) {
    if !radii.is_zero()
        && borders.top == borders.right
        && borders.right == borders.bottom
        && borders.bottom == borders.left
        && cmyk.top == cmyk.right
        && cmyk.right == cmyk.bottom
        && cmyk.bottom == cmyk.left
    {
        let side = borders.top;
        let bw = side.effective_width().raw();
        if bw > 0.0 && side.color.a > 0 && rect.width.raw() > bw && rect.height.raw() > bw {
            if side.style == BorderStyle::Double && bw >= 2.25 {
                let stroke_w = (bw / 3.0).max(0.75);
                let outer_inset = stroke_w * 0.5;
                let inner_inset = bw - stroke_w * 0.5;
                for inset in [outer_inset, inner_inset] {
                    let inset_rect = Rect {
                        x: Pt(rect.x.raw() + inset),
                        y: Pt(rect.y.raw() + inset),
                        width: Pt((rect.width.raw() - inset * 2.0).max(0.0)),
                        height: Pt((rect.height.raw() - inset * 2.0).max(0.0)),
                    };
                    let inset_radii = CornerRadii {
                        top_left: Pt((radii.top_left.raw() - inset).max(0.0)),
                        top_right: Pt((radii.top_right.raw() - inset).max(0.0)),
                        bottom_right: Pt((radii.bottom_right.raw() - inset).max(0.0)),
                        bottom_left: Pt((radii.bottom_left.raw() - inset).max(0.0)),
                    };
                    out.push(DrawCommand::StrokeRoundedRect {
                        rect: inset_rect,
                        radii: inset_radii,
                        width: Pt(stroke_w),
                        style: BorderStyle::Solid,
                        color: side.color,
                        cmyk: cmyk.top.map(Box::new),
                        tag,
                    });
                }
                return;
            }
            let half = bw * 0.5;
            let inset_rect = Rect {
                x: Pt(rect.x.raw() + half),
                y: Pt(rect.y.raw() + half),
                width: Pt((rect.width.raw() - bw).max(0.0)),
                height: Pt((rect.height.raw() - bw).max(0.0)),
            };
            let inset_radii = CornerRadii {
                top_left: Pt((radii.top_left.raw() - half).max(0.0)),
                top_right: Pt((radii.top_right.raw() - half).max(0.0)),
                bottom_right: Pt((radii.bottom_right.raw() - half).max(0.0)),
                bottom_left: Pt((radii.bottom_left.raw() - half).max(0.0)),
            };
            out.push(DrawCommand::StrokeRoundedRect {
                rect: inset_rect,
                radii: inset_radii,
                width: Pt(bw),
                style: side.style,
                color: side.color,
                cmyk: cmyk.top.map(Box::new),
                tag,
            });
            return;
        }
    }
    emit_borders_with_cmyk(rect, borders, cmyk, tag, out);
}

fn emit_borders_with_cmyk(
    rect: Rect,
    borders: Borders,
    cmyk: BorderCmykColors,
    tag: FragmentTag,
    out: &mut Vec<DrawCommand>,
) {
    let x = rect.x.raw();
    let y = rect.y.raw();
    let w = rect.width.raw();
    let h = rect.height.raw();

    if w <= 0.0 || h <= 0.0 {
        return;
    }

    emit_horizontal_border(x, y, w, borders.top, cmyk.top, true, tag, out);
    emit_horizontal_border(x, y + h, w, borders.bottom, cmyk.bottom, false, tag, out);
    emit_vertical_border(x, y, h, borders.left, cmyk.left, true, tag, out);
    emit_vertical_border(x + w, y, h, borders.right, cmyk.right, false, tag, out);
}

#[allow(clippy::too_many_arguments)]
fn emit_horizontal_border(
    x: f32,
    edge_y: f32,
    length: f32,
    side: BorderSide,
    cmyk: Option<CmykColor>,
    inward_down: bool,
    tag: FragmentTag,
    out: &mut Vec<DrawCommand>,
) {
    let bw = side.effective_width().raw();
    if bw <= 0.0 || side.color.a == 0 {
        return;
    }

    let top_y = if inward_down { edge_y } else { edge_y - bw };

    match side.style {
        BorderStyle::None | BorderStyle::Hidden => {}
        BorderStyle::Solid => {
            out.push(DrawCommand::FillRect {
                rect: Rect {
                    x: Pt(x),
                    y: Pt(top_y),
                    width: Pt(length),
                    height: Pt(bw),
                },
                color: side.color,
                cmyk: cmyk.map(Box::new),
                tag,
            });
        }
        BorderStyle::Double => {
            if bw >= 2.25 {
                let stripe = bw / 3.0;
                out.push(DrawCommand::FillRect {
                    rect: Rect {
                        x: Pt(x),
                        y: Pt(top_y),
                        width: Pt(length),
                        height: Pt(stripe),
                    },
                    color: side.color,
                    cmyk: cmyk.map(Box::new),
                    tag,
                });
                out.push(DrawCommand::FillRect {
                    rect: Rect {
                        x: Pt(x),
                        y: Pt(top_y + bw - stripe),
                        width: Pt(length),
                        height: Pt(stripe),
                    },
                    color: side.color,
                    cmyk: cmyk.map(Box::new),
                    tag,
                });
            } else {
                out.push(DrawCommand::FillRect {
                    rect: Rect {
                        x: Pt(x),
                        y: Pt(top_y),
                        width: Pt(length),
                        height: Pt(bw),
                    },
                    color: side.color,
                    cmyk: cmyk.map(Box::new),
                    tag,
                });
            }
        }
        BorderStyle::Dashed | BorderStyle::Dotted => {
            let cy = top_y + bw * 0.5;
            out.push(DrawCommand::StrokeLine {
                x1: Pt(x),
                y1: Pt(cy),
                x2: Pt(x + length),
                y2: Pt(cy),
                width: Pt(bw),
                style: side.style,
                color: side.color,
                cmyk: cmyk.map(Box::new),
                tag,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_vertical_border(
    edge_x: f32,
    y: f32,
    length: f32,
    side: BorderSide,
    cmyk: Option<CmykColor>,
    inward_right: bool,
    tag: FragmentTag,
    out: &mut Vec<DrawCommand>,
) {
    let bw = side.effective_width().raw();
    if bw <= 0.0 || side.color.a == 0 {
        return;
    }

    let left_x = if inward_right { edge_x } else { edge_x - bw };

    match side.style {
        BorderStyle::None | BorderStyle::Hidden => {}
        BorderStyle::Solid => {
            out.push(DrawCommand::FillRect {
                rect: Rect {
                    x: Pt(left_x),
                    y: Pt(y),
                    width: Pt(bw),
                    height: Pt(length),
                },
                color: side.color,
                cmyk: cmyk.map(Box::new),
                tag,
            });
        }
        BorderStyle::Double => {
            if bw >= 2.25 {
                let stripe = bw / 3.0;
                out.push(DrawCommand::FillRect {
                    rect: Rect {
                        x: Pt(left_x),
                        y: Pt(y),
                        width: Pt(stripe),
                        height: Pt(length),
                    },
                    color: side.color,
                    cmyk: cmyk.map(Box::new),
                    tag,
                });
                out.push(DrawCommand::FillRect {
                    rect: Rect {
                        x: Pt(left_x + bw - stripe),
                        y: Pt(y),
                        width: Pt(stripe),
                        height: Pt(length),
                    },
                    color: side.color,
                    cmyk: cmyk.map(Box::new),
                    tag,
                });
            } else {
                out.push(DrawCommand::FillRect {
                    rect: Rect {
                        x: Pt(left_x),
                        y: Pt(y),
                        width: Pt(bw),
                        height: Pt(length),
                    },
                    color: side.color,
                    cmyk: cmyk.map(Box::new),
                    tag,
                });
            }
        }
        BorderStyle::Dashed | BorderStyle::Dotted => {
            let cx = left_x + bw * 0.5;
            out.push(DrawCommand::StrokeLine {
                x1: Pt(cx),
                y1: Pt(y),
                x2: Pt(cx),
                y2: Pt(y + length),
                width: Pt(bw),
                style: side.style,
                color: side.color,
                cmyk: cmyk.map(Box::new),
                tag,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pagedom_css::PageStyle;
    use pagedom_layout::Fragment;

    #[test]
    fn paints_box_fill_and_mixed_border_styles() {
        let page = PageFragment {
            page_number: 1,
            display_page_number: 1,
            page_counter_style: CounterStyle::Decimal,
            page_name: None,
            is_blank: false,
            style: PageStyle::default(),
            prepress: pagedom_layout::PrepressSettings::default(),
            links: Vec::new(),
            fragments: vec![Fragment {
                rect: Rect {
                    x: Pt(20.0),
                    y: Pt(30.0),
                    width: Pt(100.0),
                    height: Pt(50.0),
                },
                kind: FragmentKind::Box {
                    background: Color::rgb(240, 240, 240),
                    background_layers: Vec::new(),
                    borders: Borders {
                        top: BorderSide {
                            width: Pt(2.0),
                            style: BorderStyle::Solid,
                            color: Color::BLACK,
                        },
                        bottom: BorderSide {
                            width: Pt(1.0),
                            style: BorderStyle::Dashed,
                            color: Color::rgb(100, 100, 100),
                        },
                        left: BorderSide {
                            width: Pt(3.0),
                            style: BorderStyle::Double,
                            color: Color::rgb(37, 99, 235),
                        },
                        right: BorderSide::default(),
                    },
                    border_radius: CornerRadii::default(),
                    box_shadows: Vec::new(),
                },
                tag: FragmentTag::None,
            }],
        };

        let dl = paint_page(&page);
        // 1 fill + 1 solid top + 1 dashed bottom + 2 double-left stripes = 5 commands.
        assert_eq!(dl.commands.len(), 5);
        assert!(matches!(dl.commands[0], DrawCommand::FillRect { .. }));
        assert!(matches!(
            dl.commands[2],
            DrawCommand::StrokeLine {
                style: BorderStyle::Dashed,
                ..
            }
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn paints_gradients_shadows_decorations_and_state_stack() {
        use pagedom_css::{GradientStop, LengthOrPercent};
        use pagedom_layout::Fragment;

        let page = PageFragment {
            page_number: 1,
            display_page_number: 1,
            page_counter_style: CounterStyle::Decimal,
            page_name: None,
            is_blank: false,
            style: PageStyle::default(),
            prepress: pagedom_layout::PrepressSettings::default(),
            links: Vec::new(),
            fragments: vec![
                Fragment {
                    rect: Rect {
                        x: Pt(10.0),
                        y: Pt(10.0),
                        width: Pt(120.0),
                        height: Pt(60.0),
                    },
                    kind: FragmentKind::PushTransform([1.0, 0.0, 0.0, 1.0, 5.0, 5.0]),
                    tag: FragmentTag::None,
                },
                Fragment {
                    rect: Rect {
                        x: Pt(10.0),
                        y: Pt(10.0),
                        width: Pt(120.0),
                        height: Pt(60.0),
                    },
                    kind: FragmentKind::PushOpacity(0.5),
                    tag: FragmentTag::None,
                },
                Fragment {
                    rect: Rect {
                        x: Pt(10.0),
                        y: Pt(10.0),
                        width: Pt(120.0),
                        height: Pt(60.0),
                    },
                    kind: FragmentKind::Box {
                        background: Color::WHITE,
                        background_layers: vec![ResolvedBackgroundLayer::LinearGradient {
                            direction: GradientDirection::Angle(90.0),
                            stops: vec![
                                GradientStop {
                                    color: Color::rgb(255, 0, 0),
                                    position: None,
                                },
                                GradientStop {
                                    color: Color::rgb(0, 0, 255),
                                    position: Some(LengthOrPercent::Percent(100.0)),
                                },
                            ],
                            repeating: false,
                        }],
                        borders: Borders::default(),
                        border_radius: CornerRadii::uniform(Pt(6.0)),
                        box_shadows: vec![
                            BoxShadow {
                                inset: false,
                                offset_x: Pt(0.0),
                                offset_y: Pt(4.0),
                                blur_radius: Pt(8.0),
                                spread_radius: Pt::ZERO,
                                color: Color::rgba(0, 0, 0, 80),
                            },
                            BoxShadow {
                                inset: true,
                                offset_x: Pt(0.0),
                                offset_y: Pt(1.0),
                                blur_radius: Pt(0.0),
                                spread_radius: Pt(1.0),
                                color: Color::rgba(255, 255, 255, 128),
                            },
                        ],
                    },
                    tag: FragmentTag::None,
                },
                Fragment {
                    rect: Rect::default(),
                    kind: FragmentKind::PopOpacity,
                    tag: FragmentTag::None,
                },
                Fragment {
                    rect: Rect::default(),
                    kind: FragmentKind::PopTransform,
                    tag: FragmentTag::None,
                },
            ],
        };

        let dl = paint_page(&page);
        assert!(
            dl.commands
                .iter()
                .any(|c| matches!(c, DrawCommand::FillLinearGradient(_)))
        );
        assert!(
            dl.commands
                .iter()
                .any(|c| matches!(c, DrawCommand::PushClipOut { .. }))
        );
        assert!(
            dl.commands
                .iter()
                .any(|c| matches!(c, DrawCommand::FillRoundedRing(_)))
        );
        assert!(
            dl.commands
                .iter()
                .any(|c| matches!(c, DrawCommand::PushOpacity(_)))
        );
        assert!(
            dl.commands
                .iter()
                .any(|c| matches!(c, DrawCommand::PushTransform(_)))
        );
    }

    #[test]
    fn paints_double_outline_without_redundant_cmyk_and_insets_inner_radii() {
        let mut cmds = Vec::new();
        let rect = Rect {
            x: Pt(20.0),
            y: Pt(20.0),
            width: Pt(80.0),
            height: Pt(40.0),
        };
        let side = BorderSide {
            width: Pt(6.0),
            style: BorderStyle::Double,
            color: Color::rgb(15, 23, 42),
        };
        emit_outline(
            rect,
            side,
            Pt(2.0),
            CornerRadii::uniform(Pt(6.0)),
            None,
            FragmentTag::Artifact(ArtifactKind::Layout),
            &mut cmds,
        );
        assert_eq!(cmds.len(), 2, "expected 2 strokes with no SetActiveCmyk");
        let (outer_r, inner_r) = match (&cmds[0], &cmds[1]) {
            (
                DrawCommand::StrokeRoundedRect { radii: o, .. },
                DrawCommand::StrokeRoundedRect { radii: i, .. },
            ) => (o.top_left.raw(), i.top_left.raw()),
            other => panic!("unexpected outline commands: {other:?}"),
        };
        assert!(
            outer_r > inner_r,
            "outer double outline radius ({outer_r}) must exceed inner ({inner_r})"
        );
    }

    #[test]
    fn draw_command_size_stays_within_budget() {
        let size = std::mem::size_of::<DrawCommand>();
        assert!(
            size <= 64,
            "DrawCommand grew to {size} bytes (budget <= 64 bytes, plan <= 96 bytes)"
        );
        let run_size = std::mem::size_of::<PaintedGlyphRun>();
        assert!(
            run_size <= 24,
            "PaintedGlyphRun grew to {run_size} bytes (budget <= 24 bytes)"
        );
    }

    #[test]
    fn blurred_text_shadow_shares_glyph_run_data_arc() {
        use pagedom_css::TextShadow;
        use pagedom_layout::{RunDecorations, ShapedGlyph, ShapedGlyphRun};

        let font = FontRef {
            id: 1,
            data: Arc::new(Vec::<u8>::new()),
            index: 0,
            variations: Vec::new(),
        };
        let run = ShapedGlyphRun {
            font,
            font_size: Pt(12.0),
            color: Color::BLACK,
            x_offset: Pt::ZERO,
            baseline_offset: Pt(10.0),
            advance: Pt(10.0),
            text: String::from("Hi"),
            glyphs: vec![ShapedGlyph {
                glyph_id: 1,
                x_advance: 6.0,
                x_offset: 0.0,
                y_offset: 0.0,
                text_range: 0..1,
            }],
            decorations: RunDecorations::default(),
            visible: true,
            cmyk_color: None,
            text_shadows: vec![TextShadow {
                offset_x: Pt(1.0),
                offset_y: Pt(1.0),
                blur_radius: Pt(3.0),
                color: Some(Color::rgba(0, 0, 0, 120)),
            }],
            link_href: None,
            struct_node: None,
            link_struct_node: None,
        };
        let page = PageFragment {
            page_number: 1,
            display_page_number: 1,
            page_counter_style: CounterStyle::Decimal,
            page_name: None,
            is_blank: false,
            style: PageStyle::default(),
            prepress: pagedom_layout::PrepressSettings::default(),
            links: Vec::new(),
            fragments: vec![Fragment {
                rect: Rect {
                    x: Pt(10.0),
                    y: Pt(10.0),
                    width: Pt(50.0),
                    height: Pt(14.0),
                },
                kind: FragmentKind::TextLine {
                    runs: vec![run],
                    baseline: Pt(10.0),
                },
                tag: FragmentTag::None,
            }],
        };

        let dl = paint_page(&page);
        let glyph_cmds: Vec<&PaintedGlyphRun> = dl
            .commands
            .iter()
            .filter_map(|c| match c {
                DrawCommand::DrawGlyphRun { run, .. } => Some(run),
                _ => None,
            })
            .collect();
        // 8 halo ring + 1 core + 1 main text run = 10 commands sharing 1 Arc<GlyphRunData>.
        assert_eq!(glyph_cmds.len(), 10);
        let first_ptr = Arc::as_ptr(&glyph_cmds[0].data);
        for g in &glyph_cmds[1..] {
            assert_eq!(Arc::as_ptr(&g.data), first_ptr);
        }
        assert_eq!(Arc::strong_count(&glyph_cmds[0].data), 10);
    }

    #[test]
    fn step4_paint_radii_double_border_gradients_and_cmyk_filter() {
        // 1. Outset spread preserves sharp corners (radius 0 stays 0).
        let sharp = adjust_radii(CornerRadii::default(), 10.0);
        assert!(
            sharp.is_zero(),
            "sharp corners must remain radius 0 on outset spread"
        );

        let rounded = adjust_radii(CornerRadii::uniform(Pt(4.0)), 6.0);
        assert!((rounded.top_left.raw() - 10.0).abs() < 1e-4);

        // 2. Uniform rounded `border-style: double` emits two concentric strokes.
        let mut cmds = Vec::new();
        let side = BorderSide {
            width: Pt(6.0),
            style: BorderStyle::Double,
            color: Color::BLACK,
        };
        emit_box_borders_with_cmyk(
            Rect {
                x: Pt(0.0),
                y: Pt(0.0),
                width: Pt(100.0),
                height: Pt(60.0),
            },
            Borders {
                top: side,
                right: side,
                bottom: side,
                left: side,
            },
            CornerRadii::uniform(Pt(8.0)),
            BorderCmykColors::default(),
            FragmentTag::None,
            &mut cmds,
        );
        let stroke_count = cmds
            .iter()
            .filter(|c| matches!(c, DrawCommand::StrokeRoundedRect { .. }))
            .count();
        assert_eq!(stroke_count, 2, "double rounded border must emit 2 rings");

        // 3. Out-of-range gradient stop interpolation produces exact boundary color at 0.0 / 1.0.
        let interp = interpolate_stops_to_unit_range(vec![
            (-0.5, Color::rgb(0, 0, 0)),
            (0.5, Color::rgb(200, 100, 0)),
            (1.5, Color::rgb(200, 200, 200)),
        ]);
        assert!((interp[0].0 - 0.0).abs() < 1e-5);
        assert_eq!(interp[0].1, Color::rgb(100, 50, 0));
        assert!((interp[interp.len() - 1].0 - 1.0).abs() < 1e-5);
        assert_eq!(interp[interp.len() - 1].1, Color::rgb(200, 150, 100));

        // 4. CSS filter clears CMYK on StrokeWavyLine.
        let mut wavy_cmds = vec![DrawCommand::StrokeWavyLine {
            x1: Pt(0.0),
            y1: Pt(10.0),
            x2: Pt(50.0),
            width: Pt(1.0),
            color: Color::rgb(255, 0, 0),
            cmyk: Some(Box::new(CmykColor {
                c: 0.0,
                m: 1.0,
                y: 1.0,
                k: 0.0,
                a: 1.0,
            })),
            tag: FragmentTag::None,
        }];
        apply_color_matrix_to_commands(&mut wavy_cmds, pagedom_css::ColorMatrix::grayscale(1.0));
        match &wavy_cmds[0] {
            DrawCommand::StrokeWavyLine { cmyk, .. } => assert!(cmyk.is_none()),
            _ => panic!("expected StrokeWavyLine"),
        }
    }

    fn pct_stop(color: Color, pct: f32) -> GradientStop {
        GradientStop {
            color,
            position: Some(pagedom_css::LengthOrPercent::Percent(pct)),
        }
    }

    /// Samples piecewise-linear stops at `t`, taking the later stop at hard edges.
    fn sample(stops: &[(f32, Color)], t: f32) -> Color {
        let idx = stops.partition_point(|(p, _)| *p <= t);
        if idx == 0 {
            return stops[0].1;
        }
        if idx == stops.len() {
            return stops[idx - 1].1;
        }
        let ((p0, c0), (p1, c1)) = (stops[idx - 1], stops[idx]);
        lerp_color(c0, c1, (t - p0) / (p1 - p0))
    }

    #[test]
    fn repeating_radial_gradient_unrolls_true_first_to_last_period() {
        let red = Color::rgb(255, 0, 0);
        let blue = Color::rgb(0, 0, 255);
        let rect = Rect {
            x: Pt(0.0),
            y: Pt(0.0),
            width: Pt(200.0),
            height: Pt(200.0),
        };
        let (stops, rx, ry) = normalize_radial_stops(
            &[pct_stop(red, 20.0), pct_stop(blue, 40.0)],
            100.0,
            (100.0, 100.0),
            (100.0, 100.0),
            rect,
            true,
        );
        // Offset 1.0 reaches the farthest corner, so padding never shows.
        let outer = std::f32::consts::SQRT_2;
        assert!((rx - 100.0 * outer).abs() < 1e-2 && (ry - rx).abs() < 1e-4);
        assert!((stops[0].0).abs() < 1e-6);
        assert!((stops[stops.len() - 1].0 - 1.0).abs() < 1e-6);
        assert!(stops.windows(2).all(|w| w[0].0 <= w[1].0));

        // Period is 0.2 of the gradient radius, phase-aligned to 0.2: quarter points of
        // every cycle, including the one between the center and `first`, match.
        for cycle in 0_u8..7 {
            let base = f32::from(cycle) * 0.2;
            for (frac, expected) in [(0.25, (191, 64)), (0.75, (64, 191))] {
                let c = sample(&stops, (base + 0.2 * frac) / outer);
                assert!(
                    c.r.abs_diff(expected.0) <= 1 && c.b.abs_diff(expected.1) <= 1,
                    "cycle {cycle} at {frac}: {c:?}"
                );
            }
        }

        // A sub-resolution period collapses to the average color instead of exploding.
        let (fine, _, _) = normalize_radial_stops(
            &[pct_stop(red, 0.0), pct_stop(blue, 0.02)],
            100.0,
            (100.0, 100.0),
            (100.0, 100.0),
            rect,
            true,
        );
        assert_eq!(fine.len(), 2);
        assert_eq!(fine[0].1, Color::rgb(128, 0, 128));
    }

    #[test]
    fn repeating_conic_gradient_sweeps_exactly_one_cycle() {
        let red = Color::rgb(255, 0, 0);
        let blue = Color::rgb(0, 0, 255);
        let quarter = [pct_stop(red, 0.0), pct_stop(blue, 25.0)];
        let (stops, start, end) = normalize_conic_stops(&quarter, true);
        assert_eq!(stops, vec![(0.0, red), (1.0, blue)]);
        assert!(start.abs() < 1e-4 && (end - 90.0).abs() < 1e-3);

        // A non-zero first stop offsets the cycle instead of being shifted to 0deg.
        let (stops, start, end) =
            normalize_conic_stops(&[pct_stop(red, 12.5), pct_stop(blue, 25.0)], true);
        assert_eq!(stops, vec![(0.0, red), (1.0, blue)]);
        assert!((start - 45.0).abs() < 1e-3 && (end - 90.0).abs() < 1e-3);

        // Non-repeating gradients always span the full circle.
        let (stops, start, end) = normalize_conic_stops(&quarter, false);
        assert!((stops[1].0 - 0.25).abs() < 1e-6);
        assert!(start.abs() < 1e-4 && (end - 360.0).abs() < 1e-3);
    }
}
