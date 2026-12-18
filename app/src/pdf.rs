use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command;

use flate2::write::ZlibEncoder;
use flate2::Compression;

use crate::model::{
    NotebookDocument, NotebookPage, PaperTemplate, PenTool, Stroke, StrokeColor,
    CANVAS_UNITS_PER_PT,
};
use crate::pdf_bg::render_pdf_page_rgba;
use crate::template_render::resolve_page_template_geometry;

#[derive(Debug, Clone, Copy)]
pub struct PdfExportOptions {
    /// If `Some(tpl)`, overrides every page's template; if `None`, uses each page's/notebook's template.
    pub template_override: Option<PaperTemplate>,
    pub include_template: bool,
    /// Opacity multiplier `[0.0 .. 1.0]` applied to the paper template layer during PDF export.
    pub template_opacity: f32,
    /// When `true`, excludes highlighter / marker indications from the exported PDF.
    pub exclude_markers: bool,
}

impl Default for PdfExportOptions {
    fn default() -> Self {
        Self {
            template_override: None,
            include_template: true,
            template_opacity: 1.0,
            exclude_markers: false,
        }
    }
}

/// Exports a `NotebookDocument` (all pages) to a standards-compliant Vector PDF 1.7 file.
pub fn export_notebook_to_pdf(
    doc: &NotebookDocument,
    dest_path: &Path,
    options: PdfExportOptions,
) -> Result<u64, String> {
    export_notebook_pages_to_pdf(doc, dest_path, options, None)
}

/// Exports either all pages (`None`) or the given 0-based `selected_page_indices` to PDF 1.7.
pub fn export_notebook_pages_to_pdf(
    doc: &NotebookDocument,
    dest_path: &Path,
    options: PdfExportOptions,
    selected_page_indices: Option<&[usize]>,
) -> Result<u64, String> {
    let bytes = render_notebook_pdf_bytes_for_pages(doc, options, selected_page_indices)?;
    if let Some(parent) = dest_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Cannot create destination directory: {e}"))?;
        }
    }
    fs::write(dest_path, &bytes)
        .map_err(|e| format!("Failed writing PDF '{}': {e}", dest_path.display()))?;
    debug_log!(
        "PDF",
        "Wrote '{}' ({} bytes) for '{}'",
        dest_path.display(),
        bytes.len(),
        doc.title
    );
    Ok(bytes.len() as u64)
}

/// Generates the complete Vector PDF 1.7 byte buffer in memory (all pages).
pub fn render_notebook_pdf_bytes(
    doc: &NotebookDocument,
    options: PdfExportOptions,
) -> Result<Vec<u8>, String> {
    render_notebook_pdf_bytes_for_pages(doc, options, None)
}

