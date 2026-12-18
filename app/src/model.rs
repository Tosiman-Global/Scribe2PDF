use std::path::PathBuf;

/// Nominal Kindle Scribe sub-pixel canvas resolution (2520 units per inch = 35 units per PDF point).
pub const SCRIBE_CANVAS_PPI: f32 = 2520.0;
pub const PDF_POINTS_PER_INCH: f32 = 72.0;
pub const CANVAS_UNITS_PER_PT: f32 = SCRIBE_CANVAS_PPI / PDF_POINTS_PER_INCH; // 35.0

/// Default Kindle Scribe (3rd Generation, 1986x2648 @ 300 PPI -> 16682.4 x 22243.2 @ 2520 PPI) canvas dimensions.
pub const DEFAULT_PAGE_WIDTH: f32 = 16682.0;
pub const DEFAULT_PAGE_HEIGHT: f32 = 22243.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaperTemplate {
    RuledNarrow,
    RuledMedium,
    RuledWide,
    SquareGrid,
    DotGrid,
    Checklist,
    Cornell,
    DailyPlanner,
    MusicStaff,
    Blank,
}

impl PaperTemplate {
    pub const ALL: &'static [PaperTemplate] = &[
        PaperTemplate::RuledMedium,
        PaperTemplate::RuledNarrow,
        PaperTemplate::RuledWide,
        PaperTemplate::SquareGrid,
        PaperTemplate::DotGrid,
        PaperTemplate::Checklist,
        PaperTemplate::Cornell,
        PaperTemplate::DailyPlanner,
        PaperTemplate::MusicStaff,
        PaperTemplate::Blank,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PaperTemplate::RuledNarrow => "Narrow Ruled",
            PaperTemplate::RuledMedium => "Lined / Ruled",
            PaperTemplate::RuledWide => "Wide Ruled",
            PaperTemplate::SquareGrid => "Square Grid",
            PaperTemplate::DotGrid => "Dotted Grid",
            PaperTemplate::Checklist => "Checklist",
            PaperTemplate::Cornell => "Cornell Notes",
            PaperTemplate::DailyPlanner => "Daily Planner",
            PaperTemplate::MusicStaff => "Music Staff",
            PaperTemplate::Blank => "Blank Canvas",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            PaperTemplate::RuledNarrow => "Narrow Ruled",
            PaperTemplate::RuledMedium => "Lined",
            PaperTemplate::RuledWide => "Wide Ruled",
            PaperTemplate::SquareGrid => "Grid",
            PaperTemplate::DotGrid => "Dotted",
            PaperTemplate::Checklist => "Checklist",
            PaperTemplate::Cornell => "Cornell",
            PaperTemplate::DailyPlanner => "Planner",
            PaperTemplate::MusicStaff => "Music",
            PaperTemplate::Blank => "Blank",
        }
    }

    pub fn from_metadata_str(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_lowercase();
        if s.is_empty() {
            return None;
        }
        if s.contains("cornell") {
            Some(PaperTemplate::Cornell)
        } else if s.contains("check") || s.contains("todo") || s.contains("to-do") || s.contains("task") {
            Some(PaperTemplate::Checklist)
        } else if s.contains("dot") || s.contains("point_grid") {
            Some(PaperTemplate::DotGrid)
        } else if s.contains("grid") || s.contains("graph") || s.contains("quad") || s.contains("square") {
            Some(PaperTemplate::SquareGrid)
        } else if s.contains("music") || s.contains("staff") || s.contains("stave") {
            Some(PaperTemplate::MusicStaff)
        } else if s.contains("plan") || s.contains("daily") || s.contains("schedule") || s.contains("agenda") {
            Some(PaperTemplate::DailyPlanner)
        } else if s.contains("narrow") || s.contains("small_ruled") || s.contains("college") {
            Some(PaperTemplate::RuledNarrow)
        } else if s.contains("wide") || s.contains("large_ruled") {
            Some(PaperTemplate::RuledWide)
        } else if s.contains("line") || s.contains("rule") {
            Some(PaperTemplate::RuledMedium)
        } else if s.contains("blank") || s.contains("plain") || s.contains("empty") || s == "none" {
            Some(PaperTemplate::Blank)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PenTool {
    Ballpoint,
    FountainPen,
    Marker,
    Highlighter,
    Pencil,
}

impl PenTool {
    pub fn label(self) -> &'static str {
        match self {
            PenTool::Ballpoint => "Pen",
            PenTool::FountainPen => "Fountain Pen",
            PenTool::Marker => "Marker",
            PenTool::Highlighter => "Highlighter",
            PenTool::Pencil => "Pencil",
        }
    }

    /// Opacity in `[0.0, 1.0]`. Highlighters use 20% opacity per Kindle Scribe specification.
    pub fn default_opacity(self) -> f32 {
        match self {
            PenTool::Highlighter => 0.20,
            PenTool::Marker => 0.88,
            PenTool::Pencil => 0.78,
            PenTool::Ballpoint | PenTool::FountainPen => 1.0,
        }
    }

    /// Default stroke width in 2520 PPI canvas units when thickness is given as a preset or omitted.
    pub fn preset_canvas_width(self, preset: usize) -> f32 {
        let idx = preset.min(4);
        match self {
            PenTool::Ballpoint => [28.0, 44.0, 68.0, 105.0, 155.0][idx],
            PenTool::FountainPen => [32.0, 52.0, 82.0, 125.0, 185.0][idx],
            PenTool::Pencil => [35.0, 56.0, 88.0, 130.0, 190.0][idx],
            PenTool::Marker => [85.0, 135.0, 210.0, 310.0, 430.0][idx],
            PenTool::Highlighter => [280.0, 380.0, 510.0, 660.0, 820.0][idx],
        }
    }

    pub fn from_name_or_id(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_lowercase();
        if s.contains("highlight") {
            Some(PenTool::Highlighter)
        } else if s.contains("marker") || s.contains("felt") {
            Some(PenTool::Marker)
        } else if s.contains("fountain") || s.contains("calligraph") {
            Some(PenTool::FountainPen)
        } else if s.contains("pencil") || s.contains("graphite") {
            Some(PenTool::Pencil)
        } else if s.contains("pen") || s.contains("ballpoint") || s.contains("ink") {
            Some(PenTool::Ballpoint)
        } else {
            None
        }
    }

    pub fn from_numeric_code(code: i64) -> Self {
        match code {
            1 => PenTool::FountainPen,
            2 => PenTool::Marker,
            3 | 4 => PenTool::Highlighter,
            5 => PenTool::Pencil,
            _ => PenTool::Ballpoint,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StrokeColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl StrokeColor {
    pub const BLACK: Self = Self { r: 24, g: 26, b: 30 };
    pub const DARK_GRAY: Self = Self { r: 85, g: 92, b: 102 };
    pub const LIGHT_GRAY: Self = Self { r: 150, g: 156, b: 165 };
    pub const WHITE: Self = Self { r: 255, g: 255, b: 255 };
    pub const BLUE: Self = Self { r: 21, g: 101, b: 192 };
    pub const RED: Self = Self { r: 211, g: 47, b: 47 };
    pub const GREEN: Self = Self { r: 46, g: 125, b: 50 };
    pub const YELLOW: Self = Self { r: 253, g: 216, b: 53 };
    pub const ORANGE: Self = Self { r: 245, g: 124, b: 0 };
    pub const PURPLE: Self = Self { r: 123, g: 31, b: 162 };
    pub const PINK: Self = Self { r: 236, g: 64, b: 122 };
    pub const TEAL: Self = Self { r: 0, g: 137, b: 123 };
    pub const BROWN: Self = Self { r: 109, g: 76, b: 65 };

    pub fn from_argb_or_rgb(val: i64, tool: PenTool) -> Self {
        let u = val as u64;
        if u == 0 {
            return if tool == PenTool::Highlighter {
                // Default Kindle Scribe E-Ink marker/highlighter is neutral grey (rendered at 20% opacity)
                Self::BLACK
            } else {
                Self::BLACK
            };
        }
        // Small palette indices sometimes used in Scribe firmware (1..=12)
        if u <= 16 && (u & 0xFFFF_FF00) == 0 {
            return match u {
                1 => Self::BLACK,
                2 => Self::DARK_GRAY,
                3 => Self::LIGHT_GRAY,
                4 => Self::WHITE,
                5 => Self::BLUE,
                6 => Self::RED,
                7 => Self::GREEN,
                8 => Self::YELLOW,
                9 => Self::ORANGE,
                10 => Self::PURPLE,
                11 => Self::PINK,
                12 => Self::TEAL,
                _ => Self::BLACK,
            };
        }
        let r = ((u >> 16) & 0xFF) as u8;
        let g = ((u >> 8) & 0xFF) as u8;
        let b = (u & 0xFF) as u8;
        Self { r, g, b }
    }

    pub fn from_name_or_hex(s: &str, tool: PenTool) -> Option<Self> {
        let clean = s.trim().to_ascii_lowercase();
        if let Some(hex_str) = clean.strip_prefix('#').or_else(|| clean.strip_prefix("0x")) {
            if hex_str.len() == 6 {
                if let Ok(v) = u32::from_str_radix(hex_str, 16) {
                    return Some(Self {
                        r: ((v >> 16) & 0xFF) as u8,
                        g: ((v >> 8) & 0xFF) as u8,
                        b: (v & 0xFF) as u8,
                    });
                }
            } else if hex_str.len() == 8 {
                if let Ok(v) = u32::from_str_radix(hex_str, 16) {
                    return Some(Self {
                        r: ((v >> 16) & 0xFF) as u8,
                        g: ((v >> 8) & 0xFF) as u8,
                        b: (v & 0xFF) as u8,
                    });
                }
            }
        }
        match clean.as_str() {
            "black" | "ink" | "default" => Some(Self::BLACK),
            "darkgray" | "dark_gray" | "darkgrey" | "charcoal" => Some(Self::DARK_GRAY),
            "gray" | "grey" | "lightgray" | "light_gray" | "silver" => Some(Self::LIGHT_GRAY),
            "white" | "eraser" => Some(Self::WHITE),
            "blue" | "navy" | "cobalt" => Some(Self::BLUE),
            "red" | "crimson" => Some(Self::RED),
            "green" | "emerald" | "forest" => Some(Self::GREEN),
            "yellow" | "lemon" | "gold" => Some(Self::YELLOW),
            "orange" | "amber" => Some(Self::ORANGE),
            "purple" | "violet" | "lavender" => Some(Self::PURPLE),
            "pink" | "magenta" | "rose" => Some(Self::PINK),
            "teal" | "cyan" | "turquoise" => Some(Self::TEAL),
            "brown" | "sepia" => Some(Self::BROWN),
            _ => {
                if clean.contains("yellow") {
                    Some(Self::YELLOW)
                } else if clean.contains("blue") {
                    Some(Self::BLUE)
                } else if clean.contains("red") {
                    Some(Self::RED)
                } else if clean.contains("green") {
                    Some(Self::GREEN)
                } else if clean.contains("pink") {
                    Some(Self::PINK)
                } else if clean.contains("purple") {
                    Some(Self::PURPLE)
                } else if clean.contains("orange") {
                    Some(Self::ORANGE)
                } else if tool == PenTool::Highlighter && clean.is_empty() {
                    Some(Self::YELLOW)
                } else {
                    None
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct StrokePoint {
    /// Sub-pixel X coordinate at nominal 2520 PPI.
    pub x: f32,
    /// Sub-pixel Y coordinate at nominal 2520 PPI.
    pub y: f32,
    /// Normalized stylus pressure in `[0.0, 1.0]`.
    pub pressure: f32,
}

#[derive(Debug, Clone)]
pub struct Stroke {
    pub tool: PenTool,
    pub color: StrokeColor,
    /// Base stroke width in 2520 PPI canvas units.
    pub width: f32,
    /// Optional explicit opacity override (`0.0..=1.0`).
    pub opacity: Option<f32>,
    /// Optional per-point width multipliers (e.g. from `nmdl.thickness_adjust_factor` / 100.0 for Fountain Pen).
    pub width_factors: Vec<f32>,
    pub points: Vec<StrokePoint>,
}

impl Stroke {
    pub fn effective_opacity(&self) -> f32 {
        self.opacity
            .unwrap_or_else(|| self.tool.default_opacity())
            .clamp(0.05, 1.0)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TemplateLine {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    /// Width in 2520 PPI canvas units (`35.0` = `1.0` PDF pt).
    pub width: f32,
    pub color: StrokeColor,
}

#[derive(Debug, Clone, Copy)]
pub struct TemplateRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub stroke_width: f32,
    pub color: StrokeColor,
}

#[derive(Debug, Clone, Copy)]
pub struct TemplateDot {
    pub x: f32,
    pub y: f32,
    pub radius: f32,
    pub color: StrokeColor,
}

#[derive(Debug, Clone, Default)]
pub struct TemplateGeometry {
    pub lines: Vec<TemplateLine>,
    pub rects: Vec<TemplateRect>,
    pub dots: Vec<TemplateDot>,
}

impl TemplateGeometry {
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.rects.is_empty() && self.dots.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct NotebookPage {
    pub page_number: usize,
    pub width: f32,
    pub height: f32,
    pub template: Option<PaperTemplate>,
    pub embedded_template: Option<TemplateGeometry>,
    /// Optional `[left_pct, top_pct, width_pct, height_pct]` (`unit: $314` / `%`) mapping the
    /// Scribe annotation canvas onto the underlying PDF page when annotating PDFs.
    pub pdf_overlay_rect_pct: Option<[f32; 4]>,
    pub strokes: Vec<Stroke>,
}

impl NotebookPage {
    pub fn empty_with_template(page_number: usize, template: PaperTemplate) -> Self {
        Self {
            page_number,
            width: DEFAULT_PAGE_WIDTH,
            height: DEFAULT_PAGE_HEIGHT,
            template: Some(template),
            embedded_template: None,
            pdf_overlay_rect_pct: None,
            strokes: Vec::new(),
        }
    }

    pub fn effective_template(&self, fallback: PaperTemplate) -> PaperTemplate {
        self.template.unwrap_or(fallback)
    }
}

#[derive(Debug, Clone, Default)]
pub struct NotebookDiagnostics {
    pub sqlite_tables: Vec<String>,
    pub fragment_count: usize,
    pub fragment_types: Vec<String>,
    pub custom_symbols_count: usize,
    pub raw_blobs_inspected: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteCategoryFilter {
    StandaloneNotes,
    PdfAnnotations,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotebookSortBy {
    LastEdited,
    Strokes,
    Pages,
}

impl NotebookSortBy {
    pub const ALL: [NotebookSortBy; 3] = [
        NotebookSortBy::LastEdited,
        NotebookSortBy::Strokes,
        NotebookSortBy::Pages,
    ];

    pub fn label(self) -> &'static str {
        match self {
            NotebookSortBy::LastEdited => "Last Edited",
            NotebookSortBy::Strokes => "Amount of Strokes",
            NotebookSortBy::Pages => "Amount of Pages",
        }
    }
}

#[derive(Debug, Clone)]
pub struct NotebookDocument {
    pub id: String,
    pub book_id: Option<String>,
    pub title: String,
    pub folder_name: String,
    pub is_pdf_annotation: bool,
    pub pdoc_id: Option<String>,
    pub attached_pdf_path: Option<PathBuf>,
    pub attached_pdf_name: Option<String>,
    pub attached_pdf_remote_uri: Option<String>,
    pub hwr_preview: Option<String>,
    pub source_display_path: String,
    pub local_nbk_path: Option<PathBuf>,
    pub template: PaperTemplate,
    pub pages: Vec<NotebookPage>,
    pub modified_label: String,
    pub modified_unix_secs: u64,
    pub file_size_bytes: u64,
    pub diagnostics: NotebookDiagnostics,
}

impl NotebookDocument {
    pub fn total_strokes(&self) -> usize {
        self.pages.iter().map(|p| p.strokes.len()).sum()
    }
}

pub fn sort_notebook_indices(
    notebooks: &[NotebookDocument],
    indices: &mut [usize],
    sort_by: NotebookSortBy,
    descending: bool,
) {
    indices.sort_by(|&a, &b| {
        let na = &notebooks[a];
        let nb = &notebooks[b];
        let cmp = match sort_by {
            NotebookSortBy::LastEdited => na
                .modified_unix_secs
                .cmp(&nb.modified_unix_secs)
                .then_with(|| na.modified_label.cmp(&nb.modified_label)),
            NotebookSortBy::Strokes => na
                .total_strokes()
                .cmp(&nb.total_strokes())
                .then_with(|| na.pages.len().cmp(&nb.pages.len())),
            NotebookSortBy::Pages => na
                .pages
                .len()
                .cmp(&nb.pages.len())
                .then_with(|| na.total_strokes().cmp(&nb.total_strokes())),
        };
        let ordered = if descending { cmp.reverse() } else { cmp };
        ordered.then_with(|| na.title.to_lowercase().cmp(&nb.title.to_lowercase()))
    });
}
