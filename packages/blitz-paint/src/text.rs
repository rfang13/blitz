use anyrender::{AntiAliasing, PaintScene};
use blitz_dom::CopyStyleGetters;
use blitz_dom::{BaseDocument, NodeId, node::TextBrush};
use kurbo::{Affine, Insets, Rect, Vec2};
use parley::{Affinity, Cursor, GlyphRun, Layout, Line, PositionedLayoutItem, Selection};
use peniko::Fill;
use smallvec::SmallVec;
use std::sync::Arc;
use style::values::computed::{BorderCornerRadius, BorderStyle, CSSPixelLength};

use crate::color::{Color, ToColorColor as _};
use crate::kurbo_css::{CssBox, Edge, NonUniformRoundedRectRadii};
use crate::text_decorations::{
    DecorationRunGeometry, DecorationStackEntry, LineDecoration, ResolvedDecoration,
    ResolvedTextShadow, WinAscentCache, draw_line_text_shadows, flush_line_decorations,
    resolve_decoration_entry,
};
use crate::{FONT_EMBOLDEN_ENABLED, SELECTION_COLOR};

/// Draw the backgrounds and borders (including `border-radius`) of non-atomic inline elements
/// (e.g. `<span style="background: ...; border: ...; border-radius: ...">`).
///
/// Runs belonging to the same inline ancestor on a line are merged into a single fragment
/// rectangle (painted outermost-to-innermost) so that inline boxes spanning multiple font
/// runs or nested elements (such as `<span>hello <strong>world</strong></span>`) get one
/// continuous rounded background and border without internal seams.
///
/// The inline root's own background and border are painted separately (as a normal block box),
/// so ancestors at or above `inline_root_id` are skipped.
pub(crate) fn draw_inline_backgrounds<'a>(
    scene: &mut impl PaintScene,
    lines: impl Iterator<Item = Line<'a, TextBrush>>,
    doc: &BaseDocument,
    transform: Affine,
    scale: f64,
    inline_root_id: NodeId,
) {
    let mut ancestors: SmallVec<[NodeId; 8]> = SmallVec::new();
    // Per-line merged fragments: `(node_id, depth_from_root, content_rect)`.
    let mut line_boxes: SmallVec<[(NodeId, usize, Rect); 8]> = SmallVec::new();

    for line in lines {
        line_boxes.clear();

        for item in line.items() {
            let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };

            let run_node_id = glyph_run.style().brush.id;
            if run_node_id == inline_root_id {
                continue;
            }

            ancestors.clear();
            let mut walk_id = Some(run_node_id);
            while let Some(id) = walk_id {
                if id == inline_root_id {
                    break;
                }
                ancestors.push(id);
                walk_id = doc.get_node(id).and_then(|node| node.parent);
            }
            if ancestors.is_empty() {
                continue;
            }
            ancestors.reverse();

            let (rel_dx, rel_dy) = doc
                .get_node(run_node_id)
                .map(|node| node.inline_relative_offset(inline_root_id))
                .unwrap_or((0.0, 0.0));
            let span_m = glyph_run.span_metrics();
            let font_m = glyph_run.run().font_metrics();
            let (ascent, descent) = if span_m.ascent + span_m.descent > 0.0 {
                (span_m.ascent as f64, span_m.descent as f64)
            } else {
                (font_m.ascent as f64, font_m.descent as f64)
            };
            let x = glyph_run.offset() as f64 + rel_dx as f64 * scale;
            let w = glyph_run.advance() as f64;
            let baseline = glyph_run.baseline() as f64 + rel_dy as f64 * scale;
            let y0 = baseline - ascent;
            let y1 = baseline + descent;
            let run_rect = Rect::new(x, y0, x + w, y1);

            for (depth, &aid) in ancestors.iter().enumerate() {
                if let Some(entry) = line_boxes.iter_mut().find(|(id, _, _)| *id == aid) {
                    entry.2 = entry.2.union(run_rect);
                } else {
                    line_boxes.push((aid, depth, run_rect));
                }
            }
        }

        // Paint outer inline ancestors before inner ones so nested spans layer naturally.
        line_boxes.sort_by_key(|&(_, depth, _)| depth);

        for &(node_id, _, content_rect) in &line_boxes {
            let Some(styles) = doc.get_node(node_id).and_then(|node| node.primary_styles()) else {
                continue;
            };

            let current_color = styles.clone_color();
            let bg_color = styles
                .get_background()
                .background_color
                .resolve_to_absolute(&current_color)
                .as_srgb_color();
            let has_bg = bg_color.components[3] > 0.0;

            let border = styles.get_border();
            let side_width = |w: &style::values::computed::BorderSideWidth, st: BorderStyle| {
                if st.none_or_hidden() {
                    0.0
                } else {
                    w.0.to_f64_px() * scale
                }
            };
            let bt = side_width(&border.border_top_width, border.border_top_style);
            let br = side_width(&border.border_right_width, border.border_right_style);
            let bb = side_width(&border.border_bottom_width, border.border_bottom_style);
            let bl = side_width(&border.border_left_width, border.border_left_style);
            let has_border = bt > 0.0 || br > 0.0 || bb > 0.0 || bl > 0.0;

            if !has_bg && !has_border {
                continue;
            }

            let padding = styles.get_padding();
            let pt = (padding.padding_top.0.resolve(CSSPixelLength::new(0.0)).px() as f64).max(0.0)
                * scale;
            let pb = (padding
                .padding_bottom
                .0
                .resolve(CSSPixelLength::new(0.0))
                .px() as f64)
                .max(0.0)
                * scale;

            let border_box = Rect::new(
                content_rect.x0 - bl,
                content_rect.y0 - pt - bt,
                content_rect.x1 + br,
                content_rect.y1 + pb + bb,
            );
            let css_w = if scale > 0.0 {
                (border_box.width() / scale) as f32
            } else {
                0.0
            };
            let css_h = if scale > 0.0 {
                (border_box.height() / scale) as f32
            } else {
                0.0
            };
            let resolve_w = CSSPixelLength::new(css_w);
            let resolve_h = CSSPixelLength::new(css_h);
            let resolve_radii = |radius: &BorderCornerRadius| -> Vec2 {
                Vec2 {
                    x: scale * radius.0.width.0.resolve(resolve_w).px() as f64,
                    y: scale * radius.0.height.0.resolve(resolve_h).px() as f64,
                }
            };
            let border_radii = NonUniformRoundedRectRadii {
                top_left: resolve_radii(&border.border_top_left_radius),
                top_right: resolve_radii(&border.border_top_right_radius),
                bottom_right: resolve_radii(&border.border_bottom_right_radius),
                bottom_left: resolve_radii(&border.border_bottom_left_radius),
            };
            let frame = CssBox::new(
                border_box,
                Insets {
                    x0: bl,
                    y0: bt,
                    x1: br,
                    y1: bb,
                },
                Insets {
                    x0: 0.0,
                    y0: pt,
                    x1: 0.0,
                    y1: pb,
                },
                0.0,
                border_radii,
            );

            if has_bg {
                scene.fill(
                    Fill::NonZero,
                    transform,
                    bg_color,
                    None,
                    &frame.border_box_shape(),
                    AntiAliasing::Enabled,
                );
            }

            if has_border {
                let edges = [
                    (
                        Edge::Top,
                        bt,
                        border.border_top_style,
                        &border.border_top_color,
                    ),
                    (
                        Edge::Right,
                        br,
                        border.border_right_style,
                        &border.border_right_color,
                    ),
                    (
                        Edge::Bottom,
                        bb,
                        border.border_bottom_style,
                        &border.border_bottom_color,
                    ),
                    (
                        Edge::Left,
                        bl,
                        border.border_left_style,
                        &border.border_left_color,
                    ),
                ];
                for (edge, width, edge_style, edge_color) in edges {
                    if width <= 0.0 || edge_style.none_or_hidden() {
                        continue;
                    }
                    let color = edge_color
                        .resolve_to_absolute(&current_color)
                        .as_srgb_color();
                    if color.components[3] <= 0.0 {
                        continue;
                    }
                    let path = frame.border_edge_shape(edge);
                    scene.fill(
                        Fill::NonZero,
                        transform,
                        color,
                        None,
                        &path,
                        AntiAliasing::Enabled,
                    );
                }
            }
        }
    }
}