/// Generates a Vector PDF 1.7 byte buffer for either all pages (`None`) or chosen 0-based `selected_page_indices`.
pub fn render_notebook_pdf_bytes_for_pages(
    doc: &NotebookDocument,
    options: PdfExportOptions,
    selected_page_indices: Option<&[usize]>,
) -> Result<Vec<u8>, String> {
    if doc.is_pdf_annotation {
        if let Some(ref orig_pdf) = doc.attached_pdf_path {
            if orig_pdf.is_file() {
                debug_log!(
                    "PDF",
                    "Rendering PDF annotation overlay for '{}' over '{}' (exclude_markers={})",
                    doc.title,
                    orig_pdf.display(),
                    options.exclude_markers
                );
                return render_annotated_pdf_overlay(orig_pdf, doc, options, selected_page_indices);
            }
        }
    }

    debug_log!(
        "PDF",
        "Rendering standalone vector PDF 1.7 for '{}' (pages={}, selected={:?}, include_tpl={}, tpl_opacity={:.2}, exclude_markers={})",
        doc.title,
        doc.pages.len(),
        selected_page_indices,
        options.include_template,
        options.template_opacity,
        options.exclude_markers
    );

    let pages_to_export: Vec<&NotebookPage> = match selected_page_indices {
        Some(indices) => {
            let mut chosen: Vec<usize> = indices
                .iter()
                .copied()
                .filter(|&i| i < doc.pages.len())
                .collect();
            chosen.sort_unstable();
            chosen.dedup();
            if chosen.is_empty() {
                return Err("No pages selected for PDF export.".to_string());
            }
            chosen.into_iter().map(|i| &doc.pages[i]).collect()
        }
        None => doc.pages.iter().collect(),
    };

    // Object ID layout:
    // 1 = Catalog
    // 2 = Pages root
    // 3 = Info dictionary
    // 4 = Shared Resources dictionary (with ExtGState GS0..GS4 for opacities)
    // For each page i (0..N):
    //   5 + i*2     = Page object
    //   5 + i*2 + 1 = Content stream object
    let page_count = pages_to_export.len().max(1);
    let total_objects = 4 + page_count * 2;

    let mut out: Vec<u8> = Vec::with_capacity(32 * 1024);
    out.extend_from_slice(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n");

    let mut offsets = vec![0usize; total_objects + 1];

    // Obj 1: Catalog
    offsets[1] = out.len();
    write!(
        &mut out,
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n"
    )
    .unwrap();

    // Obj 2: Pages
    offsets[2] = out.len();
    let kids: String = (0..page_count)
        .map(|i| format!("{} 0 R", 5 + i * 2))
        .collect::<Vec<_>>()
        .join(" ");
    write!(
        &mut out,
        "2 0 obj\n<< /Type /Pages /Count {page_count} /Kids [ {kids} ] >>\nendobj\n"
    )
    .unwrap();

    // Obj 3: Info
    offsets[3] = out.len();
    let escaped_title = escape_pdf_string(&doc.title);
    write!(
        &mut out,
        "3 0 obj\n<< /Title ({escaped_title}) /Creator (Kindle Scribe NBK Studio - Rust) /Producer (Kindle Scribe NBK Vector PDF Exporter) >>\nendobj\n"
    )
    .unwrap();

    // Obj 4: Shared Resources with ExtGState transparency presets (GS1 = 20% opacity highlighter, GS4 = template opacity)
    let tpl_op = options.template_opacity.clamp(0.0, 1.0);
    offsets[4] = out.len();
    write!(
        &mut out,
        "4 0 obj\n<< /ExtGState <<\n  /GS0 << /Type /ExtGState /CA 1.0 /ca 1.0 /BM /Normal >>\n  /GS1 << /Type /ExtGState /CA 0.20 /ca 0.20 /BM /Multiply >>\n  /GS2 << /Type /ExtGState /CA 0.88 /ca 0.88 /BM /Normal >>\n  /GS3 << /Type /ExtGState /CA 0.78 /ca 0.78 /BM /Normal >>\n  /GS4 << /Type /ExtGState /CA {tpl_op:.2} /ca {tpl_op:.2} /BM /Normal >>\n>> >>\nendobj\n"
    )
    .unwrap();

    for (idx, page) in pages_to_export.iter().enumerate() {
        let page_obj_id = 5 + idx * 2;
        let stream_obj_id = page_obj_id + 1;

        let w_pt = (page.width / CANVAS_UNITS_PER_PT).max(72.0);
        let h_pt = (page.height / CANVAS_UNITS_PER_PT).max(72.0);

        let content_commands = build_page_content_stream(page, doc.template, options);
        let compressed = zlib_compress(content_commands.as_bytes())?;

        // Page object
        offsets[page_obj_id] = out.len();
        write!(
            &mut out,
            "{page_obj_id} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [ 0 0 {w_pt:.2} {h_pt:.2} ] /Resources 4 0 R /Contents {stream_obj_id} 0 R >>\nendobj\n"
        )
        .unwrap();

        // Stream object
        offsets[stream_obj_id] = out.len();
        write!(
            &mut out,
            "{stream_obj_id} 0 obj\n<< /Filter /FlateDecode /Length {} >>\nstream\n",
            compressed.len()
        )
        .unwrap();
        out.extend_from_slice(&compressed);
        out.extend_from_slice(b"\nendstream\nendobj\n");
    }

    // XRef table
    let xref_offset = out.len();
    write!(&mut out, "xref\n0 {}\n", total_objects + 1).unwrap();
    out.extend_from_slice(b"0000000000 65535 f \n");
    for &off in &offsets[1..] {
        write!(&mut out, "{off:010} 00000 n \n").unwrap();
    }

    // Trailer
    write!(
        &mut out,
        "trailer\n<< /Size {} /Root 1 0 R /Info 3 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
        total_objects + 1
    )
    .unwrap();

    Ok(out)
}

fn build_page_content_stream(
    page: &NotebookPage,
    notebook_template: PaperTemplate,
    options: PdfExportOptions,
) -> String {
    let mut cmd = String::with_capacity(16 * 1024);
    let h = page.height;

    // Round line caps and round joins globally
    let _ = writeln!(cmd, "1 J 1 j /GS0 gs");

    // 1. Paper Template Layer (with configurable `/GS4` template opacity)
    if options.include_template && options.template_opacity > 0.005 {
        let geom = resolve_page_template_geometry(page, notebook_template, options.template_override);
        if !geom.is_empty() {
            let _ = writeln!(cmd, "q /GS4 gs");
            let mut cur_color: Option<StrokeColor> = None;
            let mut cur_width: f32 = -1.0;

            for line in &geom.lines {
                set_stroke_style(&mut cmd, line.color, line.width, &mut cur_color, &mut cur_width);
                let x1 = to_pt(line.x1);
                let y1 = to_pt(h - line.y1);
                let x2 = to_pt(line.x2);
                let y2 = to_pt(h - line.y2);
                let _ = writeln!(cmd, "{x1:.2} {y1:.2} m {x2:.2} {y2:.2} l S");
            }

            for rect in &geom.rects {
                set_stroke_style(
                    &mut cmd,
                    rect.color,
                    rect.stroke_width,
                    &mut cur_color,
                    &mut cur_width,
                );
                let rx = to_pt(rect.x);
                let ry = to_pt(h - (rect.y + rect.h));
                let rw = to_pt(rect.w);
                let rh = to_pt(rect.h);
                let _ = writeln!(cmd, "{rx:.2} {ry:.2} {rw:.2} {rh:.2} re S");
            }

            if !geom.dots.is_empty() {
                let first_c = geom.dots[0].color;
                let (r, g, b) = rgb_floats(first_c);
                let _ = writeln!(cmd, "{r:.3} {g:.3} {b:.3} rg");
                for dot in &geom.dots {
                    let cx = to_pt(dot.x);
                    let cy = to_pt(h - dot.y);
                    let rad = to_pt(dot.radius).max(0.55);
                    write_pdf_circle_fill(&mut cmd, cx, cy, rad);
                }
            }
            let _ = writeln!(cmd, "Q");
        }
    }

    // 2. Highlighter strokes first (20% opacity, `/GS1` with Multiply blend)
    if !options.exclude_markers {
        for stroke in page.strokes.iter().filter(|s| s.tool == PenTool::Highlighter) {
            emit_stroke_pdf(&mut cmd, stroke, h);
        }
    }

    // 3. Opaque / semi-opaque strokes on top (Ballpoint, Fountain Pen, Marker, Pencil)
    for stroke in page.strokes.iter().filter(|s| s.tool != PenTool::Highlighter) {
        emit_stroke_pdf(&mut cmd, stroke, h);
    }

    cmd
}

fn emit_stroke_pdf(cmd: &mut String, stroke: &Stroke, page_height: f32) {
    if stroke.points.is_empty() {
        return;
    }

    let gs_name = match stroke.tool {
        PenTool::Highlighter => "/GS1",
        PenTool::Marker => {
            if stroke.effective_opacity() < 0.35 {
                "/GS1"
            } else {
                "/GS2"
            }
        }
        PenTool::Pencil => "/GS3",
        PenTool::Ballpoint | PenTool::FountainPen => {
            if stroke.effective_opacity() < 0.35 {
                "/GS1"
            } else {
                "/GS0"
            }
        }
    };

    let (r, g, b) = rgb_floats(stroke.color);
    let base_w_pt = to_pt(stroke.width).max(0.25);

    let _ = writeln!(cmd, "q {gs_name} gs {r:.3} {g:.3} {b:.3} RG {r:.3} {g:.3} {b:.3} rg");

    if stroke.points.len() == 1 {
        let p = stroke.points[0];
        let cx = to_pt(p.x);
        let cy = to_pt(page_height - p.y);
        write_pdf_circle_fill(cmd, cx, cy, (base_w_pt * 0.5).max(0.4));
        let _ = writeln!(cmd, "Q");
        return;
    }

    let has_width_factors =
        stroke.width_factors.len() == stroke.points.len() && !stroke.width_factors.is_empty();
    let variable_pressure = has_width_factors
        || (matches!(stroke.tool, PenTool::FountainPen | PenTool::Pencil)
            && has_significant_pressure_variation(stroke));

    if !variable_pressure {
        let avg_p = stroke
            .points
            .iter()
            .map(|p| p.pressure)
            .sum::<f32>()
            / (stroke.points.len() as f32);
        let w_factor = match stroke.tool {
            PenTool::Highlighter | PenTool::Marker => 1.0,
            _ => 0.65 + 0.55 * avg_p,
        };
        let w_pt = (base_w_pt * w_factor).max(0.30);
        let _ = write!(cmd, "{w_pt:.2} w ");
        let p0 = stroke.points[0];
        let _ = write!(
            cmd,
            "{:.2} {:.2} m ",
            to_pt(p0.x),
            to_pt(page_height - p0.y)
        );
        for pt in &stroke.points[1..] {
            let _ = write!(
                cmd,
                "{:.2} {:.2} l ",
                to_pt(pt.x),
                to_pt(page_height - pt.y)
            );
        }
        let _ = writeln!(cmd, "S Q");
    } else if has_width_factors {
        // Exact per-point calligraphic thickness modulation (`nmdl.thickness_adjust_factor`),
        // batching consecutive segments of nearly identical width for smooth, compact PDF paths.
        let mut active_w: Option<f32> = None;
        for i in 0..stroke.points.len() - 1 {
            let wf_mid = (stroke.width_factors[i] + stroke.width_factors[i + 1]) * 0.5;
            let w_pt = (base_w_pt * wf_mid).max(0.25);
            let x1 = to_pt(stroke.points[i].x);
            let y1 = to_pt(page_height - stroke.points[i].y);
            let x2 = to_pt(stroke.points[i + 1].x);
            let y2 = to_pt(page_height - stroke.points[i + 1].y);
            match active_w {
                Some(prev_w) if (w_pt - prev_w).abs() < 0.04 => {
                    let _ = write!(cmd, "{x2:.2} {y2:.2} l ");
                }
                Some(_) => {
                    let _ = writeln!(cmd, "S");
                    let _ = write!(cmd, "{w_pt:.2} w {x1:.2} {y1:.2} m {x2:.2} {y2:.2} l ");
                    active_w = Some(w_pt);
                }
                None => {
                    let _ = write!(cmd, "{w_pt:.2} w {x1:.2} {y1:.2} m {x2:.2} {y2:.2} l ");
                    active_w = Some(w_pt);
                }
            }
        }
        if active_w.is_some() {
            let _ = writeln!(cmd, "S Q");
        } else {
            let _ = writeln!(cmd, "Q");
        }
    } else {
        // Calligraphic variable-pressure fountain pen / pencil segments
        for seg in stroke.points.windows(2) {
            let p_mid = (seg[0].pressure + seg[1].pressure) * 0.5;
            let w_pt = (base_w_pt * (0.42 + 0.88 * p_mid)).max(0.28);
            let x1 = to_pt(seg[0].x);
            let y1 = to_pt(page_height - seg[0].y);
            let x2 = to_pt(seg[1].x);
            let y2 = to_pt(page_height - seg[1].y);
            let _ = writeln!(cmd, "{w_pt:.2} w {x1:.2} {y1:.2} m {x2:.2} {y2:.2} l S");
        }
        let _ = writeln!(cmd, "Q");
    }
}

fn has_significant_pressure_variation(stroke: &Stroke) -> bool {
    let mut min_p = 1.0f32;
    let mut max_p = 0.0f32;
    for pt in &stroke.points {
        min_p = min_p.min(pt.pressure);
        max_p = max_p.max(pt.pressure);
    }
    (max_p - min_p) > 0.12
}

fn set_stroke_style(
    cmd: &mut String,
    color: StrokeColor,
    canvas_width: f32,
    cur_color: &mut Option<StrokeColor>,
    cur_width: &mut f32,
) {
    if *cur_color != Some(color) {
        let (r, g, b) = rgb_floats(color);
        let _ = writeln!(cmd, "{r:.3} {g:.3} {b:.3} RG");
        *cur_color = Some(color);
    }
    let w_pt = to_pt(canvas_width).max(0.25);
    if (*cur_width - w_pt).abs() > 0.01 {
        let _ = writeln!(cmd, "{w_pt:.2} w");
        *cur_width = w_pt;
    }
}

fn write_pdf_circle_fill(cmd: &mut String, cx: f32, cy: f32, r: f32) {
    let k = 0.55228475 * r;
    let _ = writeln!(
        cmd,
        "{:.2} {:.2} m {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} c f",
        cx + r, cy,
        cx + r, cy + k, cx + k, cy + r, cx, cy + r,
        cx - k, cy + r, cx - r, cy + k, cx - r, cy,
        cx - r, cy - k, cx - k, cy - r, cx, cy - r,
        cx + k, cy - r, cx + r, cy - k, cx + r, cy,
    );
}

#[inline]
fn to_pt(canvas_val: f32) -> f32 {
    canvas_val / CANVAS_UNITS_PER_PT
}

#[inline]
fn rgb_floats(c: StrokeColor) -> (f32, f32, f32) {
    (
        (c.r as f32) / 255.0,
        (c.g as f32) / 255.0,
        (c.b as f32) / 255.0,
    )
}

fn escape_pdf_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            '\\' => out.push_str("\\\\"),
            c if c.is_ascii() && !c.is_ascii_control() => out.push(c),
            _ => out.push('?'),
        }
    }
    out
}

