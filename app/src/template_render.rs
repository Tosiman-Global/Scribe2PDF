pub use crate::model::{
    NotebookPage, PaperTemplate, StrokeColor, TemplateDot, TemplateGeometry, TemplateLine,
    TemplateRect,
};

const RULE_GRAY: StrokeColor = StrokeColor { r: 187, g: 187, b: 187 };
const ACCENT_GRAY: StrokeColor = StrokeColor { r: 164, g: 170, b: 178 };
const MARGIN_ROSE: StrokeColor = StrokeColor { r: 224, g: 188, b: 192 };

/// Resolves the vector template geometry for a page, preferring the embedded
/// `note_template_collection` vector layout from the `.nbk` file unless overridden.
pub fn resolve_page_template_geometry(
    page: &NotebookPage,
    notebook_template: PaperTemplate,
    template_override: Option<PaperTemplate>,
) -> TemplateGeometry {
    if let Some(tpl) = template_override {
        return generate_template_primitives(tpl, page.width, page.height);
    }
    if let Some(embedded) = &page.embedded_template {
        if !embedded.is_empty() {
            return embedded.clone();
        }
    }
    let tpl = page.effective_template(notebook_template);
    generate_template_primitives(tpl, page.width, page.height)
}

/// Generates vector lines, checkboxes, and dots in 2520 PPI Kindle Scribe canvas units.
pub fn generate_template_primitives(
    template: PaperTemplate,
    width: f32,
    height: f32,
) -> TemplateGeometry {
    let mut geom = TemplateGeometry::default();
    let margin_x = width * 0.068;
    let top_header = height * 0.088;
    let bottom_limit = height * 0.955;
    let thin = (2.0 * (width / 1860.0)).max(12.0); // ~0.48 pt (matches Kindle 2px @ 1860px)
    let medium = (2.8 * (width / 1860.0)).max(18.0);

    match template {
        PaperTemplate::Blank => {}

        // Kindle Scribe ruled templates span full page width edge-to-edge (0..width).
        PaperTemplate::RuledNarrow | PaperTemplate::RuledMedium | PaperTemplate::RuledWide => {
            let sx = width / 1860.0;
            let sy = height / 2480.0;
            let (first_y, step_y) = match template {
                PaperTemplate::RuledNarrow => (100.0 * sy, 84.0 * sy),
                PaperTemplate::RuledMedium => (133.5 * sy, 111.0 * sy),
                PaperTemplate::RuledWide => (150.0 * sy, 148.0 * sy),
                _ => (133.5 * sy, 111.0 * sy),
            };
            let line_w = (2.0 * sx).max(12.0);
            let mut y = first_y;
            while y <= height - line_w {
                geom.lines.push(TemplateLine {
                    x1: 0.0,
                    y1: y,
                    x2: width,
                    y2: y,
                    width: line_w,
                    color: RULE_GRAY,
                });
                y += step_y;
            }
        }

        // Kindle Scribe graph_1860x2480: full-page edge-to-edge 75px cells (in 1860x2480 space).
        PaperTemplate::SquareGrid => {
            let sx = width / 1860.0;
            let sy = height / 2480.0;
            let cell_x = 75.0 * sx;
            let cell_y = 75.0 * sy;
            let line_w = (2.0 * sx).max(12.0);

            let mut x = 67.0 * sx;
            while x <= width - 1.0 {
                geom.lines.push(TemplateLine {
                    x1: x,
                    y1: 0.0,
                    x2: x,
                    y2: height,
                    width: line_w,
                    color: RULE_GRAY,
                });
                x += cell_x;
            }
            let mut y = 78.0 * sy;
            while y <= height - 1.0 {
                geom.lines.push(TemplateLine {
                    x1: 0.0,
                    y1: y,
                    x2: width,
                    y2: y,
                    width: line_w,
                    color: RULE_GRAY,
                });
                y += cell_y;
            }
        }

        PaperTemplate::DotGrid => {
            let sx = width / 1860.0;
            let sy = height / 2480.0;
            let step_x = 75.0 * sx;
            let step_y = 75.0 * sy;
            let radius = (2.5 * sx).max(16.0);
            let mut y = 78.0 * sy;
            while y <= height - 1.0 {
                let mut x = 67.0 * sx;
                while x <= width - 1.0 {
                    geom.dots.push(TemplateDot {
                        x,
                        y,
                        radius,
                        color: ACCENT_GRAY,
                    });
                    x += step_x;
                }
                y += step_y;
            }
        }

        PaperTemplate::Checklist => {
            let step = height / 23.0;
            let box_size = step * 0.46;
            let line_start_x = margin_x + box_size + width * 0.025;

            geom.lines.push(TemplateLine {
                x1: margin_x,
                y1: top_header,
                x2: width - margin_x,
                y2: top_header,
                width: medium,
                color: ACCENT_GRAY,
            });

            let mut y = top_header + step;
            while y <= bottom_limit {
                geom.rects.push(TemplateRect {
                    x: margin_x,
                    y: y - box_size * 1.05,
                    w: box_size,
                    h: box_size,
                    stroke_width: 22.0,
                    color: ACCENT_GRAY,
                });
                geom.lines.push(TemplateLine {
                    x1: line_start_x,
                    y1: y,
                    x2: width - margin_x,
                    y2: y,
                    width: thin,
                    color: RULE_GRAY,
                });
                y += step;
            }
        }

        PaperTemplate::Cornell => {
            let cue_x = width * 0.30;
            let summary_y = height * 0.80;
            let step = height / 26.0;

            // Header divider
            geom.lines.push(TemplateLine {
                x1: margin_x,
                y1: top_header,
                x2: width - margin_x,
                y2: top_header,
                width: medium,
                color: ACCENT_GRAY,
            });
            // Cue vertical divider
            geom.lines.push(TemplateLine {
                x1: cue_x,
                y1: top_header,
                x2: cue_x,
                y2: summary_y,
                width: medium,
                color: MARGIN_ROSE,
            });
            // Summary horizontal divider
            geom.lines.push(TemplateLine {
                x1: margin_x,
                y1: summary_y,
                x2: width - margin_x,
                y2: summary_y,
                width: medium,
                color: ACCENT_GRAY,
            });

            // Notes lines on the right of cue_x
            let mut y = top_header + step;
            while y < summary_y - step * 0.3 {
                geom.lines.push(TemplateLine {
                    x1: cue_x + width * 0.015,
                    y1: y,
                    x2: width - margin_x,
                    y2: y,
                    width: thin,
                    color: RULE_GRAY,
                });
                y += step;
            }
            // Summary lines at bottom
            let mut sy = summary_y + step;
            while sy <= bottom_limit {
                geom.lines.push(TemplateLine {
                    x1: margin_x,
                    y1: sy,
                    x2: width - margin_x,
                    y2: sy,
                    width: thin,
                    color: RULE_GRAY,
                });
                sy += step;
            }
        }

        PaperTemplate::DailyPlanner => {
            let mid_x = width * 0.52;
            let step = height / 25.0;

            geom.lines.push(TemplateLine {
                x1: margin_x,
                y1: top_header,
                x2: width - margin_x,
                y2: top_header,
                width: medium,
                color: ACCENT_GRAY,
            });
            // Left schedule column + right priorities/notes column
            geom.lines.push(TemplateLine {
                x1: mid_x,
                y1: top_header + step * 0.5,
                x2: mid_x,
                y2: bottom_limit,
                width: 22.0,
                color: ACCENT_GRAY,
            });

            let mut y = top_header + step;
            let mut row = 0usize;
            while y <= bottom_limit {
                // Left schedule slot line
                geom.lines.push(TemplateLine {
                    x1: margin_x,
                    y1: y,
                    x2: mid_x - width * 0.025,
                    y2: y,
                    width: thin,
                    color: RULE_GRAY,
                });
                // Right top priorities checkboxes (first 6 rows), then notes lines
                let right_x = mid_x + width * 0.025;
                if row < 6 {
                    let bsz = step * 0.42;
                    geom.rects.push(TemplateRect {
                        x: right_x,
                        y: y - bsz * 1.05,
                        w: bsz,
                        h: bsz,
                        stroke_width: 20.0,
                        color: ACCENT_GRAY,
                    });
                    geom.lines.push(TemplateLine {
                        x1: right_x + bsz + width * 0.018,
                        y1: y,
                        x2: width - margin_x,
                        y2: y,
                        width: thin,
                        color: RULE_GRAY,
                    });
                } else {
                    geom.lines.push(TemplateLine {
                        x1: right_x,
                        y1: y,
                        x2: width - margin_x,
                        y2: y,
                        width: thin,
                        color: RULE_GRAY,
                    });
                }
                row += 1;
                y += step;
            }
        }

        PaperTemplate::MusicStaff => {
            let staves = 8usize;
            let line_gap = height * 0.011;
            let block_step = (bottom_limit - top_header) / (staves as f32);
            for s in 0..staves {
                let base_y = top_header + (s as f32) * block_step + block_step * 0.25;
                for l in 0..5 {
                    let y = base_y + (l as f32) * line_gap;
                    geom.lines.push(TemplateLine {
                        x1: margin_x,
                        y1: y,
                        x2: width - margin_x,
                        y2: y,
                        width: 17.0,
                        color: ACCENT_GRAY,
                    });
                }
                // Left & right barlines
                let top_y = base_y;
                let bot_y = base_y + 4.0 * line_gap;
                for &bx in &[margin_x, width - margin_x] {
                    geom.lines.push(TemplateLine {
                        x1: bx,
                        y1: top_y,
                        x2: bx,
                        y2: bot_y,
                        width: 22.0,
                        color: ACCENT_GRAY,
                    });
                }
            }
        }
    }

    geom
}