/// Per glyph run values recorded while walking a line, so the line can be painted in
/// passes (shadows beneath, then glyphs) without re-resolving styles.
pub(crate) struct RunRecord {
    pub(crate) fill_color: Color,
    pub(crate) shadows: Option<Arc<[ResolvedTextShadow]>>,
    pub(crate) rel_offset: Vec2,
}

/// Reusable scratch storage for drawing text across all inline formatting contexts in a
/// document. The vectors are cleared between uses without releasing their allocations.
#[derive(Default)]
pub(crate) struct DrawTextContext {
    stack: Vec<DecorationStackEntry>,
    path_scratch: Vec<NodeId>,
    deco_boxes: Vec<LineDecoration>,
    run_records: Vec<RunRecord>,
    win_ascent_ratios: WinAscentCache,
}

#[derive(Clone, Copy)]
pub(crate) struct TextPaintOptions {
    pub scale: f64,
    pub brush_override: Option<Color>,
}

pub(crate) fn stroke_text<'a>(
    scene: &mut impl PaintScene,
    lines: impl Iterator<Item = Line<'a, TextBrush>>,
    doc: &BaseDocument,
    transform: Affine,
    options: TextPaintOptions,
    inline_root_id: NodeId,
    context: &mut DrawTextContext,
) {
    let TextPaintOptions {
        scale,
        brush_override,
    } = options;
    let DrawTextContext {
        stack,
        path_scratch,
        deco_boxes,
        run_records,
        win_ascent_ratios,
    } = context;
    stack.clear();
    path_scratch.clear();
    deco_boxes.clear();
    run_records.clear();

    // Persistent stack mirroring the ancestor path (inline root -> current run's
    // node) as we walk the runs. The `text-decoration-*` properties are *not*
    // inherited; instead a decoration set on an ancestor is propagated to the
    // descendant text it wraps. Rather than re-resolving styles for the whole
    // ancestor chain on every run, we cache each node's resolved values here and,
    // for each run, only resolve styles for the nodes newly descended into (popping
    // as we ascend). `path_scratch` is a reusable buffer for the run's node path.
    for line in lines {
        // Decorations accumulated for this line, keyed by decorating box, so each box is
        // painted once (spanning all its runs) using its own font — matching Firefox, which
        // draws one decoration per box rather than one stepped segment per differently-sized
        // run. Clearing preserves the allocation for the next line and inline context.
        deco_boxes.clear();
        run_records.clear();
        let mut line_has_shadows = false;
        // The underline of the text an input method is composing on this line, spanning its runs.
        let mut composing: Option<LineDecoration> = None;

        // Pass 1: resolve styles for every glyph run on the line (recording the values
        // needed to paint it) and accumulate decorations. Painting is deferred so text
        // shadows can be drawn beneath *all* of the line's text and decorations.
        for item in line.items() {
            let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };
            let run = glyph_run.run();
            let font = run.font();
            let font_size = run.font_size();
            let metrics = run.font_metrics();
            let style = glyph_run.style();

            let css_font_size = font_size as f64 / scale;

            // Reconcile the stack with this run's ancestor path. Build the path
            // (inline root -> run node), keep the shared prefix already on the stack,
            // pop the rest, and resolve styles only for the newly-descended nodes.
            path_scratch.clear();
            let mut walk_id = Some(style.brush.id);
            while let Some(node_id) = walk_id {
                path_scratch.push(node_id);
                if node_id == inline_root_id {
                    break;
                }
                walk_id = doc.get_node(node_id).and_then(|node| node.parent);
            }
            path_scratch.reverse();

            let shared = stack
                .iter()
                .zip(path_scratch.iter())
                .take_while(|(entry, node_id)| entry.node_id == **node_id)
                .count();
            stack.truncate(shared);
            for &node_id in &path_scratch[shared..] {
                let entry = resolve_decoration_entry(doc, node_id, stack.last(), scale);
                stack.push(entry);
            }

            // The glyph colour and `text-shadow` come from the run's own node (the stack
            // top): both inherit, so the innermost inline element already carries the
            // right values. Shadows are not part of a `background-clip: text` mask, so
            // they are dropped when the brush is overridden.
            let (fill_color, shadows) = stack
                .last()
                .map(|e| (e.fill_color, e.text_shadows.clone()))
                .unwrap_or((Color::BLACK, None));
            let fill_color = brush_override.unwrap_or(fill_color);
            let shadows = shadows.filter(|_| brush_override.is_none());
            line_has_shadows |= shadows.is_some();

            let run_node_id = style.brush.id;
            let rel_offset = doc
                .get_node(run_node_id)
                .map(|node| node.inline_relative_offset(inline_root_id))
                .map(|(dx, dy)| Vec2::new(dx as f64 * scale, dy as f64 * scale))
                .unwrap_or(Vec2::ZERO);

            run_records.push(RunRecord {
                fill_color,
                shadows,
                rel_offset,
            });

            // Accumulate this run's contribution to each decorating box on its ancestor
            // path. The decoration is drawn once per box after the whole line has been
            // walked (see `flush_line_decorations`), so mixed font sizes within a box
            // produce a single straight line rather than one stepped segment per run.
            let geometry = DecorationRunGeometry {
                baseline: glyph_run.baseline() + rel_offset.y as f32,
                ascent: metrics.ascent,
                descent: metrics.descent,
                underline_offset: metrics.underline_offset,
                underline_size: metrics.underline_size,
                strikethrough_size: metrics.strikethrough_size,
                font: font.clone(),
                font_size,
                css_font_size,
            };
            let run_x0 = glyph_run.offset() as f64 + rel_offset.x;
            let run_x1 = run_x0 + glyph_run.advance() as f64;

            for entry in stack.iter() {
                if entry.decoration.is_none() {
                    continue;
                }
                let idx = match deco_boxes.iter().position(|d| d.node_id == entry.node_id) {
                    Some(idx) => idx,
                    None => {
                        deco_boxes.push(LineDecoration {
                            node_id: entry.node_id,
                            deco: entry.decoration.clone().unwrap(),
                            min_x: f64::INFINITY,
                            max_x: f64::NEG_INFINITY,
                            own: None,
                            first: None,
                        });
                        deco_boxes.len() - 1
                    }
                };
                let acc = &mut deco_boxes[idx];
                acc.min_x = acc.min_x.min(run_x0);
                acc.max_x = acc.max_x.max(run_x1);
                if acc.first.is_none() {
                    acc.first = Some(geometry.clone());
                }
                // A run whose innermost node is the box itself is the box's own text, so
                // its font is the one Firefox positions and sizes the decoration with.
                if entry.node_id == run_node_id {
                    acc.own = Some(geometry.clone());
                }
            }

            // A text input's editor underlines the text an input method is composing.
            if style.underline.is_some() {
                let acc = composing.get_or_insert_with(|| LineDecoration {
                    node_id: run_node_id,
                    deco: ResolvedDecoration::composition_underline(fill_color),
                    min_x: f64::INFINITY,
                    max_x: f64::NEG_INFINITY,
                    own: None,
                    first: None,
                });
                acc.min_x = acc.min_x.min(run_x0);
                acc.max_x = acc.max_x.max(run_x1);
                acc.first.get_or_insert(geometry);
            }
        }

        // Pass 2: text shadows, beneath all of the line's text and decorations.
        if line_has_shadows {
            draw_line_text_shadows(
                scene,
                &line,
                run_records,
                deco_boxes,
                win_ascent_ratios,
                transform,
                options,
                inline_root_id,
            );
        }

        // Pass 3: the glyphs themselves.
        for (glyph_run, record) in glyph_runs(&line).zip(run_records.iter()) {
            let run_transform = if record.rel_offset != Vec2::ZERO {
                transform * Affine::translate(record.rel_offset)
            } else {
                transform
            };
            draw_glyph_run(scene, &glyph_run, record.fill_color, run_transform);
        }

        // Pass 4: decorations, on top of the glyphs.
        flush_line_decorations(
            scene,
            transform,
            options,
            deco_boxes,
            win_ascent_ratios,
            inline_root_id,
            line.metrics().baseline,
            None,
        );
        if let Some(composing) = composing {
            flush_line_decorations(
                scene,
                transform,
                options,
                std::slice::from_ref(&composing),
                win_ascent_ratios,
                inline_root_id,
                line.metrics().baseline,
                None,
            );
        }
    }
}