fn zlib_compress(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(input)
        .map_err(|e| format!("PDF stream compression error: {e}"))?;
    enc.finish()
        .map_err(|e| format!("PDF stream finalize error: {e}"))
}

// ============================================================================
// PDF Annotation Overlay Engine (Draws Scribe strokes over the original PDF)
// ============================================================================

fn render_annotated_pdf_overlay(
    orig_pdf: &Path,
    doc: &NotebookDocument,
    options: PdfExportOptions,
    selected_page_indices: Option<&[usize]>,
) -> Result<Vec<u8>, String> {
    let raw_bytes = fs::read(orig_pdf)
        .map_err(|e| format!("Failed reading original PDF '{}': {e}", orig_pdf.display()))?;

    // Check if the original PDF uses PDF 1.5+ /ObjStm or /XRef streams, or lacks classic `xref`
    let needs_norm = contains_subslice(&raw_bytes, b"/ObjStm")
        || contains_subslice(&raw_bytes, b"/XRef")
        || find_last_startxref(&raw_bytes).is_none();

    let working_bytes = if needs_norm {
        normalize_pdf_with_gs(orig_pdf).unwrap_or(raw_bytes)
    } else {
        raw_bytes
    };

    if let Ok(overlaid) =
        try_classic_pdf_vector_overlay(&working_bytes, doc, options, selected_page_indices)
    {
        return Ok(overlaid);
    }

    // Fallback: render original PDF pages via pdftoppm and draw crisp vector strokes on top
    render_pdf_overlay_raster_fallback(orig_pdf, doc, options, selected_page_indices)
}

fn normalize_pdf_with_gs(orig_pdf: &Path) -> Option<Vec<u8>> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static GS_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = GS_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_out = std::env::temp_dir().join(format!(
        "kindle_scribe_norm_{}_{}.pdf",
        std::process::id(),
        seq
    ));
    let out = Command::new("gs")
        .args([
            "-q",
            "-dNOPAUSE",
            "-dBATCH",
            "-sDEVICE=pdfwrite",
            "-dCompatibilityLevel=1.4",
            &format!("-sOutputFile={}", tmp_out.display()),
        ])
        .arg(orig_pdf)
        .output()
        .ok()?;
    let result = if out.status.success() && tmp_out.is_file() {
        fs::read(&tmp_out).ok()
    } else {
        None
    };
    let _ = fs::remove_file(&tmp_out);
    result
}

#[derive(Debug, Clone)]
struct ParsedPdfPage {
    obj_id: u32,
    box_rect: [f32; 4],
    rotate: i32,
    dict_bytes: Vec<u8>,
    inherited_resources: Option<Vec<u8>>,
}

struct ClassicPdfDoc {
    objects: BTreeMap<u32, Vec<u8>>,
    max_obj_id: u32,
    last_xref_offset: usize,
    root_id: u32,
    pages_root_id: u32,
    pages: Vec<ParsedPdfPage>,
}

fn try_classic_pdf_vector_overlay(
    base_bytes: &[u8],
    doc: &NotebookDocument,
    options: PdfExportOptions,
    selected_page_indices: Option<&[usize]>,
) -> Result<Vec<u8>, String> {
    let parsed = parse_classic_pdf(base_bytes)?;
    if parsed.pages.is_empty() {
        return Err("Parsed PDF has 0 pages".to_string());
    }

    let pdf_page_count = parsed.pages.len();

    // Map selected or all NotebookPages onto 0-based PDF page indices
    let active_nb_indices: Vec<usize> = match selected_page_indices {
        Some(sel) => {
            let mut v: Vec<usize> = sel
                .iter()
                .copied()
                .filter(|&i| i < doc.pages.len())
                .collect();
            v.sort_unstable();
            v.dedup();
            if v.is_empty() {
                return Err("No pages selected for PDF export.".to_string());
            }
            v
        }
        None => (0..doc.pages.len()).collect(),
    };

    let mut notes_by_pdf_idx: BTreeMap<usize, Vec<&NotebookPage>> = BTreeMap::new();
    let mut selected_pdf_indices: Vec<usize> = Vec::new();
    for nb_idx in active_nb_indices {
        let nb_page = &doc.pages[nb_idx];
        let pdf_idx = if nb_page.page_number >= 1 && nb_page.page_number <= pdf_page_count {
            nb_page.page_number - 1
        } else if nb_idx < pdf_page_count {
            nb_idx
        } else {
            continue;
        };
        notes_by_pdf_idx.entry(pdf_idx).or_default().push(nb_page);
        if !selected_pdf_indices.contains(&pdf_idx) {
            selected_pdf_indices.push(pdf_idx);
        }
    }

    let mut next_id = parsed.max_obj_id + 1;
    let mut new_objects: BTreeMap<u32, Vec<u8>> = BTreeMap::new();

    // Shared `q` / `Q` wrapper streams + Scribe ExtGState resource dictionary entries
    let q_stream_id = next_id;
    next_id += 1;
    new_objects.insert(
        q_stream_id,
        b"<< /Length 2 >>\nstream\nq\n\nendstream".to_vec(),
    );

    let cap_q_stream_id = next_id;
    next_id += 1;
    new_objects.insert(
        cap_q_stream_id,
        b"<< /Length 3 >>\nstream\n\nQ\nendstream".to_vec(),
    );

    let mut any_overlay = false;
    for (&pdf_idx, nb_pages) in &notes_by_pdf_idx {
        let has_strokes = nb_pages.iter().any(|p| {
            p.strokes
                .iter()
                .any(|s| !options.exclude_markers || s.tool != PenTool::Highlighter)
        });
        if !has_strokes {
            continue;
        }
        any_overlay = true;
        let pdf_page = &parsed.pages[pdf_idx];

        let overlay_cmds = build_overlay_strokes_stream(
            nb_pages,
            pdf_page.box_rect,
            pdf_page.rotate,
            options.exclude_markers,
        );
        let compressed = zlib_compress(overlay_cmds.as_bytes())?;
        let overlay_stream_id = next_id;
        next_id += 1;
        let mut st_body = Vec::new();
        write!(
            &mut st_body,
            "<< /Filter /FlateDecode /Length {} >>\nstream\n",
            compressed.len()
        )
        .unwrap();
        st_body.extend_from_slice(&compressed);
        st_body.extend_from_slice(b"\nendstream");
        new_objects.insert(overlay_stream_id, st_body);

        // Build new /Resources object preserving existing page/inherited resources + adding /ScribeGS0..3
        let new_res_id = next_id;
        next_id += 1;
        let res_bytes = build_merged_resources_dict(pdf_page, &parsed.objects)?;
        new_objects.insert(new_res_id, res_bytes);

        // Extract existing /Contents references from the Page dictionary
        let existing_contents_refs = extract_contents_refs(&pdf_page.dict_bytes);
        let mut new_contents = String::from("[ ");
        let _ = write!(&mut new_contents, "{q_stream_id} 0 R ");
        for r in &existing_contents_refs {
            let _ = write!(&mut new_contents, "{r} ");
        }
        let _ = write!(
            &mut new_contents,
            "{cap_q_stream_id} 0 R {overlay_stream_id} 0 R ]"
        );

        let mut updated_page_dict = replace_or_insert_dict_entry(
            &pdf_page.dict_bytes,
            b"/Contents",
            new_contents.as_bytes(),
        );
        let res_ref = format!("{new_res_id} 0 R");
        updated_page_dict = replace_or_insert_dict_entry(
            &updated_page_dict,
            b"/Resources",
            res_ref.as_bytes(),
        );
        new_objects.insert(pdf_page.obj_id, updated_page_dict);
    }

    // If selected_page_indices is a subset, update /Pages root /Kids and /Count
    if selected_page_indices.is_some() && !selected_pdf_indices.is_empty() {
        selected_pdf_indices.sort_unstable();
        if let Some(pages_root_bytes) = parsed.objects.get(&parsed.pages_root_id) {
            if let Some(root_dict) = extract_top_dict(pages_root_bytes) {
                let kids_str: String = selected_pdf_indices
                    .iter()
                    .map(|&pi| format!("{} 0 R", parsed.pages[pi].obj_id))
                    .collect::<Vec<_>>()
                    .join(" ");
                let count_str = format!("{}", selected_pdf_indices.len());
                let kids_val = format!("[ {kids_str} ]");
                let mut updated_pages =
                    replace_or_insert_dict_entry(&root_dict, b"/Kids", kids_val.as_bytes());
                updated_pages =
                    replace_or_insert_dict_entry(&updated_pages, b"/Count", count_str.as_bytes());
                // Ensure each selected page points directly to pages_root_id as /Parent
                let parent_ref = format!("{} 0 R", parsed.pages_root_id);
                for &pi in &selected_pdf_indices {
                    let pid = parsed.pages[pi].obj_id;
                    let cur_dict = new_objects
                        .get(&pid)
                        .cloned()
                        .unwrap_or_else(|| parsed.pages[pi].dict_bytes.clone());
                    let fixed = replace_or_insert_dict_entry(
                        &cur_dict,
                        b"/Parent",
                        parent_ref.as_bytes(),
                    );
                    new_objects.insert(pid, fixed);
                }
                new_objects.insert(parsed.pages_root_id, updated_pages);
            }
        }
    }

    if !any_overlay && selected_page_indices.is_none() {
        return Ok(base_bytes.to_vec());
    }

    // Emit incremental PDF update
    let mut out = base_bytes.to_vec();
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }

    let mut offsets: BTreeMap<u32, usize> = BTreeMap::new();
    for (&obj_id, body) in &new_objects {
        offsets.insert(obj_id, out.len());
        write!(&mut out, "{obj_id} 0 obj\n").unwrap();
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }

    let new_xref_offset = out.len();
    out.extend_from_slice(b"xref\n");
    // Emit contiguous subsections for each updated/new object id
    let ids: Vec<u32> = offsets.keys().copied().collect();
    let mut i = 0;
    while i < ids.len() {
        let start = ids[i];
        let mut end = start;
        while i + 1 < ids.len() && ids[i + 1] == end + 1 {
            i += 1;
            end = ids[i];
        }
        let count = end - start + 1;
        writeln!(&mut out, "{start} {count}").unwrap();
        for id in start..=end {
            let off = offsets[&id];
            writeln!(&mut out, "{off:010} 00000 n ").unwrap();
        }
        i += 1;
    }

    let total_size = next_id;
    write!(
        &mut out,
        "trailer\n<< /Size {total_size} /Root {} 0 R /Prev {} >>\nstartxref\n{new_xref_offset}\n%%EOF\n",
        parsed.root_id, parsed.last_xref_offset
    )
    .unwrap();

    Ok(out)
}