/// The glyph runs of a line, in order (matching the order of the recorded `RunRecord`s).
pub(crate) fn glyph_runs<'a, 'b>(
    line: &'b Line<'a, TextBrush>,
) -> impl Iterator<Item = GlyphRun<'a, TextBrush>> + 'b {
    line.items().filter_map(|item| match item {
        PositionedLayoutItem::GlyphRun(glyph_run) => Some(glyph_run),
        PositionedLayoutItem::InlineBox(_) => None,
    })
}

/// Draw a glyph run's glyphs in a single colour.
pub(crate) fn draw_glyph_run(
    scene: &mut impl PaintScene,
    glyph_run: &GlyphRun<'_, TextBrush>,
    color: Color,
    transform: Affine,
) {
    let run = glyph_run.run();
    let font_size = run.font_size();
    // Zero-size text is invisible, but hinting can give its glyphs ink. Fully
    // transparent text is skipped too: backends draw color (emoji) glyphs opaque.
    if font_size <= 0.0 || color.components[3] <= 0.0 {
        return;
    }
    let glyph_xform = run
        .synthesis()
        .skew()
        .map(|angle| Affine::skew(-angle.to_radians().tan() as f64, 0.0));

    let embolden = if FONT_EMBOLDEN_ENABLED {
        font_embolden(font_size as f64, color, transform)
    } else {
        kurbo::Vec2::default()
    };

    let normalized_coords: &[i16] = bytemuck::cast_slice(run.normalized_coords());
    scene.draw_glyphs(
        run.font(),
        font_size,
        !FONT_EMBOLDEN_ENABLED,
        normalized_coords,
        embolden,
        Fill::NonZero,
        &anyrender::Paint::from(color),
        1.0,
        transform,
        glyph_xform,
        glyph_run.positioned_glyphs().map(|glyph| anyrender::Glyph {
            id: glyph.id as _,
            x: glyph.x,
            y: glyph.y,
        }),
        AntiAliasing::Enabled,
    );
}