fn build_overlay_strokes_stream(
    nb_pages: &[&NotebookPage],
    box_rect: [f32; 4],
    rotate: i32,
    exclude_markers: bool,
) -> String {
    let mut cmd = String::with_capacity(8 * 1024);
    let [x0, y0, x1, y1] = box_rect;
    let bx = x0.min(x1);
    let by = y0.min(y1);
    let bw = (x1 - x0).abs().max(72.0);
    let bh = (y1 - y0).abs().max(72.0);
    let rot = ((rotate % 360) + 360) % 360;

    let _ = writeln!(cmd, "1 J 1 j /ScribeGS0 gs");

    for nb_page in nb_pages {
        let nw = nb_page.width.max(1.0);
        let nh = nb_page.height.max(1.0);
        let [lp, tp, wp, hp] = nb_page.pdf_overlay_rect_pct.unwrap_or([0.0, 0.0, 100.0, 100.0]);
        let scale_pt = ((bw * (wp / 100.0) / nw) + (bh * (hp / 100.0) / nh)) * 0.5;

        let map_pt = |sx: f32, sy: f32| -> (f32, f32) {
            let u = (lp + (sx / nw) * wp) / 100.0;
            let v = (tp + (sy / nh) * hp) / 100.0;
            match rot {
                90 => (bx + v * bw, by + u * bh),
                180 => (bx + (1.0 - u) * bw, by + v * bh),
                270 => (bx + (1.0 - v) * bw, by + (1.0 - u) * bh),
                _ => (bx + u * bw, by + (1.0 - v) * bh),
            }
        };

        if !exclude_markers {
            for stroke in nb_page
                .strokes
                .iter()
                .filter(|s| s.tool == PenTool::Highlighter)
            {
                emit_overlay_stroke(&mut cmd, stroke, scale_pt, &map_pt);
            }
        }
        for stroke in nb_page
            .strokes
            .iter()
            .filter(|s| s.tool != PenTool::Highlighter)
        {
            emit_overlay_stroke(&mut cmd, stroke, scale_pt, &map_pt);
        }
    }

    cmd
}

fn emit_overlay_stroke<F>(cmd: &mut String, stroke: &Stroke, scale_pt: f32, map_pt: &F)
where
    F: Fn(f32, f32) -> (f32, f32),
{
    if stroke.points.is_empty() {
        return;
    }
    let gs_name = match stroke.tool {
        PenTool::Highlighter => "/ScribeGS1",
        PenTool::Marker => {
            if stroke.effective_opacity() < 0.35 {
                "/ScribeGS1"
            } else {
                "/ScribeGS2"
            }
        }
        PenTool::Pencil => "/ScribeGS3",
        PenTool::Ballpoint | PenTool::FountainPen => {
            if stroke.effective_opacity() < 0.35 {
                "/ScribeGS1"
            } else {
                "/ScribeGS0"
            }
        }
    };

    let (r, g, b) = rgb_floats(stroke.color);
    let base_w_pt = (stroke.width * scale_pt).max(0.25);

    let _ = writeln!(
        cmd,
        "q {gs_name} gs {r:.3} {g:.3} {b:.3} RG {r:.3} {g:.3} {b:.3} rg"
    );

    if stroke.points.len() == 1 {
        let p = stroke.points[0];
        let (cx, cy) = map_pt(p.x, p.y);
        write_pdf_circle_fill(cmd, cx, cy, (base_w_pt * 0.5).max(0.4));
        let _ = writeln!(cmd, "Q");
        return;
    }

    let has_width_factors =
        stroke.width_factors.len() == stroke.points.len() && !stroke.width_factors.is_empty();
    let variable_pressure = has_width_factors
        || (matches!(stroke.tool, PenTool::FountainPen | PenTool::Pencil)
            && has_significant_pressure_variation(stroke));

    if !variable_pressure {
        let avg_p = stroke.points.iter().map(|p| p.pressure).sum::<f32>()
            / (stroke.points.len() as f32);
        let w_factor = match stroke.tool {
            PenTool::Highlighter | PenTool::Marker => 1.0,
            _ => 0.65 + 0.55 * avg_p,
        };
        let w_pt = (base_w_pt * w_factor).max(0.30);
        let _ = write!(cmd, "{w_pt:.2} w ");
        let p0 = stroke.points[0];
        let (x0, y0) = map_pt(p0.x, p0.y);
        let _ = write!(cmd, "{x0:.2} {y0:.2} m ");
        for pt in &stroke.points[1..] {
            let (px, py) = map_pt(pt.x, pt.y);
            let _ = write!(cmd, "{px:.2} {py:.2} l ");
        }
        let _ = writeln!(cmd, "S Q");
    } else if has_width_factors {
        let mut active_w: Option<f32> = None;
        for i in 0..stroke.points.len() - 1 {
            let wf_mid = (stroke.width_factors[i] + stroke.width_factors[i + 1]) * 0.5;
            let w_pt = (base_w_pt * wf_mid).max(0.25);
            let (x1, y1) = map_pt(stroke.points[i].x, stroke.points[i].y);
            let (x2, y2) = map_pt(stroke.points[i + 1].x, stroke.points[i + 1].y);
            match active_w {
                Some(prev_w) if (w_pt - prev_w).abs() < 0.04 => {
                    let _ = write!(cmd, "{x2:.2} {y2:.2} l ");
                }
                Some(_) => {
                    let _ = writeln!(cmd, "S");
                    let _ = write!(cmd, "{w_pt:.2} w {x1:.2} {y1:.2} m {x2:.2} {y2:.2} l ");
                    active_w = Some(w_pt);
                }
                None => {
                    let _ = write!(cmd, "{w_pt:.2} w {x1:.2} {y1:.2} m {x2:.2} {y2:.2} l ");
                    active_w = Some(w_pt);
                }
            }
        }
        if active_w.is_some() {
            let _ = writeln!(cmd, "S Q");
        } else {
            let _ = writeln!(cmd, "Q");
        }
    } else {
        for seg in stroke.points.windows(2) {
            let p_mid = (seg[0].pressure + seg[1].pressure) * 0.5;
            let w_pt = (base_w_pt * (0.42 + 0.88 * p_mid)).max(0.28);
            let (x1, y1) = map_pt(seg[0].x, seg[0].y);
            let (x2, y2) = map_pt(seg[1].x, seg[1].y);
            let _ = writeln!(cmd, "{w_pt:.2} w {x1:.2} {y1:.2} m {x2:.2} {y2:.2} l S");
        }
        let _ = writeln!(cmd, "Q");
    }
}

fn build_merged_resources_dict(
    page: &ParsedPdfPage,
    objects: &BTreeMap<u32, Vec<u8>>,
) -> Result<Vec<u8>, String> {
    let base_res_dict: Vec<u8> = if let Some(val) = extract_dict_entry(&page.dict_bytes, b"/Resources")
    {
        resolve_dict_value(&val, objects).unwrap_or_else(|| b"<< >>".to_vec())
    } else if let Some(ref inh) = page.inherited_resources {
        resolve_dict_value(inh, objects).unwrap_or_else(|| b"<< >>".to_vec())
    } else {
        b"<< >>".to_vec()
    };

    let scribe_gs_entries = b"/ScribeGS0 << /Type /ExtGState /CA 1.0 /ca 1.0 /BM /Normal >> \
        /ScribeGS1 << /Type /ExtGState /CA 0.20 /ca 0.20 /BM /Multiply >> \
        /ScribeGS2 << /Type /ExtGState /CA 0.88 /ca 0.88 /BM /Normal >> \
        /ScribeGS3 << /Type /ExtGState /CA 0.78 /ca 0.78 /BM /Normal >>";

    let merged_extgstate = if let Some(gs_val) = extract_dict_entry(&base_res_dict, b"/ExtGState") {
        let resolved_gs = resolve_dict_value(&gs_val, objects).unwrap_or_else(|| b"<< >>".to_vec());
        if let Some(close_pos) = rfind_subslice(&resolved_gs, b">>") {
            let mut buf = resolved_gs[..close_pos].to_vec();
            buf.push(b' ');
            buf.extend_from_slice(scribe_gs_entries);
            buf.extend_from_slice(b" >>");
            buf
        } else {
            let mut buf = b"<< ".to_vec();
            buf.extend_from_slice(scribe_gs_entries);
            buf.extend_from_slice(b" >>");
            buf
        }
    } else {
        let mut buf = b"<< ".to_vec();
        buf.extend_from_slice(scribe_gs_entries);
        buf.extend_from_slice(b" >>");
        buf
    };

    Ok(replace_or_insert_dict_entry(
        &base_res_dict,
        b"/ExtGState",
        &merged_extgstate,
    ))
}

fn resolve_dict_value(val: &[u8], objects: &BTreeMap<u32, Vec<u8>>) -> Option<Vec<u8>> {
    let trimmed = trim_ascii(val);
    if trimmed.starts_with(b"<<") {
        return extract_top_dict(trimmed);
    }
    if let Some(id) = parse_indirect_ref(trimmed) {
        let body = objects.get(&id)?;
        return extract_top_dict(body);
    }
    None
}

fn parse_classic_pdf(bytes: &[u8]) -> Result<ClassicPdfDoc, String> {
    let first_xref = find_last_startxref(bytes)
        .ok_or_else(|| "No startxref found in PDF".to_string())?;

    let mut obj_offsets: BTreeMap<u32, usize> = BTreeMap::new();
    let mut trailer_root: Option<u32> = None;
    let mut cur_xref = Some(first_xref);
    let mut visited_xrefs = Vec::new();

    while let Some(xref_off) = cur_xref {
        if visited_xrefs.contains(&xref_off) || xref_off >= bytes.len() {
            break;
        }
        visited_xrefs.push(xref_off);
        let slice = &bytes[xref_off..];
        let trimmed = skip_ws(slice);
        if !trimmed.starts_with(b"xref") {
            return Err("PDF uses non-classic xref stream".to_string());
        }
        let after_xref = skip_ws(&trimmed[4..]);
        let Some(trailer_pos) = find_subslice(after_xref, b"trailer") else {
            return Err("Missing trailer after xref".to_string());
        };
        let table_bytes = &after_xref[..trailer_pos];
        parse_xref_subsections(table_bytes, &mut obj_offsets);

        let trailer_slice = &after_xref[trailer_pos + 7..];
        let Some(td) = extract_top_dict(trailer_slice) else {
            return Err("Malformed PDF trailer dictionary".to_string());
        };
        if trailer_root.is_none() {
            trailer_root = extract_dict_entry(&td, b"/Root").and_then(|v| parse_indirect_ref(&v));
        }
        cur_xref = extract_dict_entry(&td, b"/Prev").and_then(|v| parse_first_int(&v));
    }

    let root_id = trailer_root.ok_or_else(|| "Missing /Root in PDF trailer".to_string())?;

    let mut objects: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    let mut max_obj_id = 0u32;
    for (&obj_id, &off) in &obj_offsets {
        max_obj_id = max_obj_id.max(obj_id);
        if off < bytes.len() {
            if let Some(body) = extract_obj_body(&bytes[off..]) {
                objects.insert(obj_id, body);
            }
        }
    }

    let catalog_body = objects
        .get(&root_id)
        .ok_or_else(|| "Missing /Root catalog object".to_string())?;
    let catalog_dict =
        extract_top_dict(catalog_body).ok_or_else(|| "Invalid catalog dict".to_string())?;
    let pages_root_id = extract_dict_entry(&catalog_dict, b"/Pages")
        .and_then(|v| parse_indirect_ref(&v))
        .ok_or_else(|| "Missing /Pages in catalog".to_string())?;

    let mut pages = Vec::new();
    let mut visited_nodes = Vec::new();
    collect_pdf_pages_recursive(
        pages_root_id,
        &objects,
        [0.0, 0.0, 612.0, 792.0],
        0,
        None,
        &mut visited_nodes,
        &mut pages,
    );

    Ok(ClassicPdfDoc {
        objects,
        max_obj_id,
        last_xref_offset: first_xref,
        root_id,
        pages_root_id,
        pages,
    })
}

fn collect_pdf_pages_recursive(
    node_id: u32,
    objects: &BTreeMap<u32, Vec<u8>>,
    inh_box: [f32; 4],
    inh_rotate: i32,
    inh_resources: Option<Vec<u8>>,
    visited: &mut Vec<u32>,
    out_pages: &mut Vec<ParsedPdfPage>,
) {
    if visited.contains(&node_id) {
        return;
    }
    visited.push(node_id);

    let Some(body) = objects.get(&node_id) else {
        return;
    };
    let Some(dict) = extract_top_dict(body) else {
        return;
    };

    let media_box = extract_dict_entry(&dict, b"/MediaBox")
        .and_then(|v| parse_number_array_4(&v))
        .unwrap_or(inh_box);
    let crop_box = extract_dict_entry(&dict, b"/CropBox")
        .and_then(|v| parse_number_array_4(&v))
        .unwrap_or(media_box);
    let rotate = extract_dict_entry(&dict, b"/Rotate")
        .and_then(|v| parse_first_i32(&v))
        .unwrap_or(inh_rotate);
    let resources = extract_dict_entry(&dict, b"/Resources").or(inh_resources);

    if let Some(kids_val) = extract_dict_entry(&dict, b"/Kids") {
        let kid_ids = parse_ref_list(&kids_val);
        if !kid_ids.is_empty() {
            for kid in kid_ids {
                collect_pdf_pages_recursive(
                    kid,
                    objects,
                    media_box,
                    rotate,
                    resources.clone(),
                    visited,
                    out_pages,
                );
            }
            return;
        }
    }

    // Leaf /Page node
    let is_page = extract_dict_entry(&dict, b"/Type")
        .map(|t| contains_subslice(&t, b"/Page") && !contains_subslice(&t, b"/Pages"))
        .unwrap_or(true);
    if is_page {
        out_pages.push(ParsedPdfPage {
            obj_id: node_id,
            box_rect: crop_box,
            rotate,
            dict_bytes: dict,
            inherited_resources: resources,
        });
    }
}

fn extract_contents_refs(page_dict: &[u8]) -> Vec<String> {
    let Some(val) = extract_dict_entry(page_dict, b"/Contents") else {
        return Vec::new();
    };
    let trimmed = trim_ascii(&val);
    if let Some(id) = parse_indirect_ref(trimmed) {
        return vec![format!("{id} 0 R")];
    }
    parse_ref_list(trimmed)
        .into_iter()
        .map(|id| format!("{id} 0 R"))
        .collect()
}

fn find_last_startxref(bytes: &[u8]) -> Option<usize> {
    let pos = rfind_subslice(bytes, b"startxref")?;
    let rest = &bytes[pos + 9..];
    parse_first_int(rest)
}