/// The layout-space box covered by a glyph run: its advance horizontally and the font's
/// ascent/descent vertically.
pub(crate) fn glyph_run_rect(glyph_run: &GlyphRun<'_, TextBrush>) -> Rect {
    let metrics = glyph_run.run().font_metrics();
    let x0 = glyph_run.offset() as f64;
    let x1 = x0 + glyph_run.advance() as f64;
    let baseline = glyph_run.baseline() as f64;
    let y0 = baseline - metrics.ascent as f64;
    let y1 = baseline + metrics.descent as f64;
    Rect::new(x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1))
}

/// Draw selection highlight rectangles for the given byte range in a layout.
/// Uses Parley's Selection type for accurate geometry calculation.
pub(crate) fn draw_text_selection(
    scene: &mut impl PaintScene,
    layout: &Layout<TextBrush>,
    transform: Affine,
    selection_start: usize,
    selection_end: usize,
) {
    let anchor = Cursor::from_byte_index(layout, selection_start, Affinity::Downstream);
    let focus = Cursor::from_byte_index(layout, selection_end, Affinity::Downstream);
    let selection = Selection::new(anchor, focus);

    selection.geometry_with(layout, |rect, _line_idx| {
        let rect = kurbo::Rect::new(rect.x0, rect.y0, rect.x1, rect.y1);
        scene.fill(
            Fill::NonZero,
            transform,
            SELECTION_COLOR,
            None,
            &rect,
            AntiAliasing::Enabled,
        );
    });
}

/// Approximates macOS font smoothing (stem dilation). CoreGraphics dilates each side by an amount
/// in device pixels that grows with the device ppem up to 0.3px (fitted to Safari's ink at 9-72px
/// and 1x-3x scale), and keeps dilating at large sizes, so there is no ppem cutoff. glifo applies
/// the embolden in user units, so the device amounts are divided by the transform's scale.
fn font_embolden(font_size: f64, color: Color, transform: Affine) -> kurbo::Vec2 {
    const MAX_DEVICE_EMBOLDEN: f64 = 0.3;
    let [a, b, c, d, _, _] = transform.as_coeffs();
    let (scale_x, scale_y) = (a.hypot(b), c.hypot(d));
    let device_ppem = font_size * (a * d - b * c).abs().sqrt();
    if scale_x == 0.0 || scale_y == 0.0 || !device_ppem.is_finite() {
        return kurbo::Vec2::default();
    }
    let fs = device_ppem * embolden_scale(color);
    kurbo::Vec2::new(
        (0.0121 * fs).min(MAX_DEVICE_EMBOLDEN) / scale_x,
        (0.015125 * fs).min(MAX_DEVICE_EMBOLDEN) / scale_y,
    )
}

/// Scales Pathfinder's stem-darkening factors by the text's relative luminance. CoreText
/// dilates light text more than dark text; the points are fitted to Safari's ink for text
/// colours from black to white on black and white backgrounds.
fn embolden_scale(color: Color) -> f64 {
    const POINTS: [(f64, f64); 4] = [(0.1, 0.5), (0.125, 0.72), (0.35, 0.72), (1.0, 1.3)];
    let lum = color.discard_alpha().relative_luminance() as f64;
    let mut prev = POINTS[0];
    if lum <= prev.0 {
        return prev.1;
    }
    for point in &POINTS[1..] {
        if lum <= point.0 {
            return prev.1 + (point.1 - prev.1) * (lum - prev.0) / (point.0 - prev.0);
        }
        prev = *point;
    }
    prev.1
}