fn parse_xref_subsections(table: &[u8], out: &mut BTreeMap<u32, usize>) {
    let text = String::from_utf8_lossy(table);
    let mut tokens = text.split_whitespace();
    while let Some(tok) = tokens.next() {
        let Ok(start_id) = tok.parse::<u32>() else {
            continue;
        };
        let Some(cnt_tok) = tokens.next() else {
            break;
        };
        let Ok(count) = cnt_tok.parse::<u32>() else {
            continue;
        };
        for idx in 0..count {
            let Some(off_tok) = tokens.next() else { break };
            let Some(_gen_tok) = tokens.next() else { break };
            let Some(flag_tok) = tokens.next() else { break };
            if flag_tok == "n" {
                if let Ok(off) = off_tok.parse::<usize>() {
                    if off > 0 {
                        out.entry(start_id + idx).or_insert(off);
                    }
                }
            }
        }
    }
}

fn extract_obj_body(slice: &[u8]) -> Option<Vec<u8>> {
    let obj_pos = find_subslice(slice, b"obj")?;
    let after_obj = skip_ws(&slice[obj_pos + 3..]);
    let end_pos = find_subslice(after_obj, b"endobj")?;
    Some(trim_ascii(&after_obj[..end_pos]).to_vec())
}

fn extract_top_dict(bytes: &[u8]) -> Option<Vec<u8>> {
    let start = find_subslice(bytes, b"<<")?;
    let mut i = start;
    let mut depth = 0i32;
    while i + 1 < bytes.len() {
        if bytes[i] == b'(' {
            i = skip_pdf_literal_string(bytes, i);
            continue;
        }
        if bytes[i] == b'<' && bytes[i + 1] == b'<' {
            depth += 1;
            i += 2;
            continue;
        }
        if bytes[i] == b'>' && bytes[i + 1] == b'>' {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return Some(bytes[start..i].to_vec());
            }
            continue;
        }
        i += 1;
    }
    None
}

fn extract_dict_entry(dict: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    let entries = parse_dict_entries(dict);
    for (k, v) in entries {
        if k == key {
            return Some(v);
        }
    }
    None
}

fn replace_or_insert_dict_entry(dict: &[u8], key: &[u8], new_val: &[u8]) -> Vec<u8> {
    let mut entries = parse_dict_entries(dict);
    let mut replaced = false;
    for (k, v) in &mut entries {
        if k.as_slice() == key {
            *v = new_val.to_vec();
            replaced = true;
            break;
        }
    }
    if !replaced {
        entries.push((key.to_vec(), new_val.to_vec()));
    }
    let mut out = b"<< ".to_vec();
    for (k, v) in entries {
        out.extend_from_slice(&k);
        out.push(b' ');
        out.extend_from_slice(&v);
        out.push(b' ');
    }
    out.extend_from_slice(b">>");
    out
}

fn parse_dict_entries(dict: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut entries = Vec::new();
    let Some(start) = find_subslice(dict, b"<<") else {
        return entries;
    };
    let end = rfind_subslice(dict, b">>").unwrap_or(dict.len());
    let inner = &dict[start + 2..end];
    let mut i = 0;

    while i < inner.len() {
        while i < inner.len() && is_pdf_ws(inner[i]) {
            i += 1;
        }
        if i >= inner.len() {
            break;
        }
        if inner[i] != b'/' {
            i += 1;
            continue;
        }
        let key_start = i;
        i += 1;
        while i < inner.len() && !is_pdf_delim_or_ws(inner[i]) {
            i += 1;
        }
        let key = inner[key_start..i].to_vec();

        while i < inner.len() && is_pdf_ws(inner[i]) {
            i += 1;
        }
        if i >= inner.len() {
            break;
        }
        let (val, next_i) = read_pdf_value(inner, i);
        entries.push((key, val));
        i = next_i;
    }
    entries
}

fn read_pdf_value(buf: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut i = start;
    if i >= buf.len() {
        return (Vec::new(), i);
    }
    if i + 1 < buf.len() && buf[i] == b'<' && buf[i + 1] == b'<' {
        let mut depth = 0i32;
        while i + 1 < buf.len() {
            if buf[i] == b'(' {
                i = skip_pdf_literal_string(buf, i);
                continue;
            }
            if buf[i] == b'<' && buf[i + 1] == b'<' {
                depth += 1;
                i += 2;
                continue;
            }
            if buf[i] == b'>' && buf[i + 1] == b'>' {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return (buf[start..i].to_vec(), i);
                }
                continue;
            }
            i += 1;
        }
        return (buf[start..].to_vec(), buf.len());
    }
    if buf[i] == b'[' {
        let mut depth = 0i32;
        while i < buf.len() {
            if buf[i] == b'(' {
                i = skip_pdf_literal_string(buf, i);
                continue;
            }
            if buf[i] == b'[' {
                depth += 1;
            } else if buf[i] == b']' {
                depth -= 1;
                if depth == 0 {
                    i += 1;
                    return (buf[start..i].to_vec(), i);
                }
            }
            i += 1;
        }
        return (buf[start..].to_vec(), buf.len());
    }
    if buf[i] == b'(' {
        let end = skip_pdf_literal_string(buf, i);
        return (buf[start..end].to_vec(), end);
    }
    if buf[i] == b'<' {
        while i < buf.len() && buf[i] != b'>' {
            i += 1;
        }
        if i < buf.len() {
            i += 1;
        }
        return (buf[start..i].to_vec(), i);
    }
    if buf[i] == b'/' {
        i += 1;
        while i < buf.len() && !is_pdf_delim_or_ws(buf[i]) {
            i += 1;
        }
        return (buf[start..i].to_vec(), i);
    }

    // Scalar or indirect reference (`N G R`)
    let mut toks_end = i;
    let mut token_count = 0usize;
    let mut scan = i;
    let mut saved_tokens: [&[u8]; 3] = [&[], &[], &[]];
    while scan < buf.len() && token_count < 3 {
        while scan < buf.len() && is_pdf_ws(buf[scan]) {
            scan += 1;
        }
        if scan >= buf.len() || buf[scan] == b'/' || buf[scan] == b'[' || buf[scan] == b'<' || buf[scan] == b'>' {
            break;
        }
        let ts = scan;
        while scan < buf.len() && !is_pdf_delim_or_ws(buf[scan]) {
            scan += 1;
        }
        saved_tokens[token_count] = &buf[ts..scan];
        token_count += 1;
        if token_count == 1 {
            toks_end = scan;
        }
        if token_count == 3 && saved_tokens[2] == b"R" {
            return (buf[start..scan].to_vec(), scan);
        }
    }
    (buf[start..toks_end].to_vec(), toks_end)
}

fn skip_pdf_literal_string(buf: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    let mut depth = 1i32;
    while i < buf.len() && depth > 0 {
        if buf[i] == b'\\' {
            i += 2;
            continue;
        }
        if buf[i] == b'(' {
            depth += 1;
        } else if buf[i] == b')' {
            depth -= 1;
        }
        i += 1;
    }
    i.min(buf.len())
}

fn parse_indirect_ref(val: &[u8]) -> Option<u32> {
    let s = String::from_utf8_lossy(val);
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() >= 3 && parts[2] == "R" {
        return parts[0].parse::<u32>().ok();
    }
    None
}