#[cfg(test)]
mod tests {
    use anyrender::{Paint, Scene, recording::RenderCommand};
    use blitz_dom::{Attribute, BaseDocument, DocumentConfig, qual_name};
    use blitz_traits::shell::{ColorScheme, Viewport};
    use kurbo::{PathEl, Point};
    use peniko::Color;

    fn test_font_ctx() -> parley::FontContext {
        let woff2 = include_bytes!("../../../examples/wasm_hello/assets/DejaVuSans.woff2");
        let ttf = wuff::decompress_woff2(woff2).expect("decompress bundled DejaVuSans.woff2");
        blitz_dom::build_single_font_ctx(&ttf)
    }

    fn style_attr(v: &str) -> Attribute {
        Attribute {
            name: qual_name!("style"),
            value: v.to_string(),
        }
    }

    fn paint_matches(paint: &Paint, expected: Color) -> bool {
        let Paint::Solid(c) = paint else {
            return false;
        };
        c.components
            .iter()
            .zip(expected.components.iter())
            .all(|(a, b)| (a - b).abs() < 1e-3)
    }

    fn glyph_run_y_by_color(scene: &Scene, color: Color) -> f64 {
        let cmd = scene
            .commands
            .iter()
            .find_map(|c| match c {
                RenderCommand::GlyphRun(g)
                    if paint_matches(&g.brush, color) && !g.glyphs.is_empty() =>
                {
                    Some(g)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected GlyphRun with color {color:?}"));
        let g = cmd.glyphs[0];
        let pt = cmd.transform * Point::new(g.x as f64, g.y as f64);
        pt.y
    }

    #[test]
    fn vertical_align_super_sub_and_lengths_shift_painted_glyphs() {
        let base_color = Color::from_rgb8(10, 10, 10);
        let sup_kw_color = Color::from_rgb8(200, 10, 10);
        let sub_kw_color = Color::from_rgb8(10, 10, 200);
        let sup_em_color = Color::from_rgb8(200, 100, 10);
        let sub_em_color = Color::from_rgb8(10, 150, 100);
        let sup_px_color = Color::from_rgb8(150, 10, 150);

        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(600, 200, 1.0, ColorScheme::Light)),
            font_ctx: Some(test_font_ctx()),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut m = doc.mutate();
        let html = m.create_element(qual_name!("html", html), vec![]);
        let body = m.create_element(
            qual_name!("body", html),
            vec![style_attr("margin:0; font-size:24px")],
        );
        let p = m.create_element(
            qual_name!("p", html),
            vec![style_attr("margin:20px; color:rgb(10,10,10)")],
        );

        let t_base = m.create_text_node("Base");
        let sup_kw = m.create_element(
            qual_name!("sup", html),
            vec![style_attr("color:rgb(200,10,10)")],
        );
        let t_sup_kw = m.create_text_node("32");
        m.append_children(sup_kw, &[t_sup_kw]);

        let sub_kw = m.create_element(
            qual_name!("sub", html),
            vec![style_attr("color:rgb(10,10,200)")],
        );
        let t_sub_kw = m.create_text_node("50");
        m.append_children(sub_kw, &[t_sub_kw]);

        let sup_em = m.create_element(
            qual_name!("span", html),
            vec![style_attr(
                "vertical-align:0.42em; font-size:75%; color:rgb(200,100,10)",
            )],
        );
        let t_sup_em = m.create_text_node("7");
        m.append_children(sup_em, &[t_sup_em]);

        let sub_em = m.create_element(
            qual_name!("span", html),
            vec![style_attr(
                "vertical-align:-0.22em; font-size:75%; color:rgb(10,150,100)",
            )],
        );
        let t_sub_em = m.create_text_node("1");
        m.append_children(sub_em, &[t_sub_em]);

        let sup_px = m.create_element(
            qual_name!("span", html),
            vec![style_attr("vertical-align:12px; color:rgb(150,10,150)")],
        );
        let t_sup_px = m.create_text_node("X");
        m.append_children(sup_px, &[t_sup_px]);

        m.append_children(p, &[t_base, sup_kw, sub_kw, sup_em, sub_em, sup_px]);
        m.append_children(body, &[p]);
        m.append_children(html, &[body]);
        m.append_children(root_id, &[html]);
        drop(m);

        doc.resolve(0.0);
        let mut scene = Scene::new();
        crate::paint_scene(&mut scene, &mut doc, 1.0, 600, 200, 0, 0);

        let y_base = glyph_run_y_by_color(&scene, base_color);
        let y_sup_kw = glyph_run_y_by_color(&scene, sup_kw_color);
        let y_sub_kw = glyph_run_y_by_color(&scene, sub_kw_color);
        let y_sup_em = glyph_run_y_by_color(&scene, sup_em_color);
        let y_sub_em = glyph_run_y_by_color(&scene, sub_em_color);
        let y_sup_px = glyph_run_y_by_color(&scene, sup_px_color);

        assert!(
            y_sup_kw < y_base - 3.0,
            "sup (vertical-align: super) must shift UP: y_sup={y_sup_kw} vs y_base={y_base}"
        );
        assert!(
            y_sub_kw > y_base + 2.0,
            "sub (vertical-align: sub) must shift DOWN: y_sub={y_sub_kw} vs y_base={y_base}"
        );
        assert!(
            y_sup_em < y_base - 4.0,
            "vertical-align: 0.42em must shift UP: y={y_sup_em} vs y_base={y_base}"
        );
        assert!(
            y_sub_em > y_base + 2.0,
            "vertical-align: -0.22em must shift DOWN: y={y_sub_em} vs y_base={y_base}"
        );
        assert!(
            (y_base - y_sup_px - 12.0).abs() < 1.5,
            "vertical-align: 12px must shift UP by ~12px: y={y_sup_px} vs y_base={y_base}"
        );
    }

    #[test]
    fn position_relative_inline_sup_and_sub_shift_painted_glyphs() {
        let base_color = Color::from_rgb8(10, 10, 10);
        let sup_color = Color::from_rgb8(200, 20, 20);
        let sub_color = Color::from_rgb8(20, 20, 200);

        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(600, 200, 1.0, ColorScheme::Light)),
            font_ctx: Some(test_font_ctx()),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut m = doc.mutate();
        let html = m.create_element(qual_name!("html", html), vec![]);
        let body = m.create_element(
            qual_name!("body", html),
            vec![style_attr("margin:0; font-size:32px")],
        );
        let p = m.create_element(
            qual_name!("p", html),
            vec![style_attr("margin:30px; color:rgb(10,10,10)")],
        );

        let t_sigma = m.create_text_node("σ");
        // Exact Bootstrap/Normalize/presentation-deck rich-text pattern:
        let sup = m.create_element(
            qual_name!("sup", html),
            vec![style_attr(
                "font-size:75%; line-height:0; position:relative; vertical-align:baseline; top:-0.5em; color:rgb(200,20,20)",
            )],
        );
        let t_32 = m.create_text_node("32");
        m.append_children(sup, &[t_32]);

        let t_s1p = m.create_text_node(" S1P");
        let sub = m.create_element(
            qual_name!("sub", html),
            vec![style_attr(
                "font-size:75%; line-height:0; position:relative; vertical-align:baseline; bottom:-0.25em; color:rgb(20,20,200)",
            )],
        );
        let t_1 = m.create_text_node("1");
        m.append_children(sub, &[t_1]);

        m.append_children(p, &[t_sigma, sup, t_s1p, sub]);
        m.append_children(body, &[p]);
        m.append_children(html, &[body]);
        m.append_children(root_id, &[html]);
        drop(m);

        doc.resolve(0.0);
        let mut scene = Scene::new();
        crate::paint_scene(&mut scene, &mut doc, 1.0, 600, 200, 0, 0);

        let y_base = glyph_run_y_by_color(&scene, base_color);
        let y_sup = glyph_run_y_by_color(&scene, sup_color);
        let y_sub = glyph_run_y_by_color(&scene, sub_color);

        // sup font-size = 24px, top = -0.5em = -12px
        assert!(
            (y_base - y_sup - 12.0).abs() < 1.5,
            "relative sup (top:-0.5em) must shift UP by ~12px: y_sup={y_sup} vs y_base={y_base}"
        );
        // sub font-size = 24px, bottom = -0.25em -> dy = +6px
        assert!(
            (y_sub - y_base - 6.0).abs() < 1.5,
            "relative sub (bottom:-0.25em) must shift DOWN by ~6px: y_sub={y_sub} vs y_base={y_base}"
        );
    }

    #[test]
    fn inline_span_paints_rounded_background_and_border() {
        let bg = Color::from_rgb8(230, 240, 255);
        let border = Color::from_rgb8(30, 64, 175);

        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(400, 150, 1.0, ColorScheme::Light)),
            font_ctx: Some(test_font_ctx()),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut m = doc.mutate();
        let html = m.create_element(qual_name!("html", html), vec![]);
        let body = m.create_element(
            qual_name!("body", html),
            vec![style_attr("margin:0; font-size:20px")],
        );
        let p = m.create_element(qual_name!("p", html), vec![style_attr("margin:20px")]);
        let span = m.create_element(
            qual_name!("span", html),
            vec![style_attr(
                "background-color:rgb(230,240,255); border:2px solid rgb(30,64,175); border-radius:6px; padding:2px 0;",
            )],
        );
        let text = m.create_text_node("Badge");
        m.append_children(span, &[text]);
        m.append_children(p, &[span]);
        m.append_children(body, &[p]);
        m.append_children(html, &[body]);
        m.append_children(root_id, &[html]);
        drop(m);

        doc.resolve(0.0);
        let mut scene = Scene::new();
        crate::paint_scene(&mut scene, &mut doc, 1.0, 400, 150, 0, 0);

        let bg_fills = scene
            .commands
            .iter()
            .filter(|c| matches!(c, RenderCommand::Fill(f) if paint_matches(&f.brush, bg)))
            .count();
        let border_fills: Vec<_> = scene
            .commands
            .iter()
            .filter_map(|c| match c {
                RenderCommand::Fill(f) if paint_matches(&f.brush, border) => Some(&f.shape),
                _ => None,
            })
            .collect();

        assert_eq!(
            bg_fills, 1,
            "expected rounded background fill for inline span"
        );
        assert!(
            !border_fills.is_empty(),
            "expected border fill(s) for inline span"
        );
        for shape in border_fills {
            for el in shape.elements() {
                if let PathEl::MoveTo(p) | PathEl::LineTo(p) = *el {
                    assert!(p.x.is_finite() && p.y.is_finite());
                }
            }
        }
    }
}