fn parse_ref_list(val: &[u8]) -> Vec<u32> {
    let s = String::from_utf8_lossy(val);
    let clean = s.replace(['[', ']'], " ");
    let toks: Vec<&str> = clean.split_whitespace().collect();
    let mut ids = Vec::new();
    for w in toks.windows(3) {
        if w[2] == "R" {
            if let Ok(id) = w[0].parse::<u32>() {
                ids.push(id);
            }
        }
    }
    ids
}

fn parse_number_array_4(val: &[u8]) -> Option<[f32; 4]> {
    let s = String::from_utf8_lossy(val);
    let clean = s.replace(['[', ']'], " ");
    let nums: Vec<f32> = clean
        .split_whitespace()
        .filter_map(|t| t.parse::<f32>().ok())
        .collect();
    if nums.len() >= 4 {
        Some([nums[0], nums[1], nums[2], nums[3]])
    } else {
        None
    }
}

fn parse_first_int(val: &[u8]) -> Option<usize> {
    String::from_utf8_lossy(val)
        .split_whitespace()
        .next()?
        .parse::<usize>()
        .ok()
}

fn parse_first_i32(val: &[u8]) -> Option<i32> {
    String::from_utf8_lossy(val)
        .split_whitespace()
        .next()?
        .parse::<i32>()
        .ok()
}

fn render_pdf_overlay_raster_fallback(
    orig_pdf: &Path,
    doc: &NotebookDocument,
    options: PdfExportOptions,
    selected_page_indices: Option<&[usize]>,
) -> Result<Vec<u8>, String> {
    let page_indices: Vec<usize> = match selected_page_indices {
        Some(sel) => {
            let mut v: Vec<usize> = sel
                .iter()
                .copied()
                .filter(|&i| i < doc.pages.len())
                .collect();
            v.sort_unstable();
            v.dedup();
            if v.is_empty() {
                return Err("No pages selected for PDF export.".to_string());
            }
            v
        }
        None => (0..doc.pages.len()).collect(),
    };

    let page_count = page_indices.len().max(1);
    let total_objects = 4 + page_count * 3;
    let mut out = Vec::with_capacity(64 * 1024);
    out.extend_from_slice(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n");
    let mut offsets = vec![0usize; total_objects + 1];

    offsets[1] = out.len();
    write!(&mut out, "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n").unwrap();

    offsets[2] = out.len();
    let kids: String = (0..page_count)
        .map(|i| format!("{} 0 R", 5 + i * 3))
        .collect::<Vec<_>>()
        .join(" ");
    write!(
        &mut out,
        "2 0 obj\n<< /Type /Pages /Count {page_count} /Kids [ {kids} ] >>\nendobj\n"
    )
    .unwrap();

    offsets[3] = out.len();
    let escaped_title = escape_pdf_string(&doc.title);
    write!(
        &mut out,
        "3 0 obj\n<< /Title ({escaped_title}) /Creator (Kindle Scribe NBK Studio - Rust) >>\nendobj\n"
    )
    .unwrap();

    offsets[4] = out.len();
    write!(
        &mut out,
        "4 0 obj\n<< /ExtGState <<\n  /ScribeGS0 << /Type /ExtGState /CA 1.0 /ca 1.0 /BM /Normal >>\n  /ScribeGS1 << /Type /ExtGState /CA 0.20 /ca 0.20 /BM /Multiply >>\n  /ScribeGS2 << /Type /ExtGState /CA 0.88 /ca 0.88 /BM /Normal >>\n  /ScribeGS3 << /Type /ExtGState /CA 0.78 /ca 0.78 /BM /Normal >>\n>> >>\nendobj\n"
    )
    .unwrap();

    for (i, &nb_idx) in page_indices.iter().enumerate() {
        let nb_page = &doc.pages[nb_idx];
        let page_obj_id = 5 + i * 3;
        let stream_obj_id = page_obj_id + 1;
        let img_obj_id = page_obj_id + 2;

        let w_pt = (nb_page.width / CANVAS_UNITS_PER_PT).max(72.0);
        let h_pt = (nb_page.height / CANVAS_UNITS_PER_PT).max(72.0);
        let pdf_pg_1 = nb_page.page_number.max(1);

        let rendered = render_pdf_page_rgba(orig_pdf, pdf_pg_1, 1400)?;
        let mut rgb = Vec::with_capacity((rendered.width * rendered.height * 3) as usize);
        for chunk in rendered.rgba.chunks_exact(4) {
            rgb.extend_from_slice(&chunk[..3]);
        }
        let img_compressed = zlib_compress(&rgb)?;

        offsets[img_obj_id] = out.len();
        write!(
            &mut out,
            "{img_obj_id} 0 obj\n<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
            rendered.width,
            rendered.height,
            img_compressed.len()
        )
        .unwrap();
        out.extend_from_slice(&img_compressed);
        out.extend_from_slice(b"\nendstream\nendobj\n");

        let mut cmds = format!("q {w_pt:.2} 0 0 {h_pt:.2} 0 0 cm /BgImg Do Q\n");
        let overlay = build_overlay_strokes_stream(
            &[nb_page],
            [0.0, 0.0, w_pt, h_pt],
            0,
            options.exclude_markers,
        );
        cmds.push_str(&overlay);
        let cmd_compressed = zlib_compress(cmds.as_bytes())?;

        offsets[page_obj_id] = out.len();
        write!(
            &mut out,
            "{page_obj_id} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [ 0 0 {w_pt:.2} {h_pt:.2} ] /Resources << /XObject << /BgImg {img_obj_id} 0 R >> /ExtGState << /ScribeGS0 << /Type /ExtGState /CA 1.0 /ca 1.0 /BM /Normal >> /ScribeGS1 << /Type /ExtGState /CA 0.20 /ca 0.20 /BM /Multiply >> /ScribeGS2 << /Type /ExtGState /CA 0.88 /ca 0.88 /BM /Normal >> /ScribeGS3 << /Type /ExtGState /CA 0.78 /ca 0.78 /BM /Normal >> >> >> /Contents {stream_obj_id} 0 R >>\nendobj\n"
        )
        .unwrap();

        offsets[stream_obj_id] = out.len();
        write!(
            &mut out,
            "{stream_obj_id} 0 obj\n<< /Filter /FlateDecode /Length {} >>\nstream\n",
            cmd_compressed.len()
        )
        .unwrap();
        out.extend_from_slice(&cmd_compressed);
        out.extend_from_slice(b"\nendstream\nendobj\n");
    }

    let xref_offset = out.len();
    write!(&mut out, "xref\n0 {}\n", total_objects + 1).unwrap();
    out.extend_from_slice(b"0000000000 65535 f \n");
    for &off in &offsets[1..] {
        write!(&mut out, "{off:010} 00000 n \n").unwrap();
    }
    write!(
        &mut out,
        "trailer\n<< /Size {} /Root 1 0 R /Info 3 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
        total_objects + 1
    )
    .unwrap();
    Ok(out)
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    find_subslice(haystack, needle).is_some()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(haystack.len());
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

fn skip_ws(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if is_pdf_ws(b) {
            s = &s[1..];
        } else {
            break;
        }
    }
    s
}

fn trim_ascii(s: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = s.len();
    while start < end && is_pdf_ws(s[start]) {
        start += 1;
    }
    while end > start && is_pdf_ws(s[end - 1]) {
        end -= 1;
    }
    &s[start..end]
}

fn is_pdf_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C | 0x00)
}

fn is_pdf_delim_or_ws(b: u8) -> bool {
    is_pdf_ws(b) || matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

