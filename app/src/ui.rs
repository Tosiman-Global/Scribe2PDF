use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(not(any(windows, target_os = "macos")))]
use std::process::Command;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};

use eframe::egui::{
    self, Color32, FontData, FontDefinitions, FontFamily, FontId, Pos2, Rect, RichText, Rounding,
    Sense, Stroke as UiStroke, Vec2,
};

use crate::dialogs::{
    default_documents_or_home_dir, prompt_export_folder_dialog, prompt_open_nbk_file,
    prompt_open_nbk_files, prompt_open_notebooks_folder, prompt_save_pdf_cli_fallback,
    prompt_save_pdf_dialog,
    sanitize_pdf_filename, with_pdf_ext,
};
use crate::model::{
    sort_notebook_indices, NoteCategoryFilter, NotebookDocument, NotebookPage, NotebookSortBy,
    PaperTemplate, PenTool, Stroke, StrokeColor,
};
use crate::mtp::{
    attach_pdf_from_index, build_pdf_attachment_index, discover_notebook_stubs, is_mtp_uri,
    load_stub_notebook, DiscoveredStub, DocumentsLinkContext, FastDiscoveryOutcome,
    PdfAttachmentIndex, DEFAULT_KINDLE_MTP_URI,
};
use crate::nbk::{app_config_dir, read_nbk_notebook, save_notebook_name};
use crate::pdf::{export_notebook_pages_to_pdf, PdfExportOptions};
use crate::pdf_bg::{probe_pdf_page_count, render_pdf_page_rgba, RenderedPdfPage};
use crate::template_render::resolve_page_template_geometry;

// Google Material Icons (`MaterialIcons-Regular.ttf`) codepoints
const MI_ARROW_BACK: &str = "\u{e5c4}";
const MI_ARROW_DOWNWARD: &str = "\u{e5db}";
const MI_ARROW_UPWARD: &str = "\u{e5d8}";
const MI_CHECK_BOX: &str = "\u{e834}";
const MI_CHECK_BOX_OUTLINE: &str = "\u{e835}";
const MI_DELETE: &str = "\u{e872}";
const MI_EDIT: &str = "\u{e3c9}";
const MI_FILE_UPLOAD: &str = "\u{e2c6}";
const MI_FILTER_LIST: &str = "\u{e152}";
const MI_FOLDER_OPEN: &str = "\u{e2c8}";
const MI_FORMAT_CLEAR: &str = "\u{e239}";
const MI_LAYERS: &str = "\u{e53b}";
const MI_PDF: &str = "\u{e415}";
const MI_REFRESH: &str = "\u{e5d5}";
const MI_SETTINGS: &str = "\u{e8b8}";
const MI_TUNE: &str = "\u{e429}";
const MI_VISIBILITY: &str = "\u{e8f4}";
const MI_KINDLE: &str = "\u{e330}";
const MI_USB_NOT_CONNECTED: &str = "\u{e4fa}";

#[derive(Debug, Clone, PartialEq)]
struct AppSettings {
    default_export_dir: String,
    default_export_opacity: f32,
    export_with_marker: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            default_export_dir: String::new(),
            default_export_opacity: 1.0,
            export_with_marker: true,
        }
    }
}

impl AppSettings {
    fn config_path() -> Option<PathBuf> {
        app_config_dir().map(|d| d.join("settings.json"))
    }

    fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        let Ok(txt) = fs::read_to_string(path) else {
            return Self::default();
        };
        Self::from_json_str(&txt)
    }

    fn save(&self) {
        let Some(path) = Self::config_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(path, self.to_json_string());
    }

    fn to_json_string(&self) -> String {
        let escaped_dir = self
            .default_export_dir
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        format!(
            "{{\n  \"default_export_dir\": \"{escaped_dir}\",\n  \"default_export_opacity\": {:.3},\n  \"export_with_marker\": {}\n}}\n",
            self.default_export_opacity.clamp(0.0, 1.0),
            self.export_with_marker
        )
    }

    fn from_json_str(txt: &str) -> Self {
        let mut s = Self::default();
        if let Some(dir) = extract_json_string_val(txt, "default_export_dir") {
            s.default_export_dir = dir;
        }
        if let Some(op) = extract_json_scalar_val(txt, "default_export_opacity")
            .and_then(|v| v.parse::<f32>().ok())
        {
            if op.is_finite() {
                s.default_export_opacity = op.clamp(0.0, 1.0);
            }
        }
        if let Some(m) = extract_json_scalar_val(txt, "export_with_marker") {
            match m.to_ascii_lowercase().as_str() {
                "true" => s.export_with_marker = true,
                "false" => s.export_with_marker = false,
                _ => {}
            }
        }
        s
    }
}

fn extract_json_string_val(txt: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = txt.find(&needle)?;
    let after = &txt[pos + needle.len()..];
    let colon = after.find(':')?;
    let rest = after[colon + 1..].trim_start();
    let mut chars = rest.chars();
    if chars.next()? != '"' {
        return None;
    }
    let mut out = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => {
                if let Some(esc) = chars.next() {
                    match esc {
                        '\\' => out.push('\\'),
                        '"' => out.push('"'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        other => out.push(other),
                    }
                }
            }
            ch => out.push(ch),
        }
    }
    None
}

fn extract_json_scalar_val(txt: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = txt.find(&needle)?;
    let after = &txt[pos + needle.len()..];
    let colon = after.find(':')?;
    let rest = after[colon + 1..].trim_start();
    let tok: String = rest
        .chars()
        .take_while(|c| !matches!(c, ',' | '}' | '\n' | '\r' | ' '))
        .collect();
    if tok.is_empty() {
        None
    } else {
        Some(tok)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    GalleryGreeting,
    PageInspector,
}

#[derive(Debug, Clone)]
struct SaveModalState {
    notebook_idx: usize,
    dest_path_input: String,
    page_indices: Option<Vec<usize>>,
}

#[derive(Debug, Clone)]
struct BulkExportFolderModalState {
    notebook_indices: Vec<usize>,
    dest_folder_input: String,
}

#[derive(Debug, Clone)]
struct DeleteConfirmModalState {
    notebook_indices: Vec<usize>,
}

#[derive(Debug, Clone)]
struct OpenFileModalState {
    file_path_input: String,
}

#[derive(Debug, Clone)]
struct RenameModalState {
    notebook_idx: usize,
    name_input: String,
}

#[derive(Debug, Clone, Copy, Default)]
struct CardAction {
    open: bool,
    toggle_select: bool,
    rename: bool,
}

enum PdfBgSlot {
    Loading,
    Ready(egui::TextureHandle),
    Failed,
}

type PdfBgKey = (PathBuf, usize, u32);
type PdfBgMsg = (PdfBgKey, Result<RenderedPdfPage, String>);

struct LazyRenderQueueState {
    generation: u64,
    category_filter: NoteCategoryFilter,
    pending_visible: Vec<(usize, DiscoveredStub)>,
    in_flight: HashSet<usize>,
    docs_ctx: Option<DocumentsLinkContext>,
    needed_pdoc_ids: HashSet<String>,
    pdf_index: Option<PdfAttachmentIndex>,
    pdf_index_built: bool,
}

struct LazyRenderMsg {
    generation: u64,
    idx: usize,
    result: Result<NotebookDocument, String>,
}

pub struct KindleScribeApp {
    source_uri_input: String,
    notebooks: Vec<NotebookDocument>,
    unloaded_stubs: HashMap<usize, DiscoveredStub>,
    failed_stubs: HashMap<usize, String>,
    documents_ctx: Option<DocumentsLinkContext>,
    scan_generation: u64,
    selected_notebook: usize,
    multi_selected: HashSet<usize>,
    selected_page: usize,
    selected_export_pages: BTreeSet<usize>,
    view_mode: ViewMode,
    zoom: f32,
    include_template_in_pdf: bool,
    template_opacity: f32,
    default_export_opacity: f32,
    default_export_dir: String,
    exclude_markers_in_pdf: bool,
    template_override: Option<PaperTemplate>,
    connected_via_mtp: bool,
    status_banner: String,
    export_toast: Option<(String, bool)>,
    last_export_dir: Option<PathBuf>,
    show_diagnostics: bool,
    show_settings_modal: bool,
    save_modal: Option<SaveModalState>,
    bulk_export_modal: Option<BulkExportFolderModalState>,
    delete_modal: Option<DeleteConfirmModalState>,
    open_file_modal: Option<OpenFileModalState>,
    rename_modal: Option<RenameModalState>,
    search_filter: String,
    category_filter: NoteCategoryFilter,
    sort_by: NotebookSortBy,
    sort_descending: bool,
    only_with_strokes: bool,
    only_with_matching_pdf: bool,
    is_scanning: bool,
    scan_rx: Option<Receiver<FastDiscoveryOutcome>>,
    pdf_index: Option<PdfAttachmentIndex>,
    pdf_index_built: bool,
    pdf_index_building: bool,
    pdf_index_rx: Option<Receiver<(u64, PdfAttachmentIndex)>>,
    ready_thumbnails: HashSet<String>,
    rendered_indices: HashSet<usize>,
    render_queue: Arc<(Mutex<LazyRenderQueueState>, Condvar)>,
    render_rx: Receiver<LazyRenderMsg>,
    pdf_bg_cache: HashMap<PdfBgKey, PdfBgSlot>,
    pdf_page_count_cache: HashMap<PathBuf, Option<usize>>,
    pdf_bg_tx: Sender<PdfBgMsg>,
    pdf_bg_rx: Receiver<PdfBgMsg>,
}

impl KindleScribeApp {
    pub fn new(cc: &eframe::CreationContext<'_>, initial_path: Option<String>) -> Self {
        configure_scribe_theme(&cc.egui_ctx);

        let start_uri = initial_path.unwrap_or_else(|| DEFAULT_KINDLE_MTP_URI.to_string());
        let (pdf_bg_tx, pdf_bg_rx) = channel();
        let (render_tx, render_rx) = channel();
        let render_queue = Arc::new((
            Mutex::new(LazyRenderQueueState {
                generation: 0,
                category_filter: NoteCategoryFilter::StandaloneNotes,
                pending_visible: Vec::new(),
                in_flight: HashSet::new(),
                docs_ctx: None,
                needed_pdoc_ids: HashSet::new(),
                pdf_index: None,
                pdf_index_built: false,
            }),
            Condvar::new(),
        ));

        // Persistent background worker: renders visible newest-first stubs one by one,
        // and only scans `documents/` / PDFs if the user actually enters Annotation on PDF's.
        {
            let queue_arc = Arc::clone(&render_queue);
            let ctx_clone = cc.egui_ctx.clone();
            std::thread::spawn(move || loop {
                let (generation, idx, stub, active_filter) = {
                    let (lock, cvar) = &*queue_arc;
                    let mut st = lock.lock().unwrap();
                    loop {
                        // Never render PDOC PDF annotations unless the user entered PdfAnnotations
                        let want_pdoc = st.category_filter == NoteCategoryFilter::PdfAnnotations;
                        st.pending_visible
                            .retain(|(_, s)| s.is_pdf_annotation == want_pdoc);
                        if !st.pending_visible.is_empty() {
                            let (idx, stub) = st.pending_visible.remove(0);
                            st.in_flight.insert(idx);
                            break (st.generation, idx, stub, st.category_filter);
                        }
                        st = cvar.wait(st).unwrap();
                    }
                };

                let mut res = load_stub_notebook(&stub);

                if let Err(ref err) = res {
                    debug_log!("UI_WORKER", "Failed loading stub idx={idx} ('{}'): {err}", stub.id);
                }

                if let Ok(ref mut doc) = res {
                    if doc.is_pdf_annotation && active_filter == NoteCategoryFilter::PdfAnnotations {
                        let pdf_idx = {
                            let (lock, _) = &*queue_arc;
                            let (already_built, docs_ctx_opt, needed_ids) = {
                                let st = lock.lock().unwrap();
                                (
                                    st.pdf_index_built && st.generation == generation,
                                    st.docs_ctx.clone(),
                                    st.needed_pdoc_ids.clone(),
                                )
                            };
                            if !already_built {
                                let built = docs_ctx_opt
                                    .as_ref()
                                    .map(|c| build_pdf_attachment_index(c, &needed_ids))
                                    .unwrap_or_default();
                                let mut st = lock.lock().unwrap();
                                if st.generation == generation {
                                    st.pdf_index = Some(built.clone());
                                    st.pdf_index_built = true;
                                }
                                built
                            } else {
                                let st = lock.lock().unwrap();
                                st.pdf_index.clone().unwrap_or_default()
                            }
                        };
                        attach_pdf_from_index(&pdf_idx, doc);
                    }
                }

                let _ = render_tx.send(LazyRenderMsg {
                    generation,
                    idx,
                    result: res,
                });
                ctx_clone.request_repaint();
            });
        }

        let settings = AppSettings::load();
        let initial_last_dir = if settings.default_export_dir.trim().is_empty() {
            default_documents_or_home_dir()
        } else {
            Some(expand_user_path(settings.default_export_dir.trim()))
        };

        let mut app = Self {
            source_uri_input: start_uri.clone(),
            notebooks: Vec::new(),
            unloaded_stubs: HashMap::new(),
            failed_stubs: HashMap::new(),
            documents_ctx: None,
            scan_generation: 0,
            selected_notebook: 0,
            multi_selected: HashSet::new(),
            selected_page: 0,
            selected_export_pages: BTreeSet::new(),
            view_mode: ViewMode::GalleryGreeting,
            zoom: 1.0,
            include_template_in_pdf: true,
            template_opacity: settings.default_export_opacity,
            default_export_opacity: settings.default_export_opacity,
            default_export_dir: settings.default_export_dir,
            exclude_markers_in_pdf: !settings.export_with_marker,
            template_override: None,
            connected_via_mtp: false,
            status_banner: "Opening main menu… Scanning Kindle MTP in background".to_string(),
            export_toast: None,
            last_export_dir: initial_last_dir,
            show_diagnostics: false,
            show_settings_modal: false,
            save_modal: None,
            bulk_export_modal: None,
            delete_modal: None,
            open_file_modal: None,
            rename_modal: None,
            search_filter: String::new(),
            category_filter: NoteCategoryFilter::StandaloneNotes,
            sort_by: NotebookSortBy::LastEdited,
            sort_descending: true,
            only_with_strokes: false,
            only_with_matching_pdf: true,
            is_scanning: false,
            scan_rx: None,
            pdf_index: None,
            pdf_index_built: false,
            pdf_index_building: false,
            pdf_index_rx: None,
            ready_thumbnails: HashSet::new(),
            rendered_indices: HashSet::new(),
            render_queue,
            render_rx,
            pdf_bg_cache: HashMap::new(),
            pdf_page_count_cache: HashMap::new(),
            pdf_bg_tx,
            pdf_bg_rx,
        };
        app.scan_source(&start_uri);
        app
    }

    /// Synchronously ensures an unrendered stub is loaded if the user directly clicks
    /// Inspect, Export, Rename, or Bulk Export before scrolling to it.
    fn ensure_notebook_loaded(&mut self, idx: usize) {
        let Some(stub) = self.unloaded_stubs.remove(&idx) else {
            return;
        };
        match load_stub_notebook(&stub) {
            Ok(mut doc) => {
                if doc.is_pdf_annotation {
                    let pdf_idx = {
                        let (lock, _) = &*self.render_queue;
                        let st = lock.lock().unwrap();
                        if st.pdf_index_built {
                            st.pdf_index.clone()
                        } else {
                            None
                        }
                    }
                    .unwrap_or_else(|| {
                        let needed: HashSet<String> = self
                            .notebooks
                            .iter()
                            .filter(|n| n.is_pdf_annotation)
                            .flat_map(|n| [n.pdoc_id.as_deref(), n.book_id.as_deref()])
                            .flatten()
                            .map(|s| s.to_ascii_lowercase())
                            .collect();
                        let built = self
                            .documents_ctx
                            .as_ref()
                            .map(|c| build_pdf_attachment_index(c, &needed))
                            .unwrap_or_default();
                        let (lock, _) = &*self.render_queue;
                        let mut st = lock.lock().unwrap();
                        if st.generation == self.scan_generation {
                            st.pdf_index = Some(built.clone());
                            st.pdf_index_built = true;
                        }
                        built
                    });
                    attach_pdf_from_index(&pdf_idx, &mut doc);
                }
                if idx < self.notebooks.len() {
                    self.ready_thumbnails.insert(doc.id.clone());
                    self.rendered_indices.insert(idx);
                    self.notebooks[idx] = doc;
                }
            }
            Err(err) => {
                self.failed_stubs.insert(idx, err);
                self.rendered_indices.insert(idx);
            }
        }
    }

    fn cached_pdf_page_count(&mut self, pdf_path: &Path) -> Option<usize> {
        if let Some(&cached) = self.pdf_page_count_cache.get(pdf_path) {
            return cached;
        }
        let probed = probe_pdf_page_count(pdf_path);
        self.pdf_page_count_cache
            .insert(pdf_path.to_path_buf(), probed);
        probed
    }

    fn ensure_pdf_bg_texture(
        &mut self,
        ctx: &egui::Context,
        pdf_path: &Path,
        page_1_based: usize,
        scale_to_px: u32,
    ) -> (Option<egui::TextureId>, bool) {
        let (tex, _, loading) =
            self.ensure_pdf_bg_texture_with_size(ctx, pdf_path, page_1_based, scale_to_px);
        (tex, loading)
    }

    fn ensure_pdf_bg_texture_with_size(
        &mut self,
        ctx: &egui::Context,
        pdf_path: &Path,
        page_1_based: usize,
        scale_to_px: u32,
    ) -> (Option<egui::TextureId>, Option<[usize; 2]>, bool) {
        let key = (pdf_path.to_path_buf(), page_1_based.max(1), scale_to_px);
        match self.pdf_bg_cache.get(&key) {
            Some(PdfBgSlot::Ready(tex)) => (Some(tex.id()), Some(tex.size()), false),
            Some(PdfBgSlot::Loading) => {
                ctx.request_repaint();
                (None, None, true)
            }
            Some(PdfBgSlot::Failed) => (None, None, false),
            None => {
                self.pdf_bg_cache.insert(key.clone(), PdfBgSlot::Loading);
                let tx = self.pdf_bg_tx.clone();
                let req_key = key.clone();
                std::thread::spawn(move || {
                    let res = render_pdf_page_rgba(&req_key.0, req_key.1, req_key.2);
                    let _ = tx.send((req_key, res));
                });
                ctx.request_repaint();
                (None, None, true)
            }
        }
    }

    fn reset_selected_export_pages(&mut self, notebook_idx: usize) {
        self.selected_export_pages.clear();
        if let Some(doc) = self.notebooks.get(notebook_idx) {
            for i in notebook_display_page_indices(doc) {
                self.selected_export_pages.insert(i);
            }
        }
    }

    fn start_pdf_index_build_if_needed(&mut self) {
        if self.pdf_index_built || self.pdf_index_building {
            return;
        }
        // Reuse index if the background lazy worker already built it for this generation
        {
            let (lock, _) = &*self.render_queue;
            let st = lock.lock().unwrap();
            if st.generation == self.scan_generation && st.pdf_index_built {
                self.pdf_index = st.pdf_index.clone();
                self.pdf_index_built = true;
                return;
            }
        }
        let Some(docs_ctx) = self.documents_ctx.clone() else {
            self.pdf_index = Some(PdfAttachmentIndex::default());
            self.pdf_index_built = true;
            return;
        };

        let mut needed_pdocs = HashSet::new();
        for (idx, nb) in self.notebooks.iter().enumerate() {
            if nb.is_pdf_annotation {
                if let Some(ref pid) = nb.pdoc_id {
                    needed_pdocs.insert(pid.to_ascii_lowercase());
                }
                if let Some(ref bid) = nb.book_id {
                    needed_pdocs.insert(bid.to_ascii_lowercase());
                }
                if let Some(stub) = self.unloaded_stubs.get(&idx) {
                    if let Some(ref pid) = stub.pdoc_id {
                        needed_pdocs.insert(pid.to_ascii_lowercase());
                    }
                }
            }
        }
        if needed_pdocs.is_empty() {
            self.pdf_index = Some(PdfAttachmentIndex::default());
            self.pdf_index_built = true;
            return;
        }

        self.pdf_index_building = true;
        let gen = self.scan_generation;
        let queue_arc = Arc::clone(&self.render_queue);
        let (tx, rx) = channel();
        self.pdf_index_rx = Some(rx);
        debug_log!(
            "UI",
            "Scanning documents/ for {} PDOC PDF attachment(s)...",
            needed_pdocs.len()
        );
        std::thread::spawn(move || {
            let idx = build_pdf_attachment_index(&docs_ctx, &needed_pdocs);
            {
                let (lock, _) = &*queue_arc;
                let mut st = lock.lock().unwrap();
                if st.generation == gen {
                    st.pdf_index = Some(idx.clone());
                    st.pdf_index_built = true;
                }
            }
            let _ = tx.send((gen, idx));
        });
    }

    fn notebook_has_matching_pdf(&self, idx: usize, nb: &NotebookDocument) -> bool {
        notebook_matches_pdf_index(
            nb,
            self.unloaded_stubs.get(&idx),
            self.pdf_index.as_ref(),
        )
    }

    fn scan_source(&mut self, uri_or_path: &str) {
        debug_log!("UI", "Starting background notebook scan on '{uri_or_path}'");
        self.scan_generation = self.scan_generation.wrapping_add(1);
        self.is_scanning = true;
        self.unloaded_stubs.clear();
        self.failed_stubs.clear();
        self.documents_ctx = None;
        self.ready_thumbnails.clear();
        self.rendered_indices.clear();
        self.pdf_bg_cache.clear();
        self.pdf_page_count_cache.clear();
        self.pdf_index = None;
        self.pdf_index_built = false;
        self.pdf_index_building = false;
        self.pdf_index_rx = None;
        {
            let (lock, _) = &*self.render_queue;
            let mut st = lock.lock().unwrap();
            st.generation = self.scan_generation;
            st.category_filter = self.category_filter;
            st.pending_visible.clear();
            st.in_flight.clear();
            st.docs_ctx = None;
            st.needed_pdoc_ids.clear();
            st.pdf_index = None;
            st.pdf_index_built = false;
        }
        self.status_banner = format!("Scanning source '{uri_or_path}' for Kindle notebooks…");
        let path = uri_or_path.to_string();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let outcome = discover_notebook_stubs(&path);
            let _ = tx.send(outcome);
        });
        self.scan_rx = Some(rx);
    }

    fn toggle_multi_select(&mut self, idx: usize) {
        if idx >= self.notebooks.len() {
            return;
        }
        if !self.multi_selected.remove(&idx) {
            self.multi_selected.insert(idx);
        }
        self.selected_notebook = idx;
    }

    fn trigger_bulk_export(&mut self) {
        let mut indices: Vec<usize> = self
            .multi_selected
            .iter()
            .copied()
            .filter(|&i| i < self.notebooks.len())
            .collect();
        indices.sort_unstable();

        if indices.is_empty() {
            return;
        }
        if indices.len() == 1 {
            self.trigger_export_dialog(indices[0]);
            return;
        }

        if !self.default_export_dir.trim().is_empty() {
            let folder = expand_user_path(self.default_export_dir.trim());
            debug_log!(
                "UI",
                "Using default export directory '{}' for {} notebook(s)",
                folder.display(),
                indices.len()
            );
            self.perform_bulk_pdf_export(&indices, folder);
            return;
        }

        if let Some(folder) = prompt_export_folder_dialog(self.last_export_dir.as_deref()) {
            self.perform_bulk_pdf_export(&indices, folder);
            return;
        }

        if std::env::var("DBUS_SESSION_BUS_ADDRESS").is_err() {
            let fallback_dir = self
                .last_export_dir
                .clone()
                .or_else(default_documents_or_home_dir)
                .unwrap_or_else(|| PathBuf::from("."));
            self.bulk_export_modal = Some(BulkExportFolderModalState {
                notebook_indices: indices,
                dest_folder_input: fallback_dir.display().to_string(),
            });
        }
    }

    fn perform_bulk_pdf_export(&mut self, indices: &[usize], dest_dir: PathBuf) {
        if let Err(err) = fs::create_dir_all(&dest_dir) {
            self.export_toast = Some((
                format!(
                    "Could not open or create destination folder {}: {err}",
                    dest_dir.display()
                ),
                false,
            ));
            return;
        }
        self.last_export_dir = Some(dest_dir.clone());

        let opts = PdfExportOptions {
            template_override: self.template_override,
            include_template: self.include_template_in_pdf,
            template_opacity: self.template_opacity,
            exclude_markers: self.exclude_markers_in_pdf,
        };

        let mut used_names: HashSet<String> = HashSet::new();
        let mut exported_count = 0usize;
        let mut failed_msgs: Vec<String> = Vec::new();

        for &idx in indices {
            self.ensure_notebook_loaded(idx);
            let Some(doc) = self.notebooks.get(idx) else {
                continue;
            };
            let base_file = sanitize_pdf_filename(&doc.title);
            let stem = base_file
                .strip_suffix(".pdf")
                .unwrap_or(&base_file)
                .to_string();
            let mut candidate = format!("{stem}.pdf");
            let mut n = 2usize;
            while used_names.contains(&candidate.to_ascii_lowercase())
                || dest_dir.join(&candidate).exists()
            {
                candidate = format!("{stem} ({n}).pdf");
                n += 1;
            }
            used_names.insert(candidate.to_ascii_lowercase());
            let target = dest_dir.join(&candidate);

            match export_notebook_pages_to_pdf(doc, &target, opts, None) {
                Ok(_) => exported_count += 1,
                Err(err) => failed_msgs.push(format!("{}: {err}", doc.title)),
            }
        }

        if failed_msgs.is_empty() {
            self.export_toast = Some((
                format!(
                    "Exported {exported_count} notebook(s) as PDF to {}",
                    dest_dir.display()
                ),
                true,
            ));
        } else {
            self.export_toast = Some((
                format!(
                    "Exported {exported_count} notebook(s), {} failed: {}",
                    failed_msgs.len(),
                    failed_msgs[0]
                ),
                false,
            ));
        }
    }

    fn request_delete_selected(&mut self) {
        let mut indices: Vec<usize> = self
            .multi_selected
            .iter()
            .copied()
            .filter(|&i| i < self.notebooks.len())
            .collect();
        indices.sort_unstable();
        if indices.is_empty() {
            return;
        }
        self.delete_modal = Some(DeleteConfirmModalState {
            notebook_indices: indices,
        });
    }

    fn perform_delete_notebooks(&mut self, indices: &[usize]) {
        let mut sorted: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|&i| i < self.notebooks.len())
            .collect();
        sorted.sort_unstable();
        sorted.dedup();
        if sorted.is_empty() {
            return;
        }

        let mut deleted_count = 0usize;
        let mut failed_msgs: Vec<String> = Vec::new();
        let mut indices_to_remove: Vec<usize> = Vec::new();

        for &idx in &sorted {
            let doc = &self.notebooks[idx];
            match delete_notebook_from_storage(doc) {
                Ok(()) => {
                    deleted_count += 1;
                    indices_to_remove.push(idx);
                }
                Err(err) => {
                    failed_msgs.push(format!("{}: {err}", doc.title));
                }
            }
        }

        for &idx in indices_to_remove.iter().rev() {
            self.notebooks.remove(idx);
        }
        if !indices_to_remove.is_empty() {
            let removed_set: HashSet<usize> = indices_to_remove.iter().copied().collect();
            let remap_idx = |old: usize| -> Option<usize> {
                if removed_set.contains(&old) {
                    None
                } else {
                    let shift = indices_to_remove.iter().filter(|&&r| r < old).count();
                    Some(old - shift)
                }
            };
            self.unloaded_stubs = std::mem::take(&mut self.unloaded_stubs)
                .into_iter()
                .filter_map(|(k, v)| remap_idx(k).map(|nk| (nk, v)))
                .collect();
            self.failed_stubs = std::mem::take(&mut self.failed_stubs)
                .into_iter()
                .filter_map(|(k, v)| remap_idx(k).map(|nk| (nk, v)))
                .collect();
            self.rendered_indices = std::mem::take(&mut self.rendered_indices)
                .into_iter()
                .filter_map(remap_idx)
                .collect();
            self.scan_generation = self.scan_generation.wrapping_add(1);
            let (lock, _) = &*self.render_queue;
            let mut st = lock.lock().unwrap();
            st.generation = self.scan_generation;
            st.pending_visible.clear();
            st.in_flight.clear();
        }
        self.multi_selected.clear();
        if self.notebooks.is_empty() {
            self.selected_notebook = 0;
            self.selected_page = 0;
            self.view_mode = ViewMode::GalleryGreeting;
        } else if self.selected_notebook >= self.notebooks.len() {
            self.selected_notebook = self.notebooks.len() - 1;
            self.selected_page = 0;
        }

        if failed_msgs.is_empty() {
            self.export_toast = Some((
                format!("Deleted {deleted_count} notebook(s)."),
                true,
            ));
        } else {
            self.export_toast = Some((
                format!(
                    "Deleted {deleted_count} notebook(s), {} could not be removed from storage ({}).",
                    failed_msgs.len(),
                    failed_msgs[0]
                ),
                false,
            ));
        }
    }

    fn trigger_upload_standalone_nbk(&mut self) {
        if let Some(files) = prompt_open_nbk_files() {
            self.open_standalone_nbk_paths(files);
            return;
        }

        // If XDG Desktop Portal / DBus isn't running, offer in-app file path modal
        if std::env::var("DBUS_SESSION_BUS_ADDRESS").is_err() {
            let start = default_documents_or_home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("nbk");
            self.open_file_modal = Some(OpenFileModalState {
                file_path_input: start.display().to_string(),
            });
        }
    }

    fn open_standalone_nbk_path(&mut self, file: PathBuf) {
        self.open_standalone_nbk_paths(vec![file]);
    }

    fn open_standalone_nbk_paths(&mut self, files: Vec<PathBuf>) {
        let mut imported = 0usize;
        let mut failed = Vec::new();
        let mut seen_paths = HashSet::new();
        let mut last_display = None;

        for file in files {
            let identity_path = standalone_source_identity(&file);
            if !seen_paths.insert(identity_path.clone()) {
                continue;
            }
            if !file.is_file() {
                failed.push(format!("{} (not a file)", file.display()));
                continue;
            }

            // Use the canonical full path as the source identity. Different folders may each
            // contain a file named `nbk`, and each must remain a separate notebook.
            let display = identity_path.display().to_string();
            match read_nbk_notebook(&identity_path, Some(display.clone())) {
                Ok(doc) => {
                    self.ready_thumbnails.insert(doc.id.clone());
                    if let Some(existing_idx) = self
                        .notebooks
                        .iter()
                        .position(|n| n.source_display_path == doc.source_display_path)
                    {
                        self.rendered_indices.insert(existing_idx);
                        self.unloaded_stubs.remove(&existing_idx);
                        self.notebooks[existing_idx] = doc;
                        self.selected_notebook = existing_idx;
                    } else {
                        let new_idx = self.notebooks.len();
                        self.rendered_indices.insert(new_idx);
                        self.notebooks.push(doc);
                        self.selected_notebook = new_idx;
                    }
                    imported += 1;
                    last_display = Some(display);
                }
                Err(err) => failed.push(format!("{}: {err}", file.display())),
            }
        }

        if imported > 0 {
            self.source_uri_input = last_display.clone().unwrap_or_default();
            self.selected_page = 0;
            self.reset_selected_export_pages(self.selected_notebook);
            self.status_banner = if imported == 1 {
                format!(
                    "Loaded standalone notebook from {}",
                    last_display.as_deref().unwrap_or_default()
                )
            } else {
                format!("Loaded {imported} standalone notebook(s)")
            };
        }

        if failed.is_empty() {
            self.export_toast = if imported > 1 {
                Some((format!("Loaded {imported} standalone notebook(s)."), true))
            } else {
                None
            };
        } else {
            let detail = failed.first().cloned().unwrap_or_default();
            self.export_toast = Some((
                format!(
                    "Loaded {imported} notebook(s); {} file(s) could not be opened. {}",
                    failed.len(),
                    detail
                ),
                imported > 0,
            ));
        }
    }

    fn trigger_export_dialog(&mut self, notebook_idx: usize) {
        self.trigger_export_dialog_pages(notebook_idx, None);
    }

    fn trigger_export_dialog_pages(
        &mut self,
        notebook_idx: usize,
        page_indices: Option<Vec<usize>>,
    ) {
        self.ensure_notebook_loaded(notebook_idx);
        let Some(doc) = self.notebooks.get(notebook_idx).cloned() else {
            return;
        };
        if let Some(ref pages) = page_indices {
            if pages.is_empty() {
                self.export_toast = Some((
                    "Select at least one page to export as PDF.".to_string(),
                    false,
                ));
                return;
            }
        }
        let suggested = sanitize_pdf_filename(&doc.title);

        if !self.default_export_dir.trim().is_empty() {
            let folder = expand_user_path(self.default_export_dir.trim());
            if let Err(err) = fs::create_dir_all(&folder) {
                self.export_toast = Some((
                    format!(
                        "Could not open or create default export directory {}: {err}",
                        folder.display()
                    ),
                    false,
                ));
                return;
            }
            let target = unique_pdf_dest_path(&folder, &suggested);
            debug_log!(
                "UI",
                "Exporting '{}' directly to default directory '{}'",
                doc.title,
                target.display()
            );
            self.perform_pdf_export_pages(&doc, target, page_indices.as_deref());
            return;
        }

        // Try native OS Save File Dialog (`rfd` XDG Desktop Portal)
        if let Some(chosen_path) =
            prompt_save_pdf_dialog(&suggested, self.last_export_dir.as_deref())
        {
            self.perform_pdf_export_pages(&doc, chosen_path, page_indices.as_deref());
            return;
        }

        // If XDG Desktop Portal wasn't available on DBus, try KDE `kdialog` / `zenity`
        if std::env::var("DBUS_SESSION_BUS_ADDRESS").is_err() {
            if let Some(chosen_path) = prompt_save_pdf_cli_fallback(&suggested) {
                self.perform_pdf_export_pages(&doc, chosen_path, page_indices.as_deref());
                return;
            }
            // Final guaranteed fallback: in-app Save File modal
            let fallback_path = self
                .last_export_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(&suggested);
            self.save_modal = Some(SaveModalState {
                notebook_idx,
                dest_path_input: fallback_path.display().to_string(),
                page_indices,
            });
        }
    }

    fn open_manual_save_modal_pages(
        &mut self,
        notebook_idx: usize,
        page_indices: Option<Vec<usize>>,
    ) {
        let Some(doc) = self.notebooks.get(notebook_idx) else {
            return;
        };
        let suggested = sanitize_pdf_filename(&doc.title);
        let default_full = self
            .last_export_dir
            .clone()
            .or_else(default_documents_or_home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(suggested);
        self.save_modal = Some(SaveModalState {
            notebook_idx,
            dest_path_input: default_full.display().to_string(),
            page_indices,
        });
    }

    fn perform_pdf_export_pages(
        &mut self,
        doc: &NotebookDocument,
        dest_path: PathBuf,
        page_indices: Option<&[usize]>,
    ) {
        let final_path = with_pdf_ext(dest_path);
        if let Some(parent) = final_path.parent() {
            self.last_export_dir = Some(parent.to_path_buf());
        }
        let opts = PdfExportOptions {
            template_override: self.template_override,
            include_template: self.include_template_in_pdf,
            template_opacity: self.template_opacity,
            exclude_markers: self.exclude_markers_in_pdf,
        };
        let exported_page_count = page_indices
            .map(|p| p.len())
            .unwrap_or(doc.pages.len());
        match export_notebook_pages_to_pdf(doc, &final_path, opts, page_indices) {
            Ok(bytes) => {
                debug_log!(
                    "UI",
                    "Exported PDF '{}' ({} page(s), {} bytes)",
                    final_path.display(),
                    exported_page_count,
                    bytes
                );
                let kb = (bytes as f64) / 1024.0;
                self.export_toast = Some((
                    format!(
                        "Exported '{}' ({} page(s), {:.1} KB) -> {}",
                        doc.title,
                        exported_page_count,
                        kb,
                        final_path.display()
                    ),
                    true,
                ));
            }
            Err(err) => {
                debug_log!("UI", "PDF export failed for '{}': {err}", final_path.display());
                self.export_toast = Some((format!("Export failed: {err}"), false));
            }
        }
    }
}

impl eframe::App for KindleScribeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let dropped_files = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .filter_map(|file| file.path.clone())
                .collect::<Vec<_>>()
        });
        if !dropped_files.is_empty() {
            self.open_standalone_nbk_paths(dropped_files);
        }

        let mut decoded_any_pdf_bg = false;
        while let Ok((key, res)) = self.pdf_bg_rx.try_recv() {
            match res {
                Ok(rendered) => {
                    let img = egui::ColorImage::from_rgba_unmultiplied(
                        [rendered.width as usize, rendered.height as usize],
                        &rendered.rgba,
                    );
                    let tex_name = format!("pdf_bg:{}:{}:{}", key.0.display(), key.1, key.2);
                    let tex = ctx.load_texture(tex_name, img, egui::TextureOptions::LINEAR);
                    self.pdf_bg_cache.insert(key, PdfBgSlot::Ready(tex));
                    decoded_any_pdf_bg = true;
                }
                Err(_) => {
                    self.pdf_bg_cache.insert(key, PdfBgSlot::Failed);
                }
            }
        }
        if decoded_any_pdf_bg {
            ctx.request_repaint();
        }

        let mut loaded_any_lazy = false;
        while let Ok(msg) = self.render_rx.try_recv() {
            if msg.generation != self.scan_generation {
                continue;
            }
            self.unloaded_stubs.remove(&msg.idx);
            match msg.result {
                Ok(doc) => {
                    if msg.idx < self.notebooks.len() {
                        self.ready_thumbnails.insert(doc.id.clone());
                        self.rendered_indices.insert(msg.idx);
                        self.notebooks[msg.idx] = doc;
                        if self.selected_notebook == msg.idx && self.selected_export_pages.is_empty()
                        {
                            self.reset_selected_export_pages(msg.idx);
                        }
                        loaded_any_lazy = true;
                    }
                }
                Err(err) => {
                    self.failed_stubs.insert(msg.idx, err);
                    self.rendered_indices.insert(msg.idx);
                    loaded_any_lazy = true;
                }
            }
        }
        if loaded_any_lazy {
            ctx.request_repaint();
        }

        if let Some(ref rx) = self.pdf_index_rx {
            match rx.try_recv() {
                Ok((gen, idx)) => {
                    if gen == self.scan_generation {
                        debug_log!(
                            "UI",
                            "PDF attachment index ready: {} matched PDOC ID(s)",
                            idx.by_pdoc_id.len()
                        );
                        self.pdf_index = Some(idx);
                        self.pdf_index_built = true;
                        self.pdf_index_building = false;
                        self.pdf_index_rx = None;
                        ctx.request_repaint();
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.pdf_index_building = false;
                    self.pdf_index_built = true;
                    self.pdf_index = Some(PdfAttachmentIndex::default());
                    self.pdf_index_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        if self.category_filter == NoteCategoryFilter::PdfAnnotations
            && !self.is_scanning
            && !self.notebooks.is_empty()
            && !self.pdf_index_built
            && !self.pdf_index_building
        {
            self.start_pdf_index_build_if_needed();
        }

        if let Some(ref rx) = self.scan_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    debug_log!(
                        "UI",
                        "Scan finished: {} stub(s), connected_via_mtp={}, status='{}', errors={}",
                        outcome.stubs.len(),
                        outcome.connected_via_mtp,
                        outcome.status_message,
                        outcome.errors.len()
                    );
                    self.connected_via_mtp = outcome.connected_via_mtp;
                    self.multi_selected.clear();
                    self.unloaded_stubs.clear();
                    self.failed_stubs.clear();
                    self.rendered_indices.clear();
                    self.ready_thumbnails.clear();
                    self.documents_ctx = outcome.documents_context.clone();

                    if !outcome.stubs.is_empty() {
                        let mut placeholders = Vec::with_capacity(outcome.stubs.len());
                        let mut needed_pdocs = HashSet::new();
                        for (idx, stub) in outcome.stubs.into_iter().enumerate() {
                            if stub.is_pdf_annotation {
                                if let Some(ref pid) = stub.pdoc_id {
                                    needed_pdocs.insert(pid.to_ascii_lowercase());
                                }
                            }
                            placeholders.push(stub.to_placeholder_document());
                            self.unloaded_stubs.insert(idx, stub);
                        }
                        self.notebooks = placeholders;
                        self.selected_notebook = self
                            .notebooks
                            .iter()
                            .position(|n| !n.is_pdf_annotation)
                            .unwrap_or(0);
                        self.selected_page = 0;
                        self.selected_export_pages.clear();
                        self.status_banner = outcome.status_message;
                        self.export_toast = None;

                        let (lock, _) = &*self.render_queue;
                        let mut st = lock.lock().unwrap();
                        st.generation = self.scan_generation;
                        st.category_filter = self.category_filter;
                        st.docs_ctx = outcome.documents_context;
                        st.needed_pdoc_ids = needed_pdocs;
                        st.pdf_index = None;
                        st.pdf_index_built = false;
                        st.pending_visible.clear();
                        st.in_flight.clear();
                    } else {
                        self.notebooks.clear();
                        self.selected_notebook = 0;
                        self.selected_page = 0;
                        self.selected_export_pages.clear();
                        self.view_mode = ViewMode::GalleryGreeting;
                        self.status_banner = if outcome.status_message.trim().is_empty() {
                            "Scribe is not connected".to_string()
                        } else {
                            outcome.status_message
                        };
                    }
                    self.is_scanning = false;
                    self.scan_rx = None;
                    ctx.request_repaint();
                }
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint();
                }
                Err(TryRecvError::Disconnected) => {
                    self.is_scanning = false;
                    self.scan_rx = None;
                    ctx.request_repaint();
                }
            }
        }

        self.render_top_bar(ctx);
        self.render_bottom_status_bar(ctx);

        if self.notebooks.is_empty() && !self.is_scanning {
            self.render_gallery_greeting(ctx);
        } else {
            match self.view_mode {
                ViewMode::GalleryGreeting => self.render_gallery_greeting(ctx),
                ViewMode::PageInspector => self.render_page_inspector(ctx),
            }
        }

        self.render_save_modal(ctx);
        self.render_bulk_export_modal(ctx);
        self.render_delete_confirm_modal(ctx);
        self.render_open_file_modal(ctx);
        self.render_rename_modal(ctx);
        self.render_settings_modal(ctx);
        self.render_drop_overlay(ctx);
    }
}

impl KindleScribeApp {
    fn render_drop_overlay(&self, ctx: &egui::Context) {
        let has_hovered_files = ctx.input(|input| !input.raw.hovered_files.is_empty());
        if !has_hovered_files {
            return;
        }

        egui::Area::new(egui::Id::new("nbk_drop_overlay"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(Color32::from_rgba_unmultiplied(255, 254, 251, 245))
                    .stroke(UiStroke::new(2.0_f32, Color32::from_rgb(26, 102, 76)))
                    .rounding(Rounding::same(12.0))
                    .inner_margin(egui::Margin::symmetric(36.0, 28.0))
                    .show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new(format!("{MI_FILE_UPLOAD} Drop notebook files here"))
                                    .size(20.0)
                                    .strong()
                                    .color(Color32::from_rgb(26, 102, 76)),
                            );
                            ui.add_space(4.0);
                            ui.label("Drop multiple files at once; notebook files are often named nbk.");
                        });
                    });
            });
    }

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_header_panel")
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(245, 243, 238))
                    .inner_margin(egui::Margin::symmetric(18.0, 12.0))
                    .stroke(UiStroke::new(1.0_f32, Color32::from_rgb(220, 216, 208))),
            )
            .show(ctx, |ui| {
                // Row 1: Brand Title + View Mode Switcher + Quick Connection Pill
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Kindle Scribe Notebook Studio")
                            .font(FontId::proportional(20.5))
                            .strong()
                            .color(Color32::from_rgb(26, 28, 30)),
                    );
                    ui.add_space(8.0);
                    let has_notebooks = !self.notebooks.is_empty();
                    let badge_bg = if self.connected_via_mtp && has_notebooks {
                        Color32::from_rgb(216, 243, 226)
                    } else if has_notebooks {
                        Color32::from_rgb(222, 235, 250)
                    } else {
                        Color32::from_rgb(252, 238, 205)
                    };
                    let badge_fg = if self.connected_via_mtp && has_notebooks {
                        Color32::from_rgb(21, 94, 52)
                    } else if has_notebooks {
                        Color32::from_rgb(28, 72, 130)
                    } else {
                        Color32::from_rgb(133, 82, 14)
                    };
                    let badge_text = if self.connected_via_mtp && has_notebooks {
                        format!("{MI_KINDLE} Kindle Scribe Connected (.notebooks)")
                    } else if has_notebooks {
                        "Local / Standalone .nbk Loaded".to_string()
                    } else {
                        format!("{MI_USB_NOT_CONNECTED} Scribe is not connected")
                    };
                    egui::Frame::none()
                        .fill(badge_bg)
                        .rounding(Rounding::same(12.0))
                        .inner_margin(egui::Margin::symmetric(10.0, 4.0))
                        .show(ui, |ui| {
                            ui.label(RichText::new(badge_text).size(12.0).strong().color(badge_fg));
                        });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let settings_btn = ui
                            .add(
                                egui::Button::new(RichText::new(MI_SETTINGS).size(17.5))
                                    .selected(self.show_settings_modal)
                                    .min_size(Vec2::new(32.0, 28.0)),
                            )
                            .on_hover_text("Settings & About");
                        if settings_btn.clicked() {
                            self.show_settings_modal = !self.show_settings_modal;
                        }

                        if has_notebooks {
                            ui.add_space(6.0);
                            let inspector_btn = ui.selectable_label(
                                self.view_mode == ViewMode::PageInspector,
                                RichText::new(format!("{MI_VISIBILITY} Page Inspector & Export"))
                                    .size(13.5),
                            );
                            if inspector_btn.clicked() {
                                self.ensure_notebook_loaded(self.selected_notebook);
                                if self.selected_export_pages.is_empty() {
                                    self.reset_selected_export_pages(self.selected_notebook);
                                }
                                self.view_mode = ViewMode::PageInspector;
                            }
                            let gallery_btn = ui.selectable_label(
                                self.view_mode == ViewMode::GalleryGreeting,
                                RichText::new(format!("{MI_LAYERS} Kindle Notebooks"))
                                    .size(13.5),
                            );
                            if gallery_btn.clicked() {
                                self.view_mode = ViewMode::GalleryGreeting;
                            }
                        }
                    });
                });

                ui.add_space(8.0);

                // Row 2: MTP / `.notebooks` Path Bar + Scan / Open Controls
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Source (.notebooks / MTP):")
                            .size(13.0)
                            .color(Color32::from_rgb(75, 78, 84)),
                    );

                    let edit_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.source_uri_input)
                            .desired_width(350.0)
                            .hint_text("mtp:/Kindle Scribe/Internal Storage/"),
                    );
                    let enter_pressed =
                        edit_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    let scan_btn = ui.add(
                        egui::Button::new(
                            RichText::new(format!("{MI_REFRESH} Scan Kindle MTP"))
                                .size(13.0)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(33, 96, 73))
                        .min_size(Vec2::new(142.0, 28.0)),
                    );
                    if scan_btn.clicked() || enter_pressed {
                        let uri = self.source_uri_input.clone();
                        self.scan_source(&uri);
                    }

                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(format!("{MI_FOLDER_OPEN} Browse Folder…"))
                                    .size(13.0),
                            )
                            .min_size(Vec2::new(124.0, 28.0)),
                        )
                        .on_hover_text(
                            "Select a mounted Kindle Scribe folder or local .notebooks directory",
                        )
                        .clicked()
                    {
                        if let Some(folder) = prompt_open_notebooks_folder() {
                            let s = folder.display().to_string();
                            self.source_uri_input = s.clone();
                            self.scan_source(&s);
                        }
                    }

                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(format!("{MI_FILE_UPLOAD} Upload notebook files…"))
                                    .size(13.0),
                            )
                            .min_size(Vec2::new(182.0, 28.0)),
                        )
                        .on_hover_text("Open one or more Kindle Scribe notebook files (often named 'nbk')")
                        .clicked()
                    {
                        self.trigger_upload_standalone_nbk();
                    }

                    if !self.notebooks.is_empty() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.search_filter)
                                    .desired_width(165.0)
                                    .hint_text("Filter notebooks…"),
                            );
                        });
                    }
                });

                // Optional export confirmation / error toast banner
                if let Some((msg, ok)) = self.export_toast.clone() {
                    ui.add_space(6.0);
                    let bg = if ok {
                        Color32::from_rgb(219, 245, 228)
                    } else {
                        Color32::from_rgb(253, 226, 226)
                    };
                    let fg = if ok {
                        Color32::from_rgb(18, 88, 48)
                    } else {
                        Color32::from_rgb(148, 28, 28)
                    };
                    egui::Frame::none()
                        .fill(bg)
                        .rounding(Rounding::same(6.0))
                        .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(msg).size(12.8).strong().color(fg));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("Dismiss").clicked() {
                                            self.export_toast = None;
                                        }
                                    },
                                );
                            });
                        });
                }
            });
    }

    fn render_bottom_status_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("bottom_status_panel")
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(240, 238, 232))
                    .inner_margin(egui::Margin::symmetric(18.0, 7.0))
                    .stroke(UiStroke::new(1.0_f32, Color32::from_rgb(220, 216, 208))),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&self.status_banner)
                            .size(12.0)
                            .color(Color32::from_rgb(72, 75, 80)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new("2520 PPI Scribe Sub-pixel Canvas | 72 DPI Vector PDF 1.7")
                                .size(11.5)
                                .color(Color32::from_rgb(112, 115, 122)),
                        );
                    });
                });
            });
    }

    /// Default Screen: Lists all notebooks discovered on the Kindle Scribe (with live page & template previews),
    /// or displays "Scribe is not connected" with a notebook upload button.
    fn render_gallery_greeting(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(250, 249, 245))
                    .inner_margin(egui::Margin::symmetric(24.0, 18.0)),
            )
            .show(ctx, |ui| {
                if self.notebooks.is_empty() && !self.is_scanning {
                    ui.vertical_centered(|ui| {
                        ui.add_space(90.0);
                        egui::Frame::none()
                            .fill(Color32::from_rgb(255, 254, 251))
                            .stroke(UiStroke::new(1.0_f32, Color32::from_rgb(218, 214, 205)))
                            .rounding(Rounding::same(12.0))
                            .inner_margin(egui::Margin::symmetric(36.0, 32.0))
                            .show(ui, |ui| {
                                ui.set_max_width(480.0);
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        RichText::new(MI_FILE_UPLOAD)
                                            .font(FontId::proportional(58.0))
                                            .color(Color32::from_rgb(132, 136, 142)),
                                    );
                                    ui.add_space(8.0);
                                    ui.label(
                                        RichText::new("Scribe is not connected")
                                            .font(FontId::proportional(24.0))
                                            .strong()
                                            .color(Color32::from_rgb(28, 30, 33)),
                                    );
                                    ui.add_space(8.0);
                                    ui.label(
                                        RichText::new(
                                            "If the files are not displayed, make sure your Kindle is unlocked and displays sharing files.\nTry a different USB cable and/or port on your device",
                                        )
                                        .size(12.8)
                                        .color(Color32::from_rgb(94, 97, 104)),
                                    );
                                    ui.add_space(18.0);
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("Upload notebook files")
                                                    .size(14.5)
                                                    .strong()
                                                    .color(Color32::WHITE),
                                            )
                                            .fill(Color32::from_rgb(26, 102, 76))
                                            .min_size(Vec2::new(245.0, 38.0)),
                                        )
                                        .clicked()
                                    {
                                        self.trigger_upload_standalone_nbk();
                                    }
                                    ui.add_space(12.0);
                                    let controls_width = ui.available_width();
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(controls_width, 30.0),
                                        egui::Layout::left_to_right(egui::Align::Center)
                                            .with_main_align(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new(format!(
                                                            "{MI_REFRESH} Retry Kindle MTP Scan"
                                                        ))
                                                        .size(12.8),
                                                    )
                                                    .min_size(Vec2::new(178.0, 30.0)),
                                                )
                                                .clicked()
                                            {
                                                let uri = self.source_uri_input.clone();
                                                self.scan_source(&uri);
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new(format!(
                                                            "{MI_FOLDER_OPEN} Browse Mounted Folder…"
                                                        ))
                                                        .size(12.8),
                                                    )
                                                    .min_size(Vec2::new(188.0, 30.0)),
                                                )
                                                .clicked()
                                            {
                                                if let Some(folder) = prompt_open_notebooks_folder() {
                                                    let s = folder.display().to_string();
                                                    self.source_uri_input = s.clone();
                                                    self.scan_source(&s);
                                                }
                                            }
                                        },
                                    );
                                });
                            });
                    });
                    return;
                }

                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Kindle Scribe Notebooks")
                                .font(FontId::proportional(23.0))
                                .strong()
                                .color(Color32::from_rgb(28, 30, 33)),
                        );
                        ui.label(
                            RichText::new(
                                "Select any notebook below to inspect its pages and templates, or export it to PDF.",
                            )
                            .size(13.5)
                            .color(Color32::from_rgb(94, 97, 104)),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(sel_doc) = self.notebooks.get(self.selected_notebook) {
                            let export_label = format!(
                                "{MI_PDF} Export '{}' as PDF…",
                                truncate_label(&sel_doc.title, 26)
                            );
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(export_label)
                                            .size(13.5)
                                            .strong()
                                            .color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgb(26, 102, 76))
                                    .min_size(Vec2::new(210.0, 34.0)),
                                )
                                .clicked()
                            {
                                let idx = self.selected_notebook;
                                self.trigger_export_dialog(idx);
                            }
                        }

                        if self.connected_via_mtp || self.notebooks.len() > 1 {
                            ui.add_space(8.0);
                            let dir_arrow = if self.sort_descending {
                                MI_ARROW_DOWNWARD
                            } else {
                                MI_ARROW_UPWARD
                            };
                            let filter_btn_label =
                                format!("{MI_FILTER_LIST} Filter: {} {dir_arrow}", self.sort_by.label());
                            ui.menu_button(
                                RichText::new(filter_btn_label)
                                    .size(13.0)
                                    .strong()
                                    .color(Color32::from_rgb(30, 34, 38)),
                                |ui| {
                                    ui.label(
                                        RichText::new("Sort Notebooks By")
                                            .size(11.5)
                                            .strong()
                                            .color(Color32::from_rgb(100, 104, 112)),
                                    );
                                    ui.separator();
                                    for &mode in &NotebookSortBy::ALL {
                                        let selected = self.sort_by == mode;
                                        if ui
                                            .selectable_label(
                                                selected,
                                                RichText::new(mode.label()).size(13.0),
                                            )
                                            .clicked()
                                        {
                                            if self.sort_by != mode {
                                                self.sort_by = mode;
                                                self.sort_descending = true;
                                            }
                                            ui.close_menu();
                                        }
                                    }
                                    ui.separator();
                                    ui.label(
                                        RichText::new("Sort Order")
                                            .size(11.5)
                                            .strong()
                                            .color(Color32::from_rgb(100, 104, 112)),
                                    );
                                    if ui
                                        .selectable_label(
                                            self.sort_descending,
                                            RichText::new(format!(
                                                "{MI_ARROW_DOWNWARD} Descending (newest / highest first)"
                                            ))
                                            .size(13.0),
                                        )
                                        .clicked()
                                    {
                                        self.sort_descending = true;
                                        ui.close_menu();
                                    }
                                    if ui
                                        .selectable_label(
                                            !self.sort_descending,
                                            RichText::new(format!(
                                                "{MI_ARROW_UPWARD} Ascending (oldest / lowest first)"
                                            ))
                                            .size(13.0),
                                        )
                                        .clicked()
                                    {
                                        self.sort_descending = false;
                                        ui.close_menu();
                                    }
                                    ui.separator();
                                    ui.checkbox(
                                        &mut self.only_with_strokes,
                                        "Only notes with strokes",
                                    );
                                    if self.category_filter == NoteCategoryFilter::PdfAnnotations {
                                        ui.checkbox(
                                            &mut self.only_with_matching_pdf,
                                            "Only notes with matching PDF",
                                        )
                                        .on_hover_text(
                                            "Hide PDOC annotations whose original PDF could not be found in documents/",
                                        );
                                    }
                                },
                            );
                        }
                    });
                });

                ui.add_space(14.0);

                if self.notebooks.is_empty() && self.is_scanning {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let avail_w = ui.available_width().max(260.0);
                            let card_w = 246.0f32;
                            let card_gap = 20.0f32;
                            let cols = ((avail_w + card_gap) / (card_w + card_gap))
                                .floor()
                                .max(1.0) as usize;

                            let skeleton_indices: Vec<usize> = (0..6).collect();
                            for row_chunk in skeleton_indices.chunks(cols) {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = card_gap;
                                    for &s_idx in row_chunk {
                                        draw_skeleton_notebook_card(ui, card_w, s_idx);
                                    }
                                });
                                ui.add_space(card_gap);
                            }
                        });
                    return;
                }

                let standalone_count = self
                    .notebooks
                    .iter()
                    .filter(|nb| !nb.is_pdf_annotation)
                    .count();
                let pdf_annot_count = self
                    .notebooks
                    .iter()
                    .filter(|nb| nb.is_pdf_annotation)
                    .count();

                let query = self.search_filter.trim().to_ascii_lowercase();
                let mut visible_indices: Vec<usize> = self
                    .notebooks
                    .iter()
                    .enumerate()
                    .filter(|&(i, nb)| {
                        let matches_category = match self.category_filter {
                            NoteCategoryFilter::StandaloneNotes => !nb.is_pdf_annotation,
                            NoteCategoryFilter::PdfAnnotations => nb.is_pdf_annotation,
                        };
                        let matches_pdf = if self.category_filter
                            == NoteCategoryFilter::PdfAnnotations
                            && self.only_with_matching_pdf
                        {
                            self.pdf_index_built && self.notebook_has_matching_pdf(i, nb)
                        } else {
                            true
                        };
                        let matches_query = query.is_empty()
                            || nb.title.to_ascii_lowercase().contains(&query)
                            || nb.folder_name.to_ascii_lowercase().contains(&query)
                            || nb.id.to_ascii_lowercase().contains(&query)
                            || nb
                                .attached_pdf_name
                                .as_deref()
                                .map(|p| p.to_ascii_lowercase().contains(&query))
                                .unwrap_or(false)
                            || nb
                                .pdoc_id
                                .as_deref()
                                .map(|p| p.to_ascii_lowercase().contains(&query))
                                .unwrap_or(false)
                            || nb
                                .book_id
                                .as_deref()
                                .map(|b| b.to_ascii_lowercase().contains(&query))
                                .unwrap_or(false)
                            || nb.template.label().to_ascii_lowercase().contains(&query);
                        let matches_strokes = !self.only_with_strokes || nb.total_strokes() > 0;
                        matches_category && matches_pdf && matches_query && matches_strokes
                    })
                    .map(|(i, _)| i)
                    .collect();

                sort_notebook_indices(
                    &self.notebooks,
                    &mut visible_indices,
                    self.sort_by,
                    self.sort_descending,
                );

                // Keyboard shortcuts on the gallery: Ctrl+A selects all visible notebooks, Esc clears
                let any_modal_open = self.save_modal.is_some()
                    || self.bulk_export_modal.is_some()
                    || self.delete_modal.is_some()
                    || self.open_file_modal.is_some()
                    || self.rename_modal.is_some();
                if !any_modal_open && !ctx.wants_keyboard_input() {
                    let select_all_pressed = ctx.input(|i| {
                        (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(egui::Key::A)
                    });
                    if select_all_pressed {
                        for &idx in &visible_indices {
                            self.multi_selected.insert(idx);
                        }
                    }
                    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) && !self.multi_selected.is_empty() {
                        self.multi_selected.clear();
                    }
                }

                let ctrl_held = ctx.input(|i| i.modifiers.ctrl || i.modifiers.command);
                let visible_selected_count = visible_indices
                    .iter()
                    .filter(|idx| self.multi_selected.contains(idx))
                    .count();
                let all_visible_selected =
                    !visible_indices.is_empty() && visible_selected_count == visible_indices.len();
                let total_selected = self
                    .multi_selected
                    .iter()
                    .filter(|&&i| i < self.notebooks.len())
                    .count();

                // Bulk-selection & batch action bar
                let bar_fill = if total_selected > 0 {
                    Color32::from_rgb(236, 245, 240)
                } else {
                    Color32::from_rgb(245, 243, 238)
                };
                let bar_stroke = if total_selected > 0 {
                    Color32::from_rgb(165, 206, 185)
                } else {
                    Color32::from_rgb(220, 216, 208)
                };
                egui::Frame::none()
                    .fill(bar_fill)
                    .stroke(UiStroke::new(1.0_f32, bar_stroke))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(egui::Margin::symmetric(12.0, 8.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let select_btn_label = if all_visible_selected {
                                format!("{MI_CHECK_BOX_OUTLINE} Deselect All")
                            } else {
                                format!("{MI_CHECK_BOX} Select All (Ctrl+A)")
                            };
                            if ui
                                .add_enabled(
                                    !visible_indices.is_empty(),
                                    egui::Button::new(RichText::new(select_btn_label).size(12.8))
                                        .min_size(Vec2::new(148.0, 28.0)),
                                )
                                .clicked()
                            {
                                if all_visible_selected {
                                    self.multi_selected.clear();
                                } else {
                                    for &idx in &visible_indices {
                                        self.multi_selected.insert(idx);
                                    }
                                }
                            }

                            if total_selected > 0 {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(format!("{total_selected} selected"))
                                        .size(13.0)
                                        .strong()
                                        .color(Color32::from_rgb(22, 92, 66)),
                                );
                                if ui
                                    .add(
                                        egui::Button::new(RichText::new("Clear").size(12.2))
                                            .min_size(Vec2::new(56.0, 26.0)),
                                    )
                                    .clicked()
                                {
                                    self.multi_selected.clear();
                                }

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new(format!(
                                                        "{MI_DELETE} Delete Selected ({total_selected})…"
                                                    ))
                                                    .size(12.8)
                                                    .strong()
                                                    .color(Color32::WHITE),
                                                )
                                                .fill(Color32::from_rgb(178, 42, 42))
                                                .min_size(Vec2::new(168.0, 28.0)),
                                            )
                                            .clicked()
                                        {
                                            self.request_delete_selected();
                                        }
                                        ui.add_space(8.0);
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new(format!(
                                                        "{MI_PDF} Export Selected ({total_selected}) as PDF…"
                                                    ))
                                                    .size(12.8)
                                                    .strong()
                                                    .color(Color32::WHITE),
                                                )
                                                .fill(Color32::from_rgb(26, 102, 76))
                                                .min_size(Vec2::new(212.0, 28.0)),
                                            )
                                            .clicked()
                                        {
                                            self.trigger_bulk_export();
                                        }
                                    },
                                );
                            } else {
                                ui.add_space(8.0);
                                ui.label(
                                    RichText::new(
                                        "Tip: Click the top-left box on any card or Ctrl+Click to multi-select • Ctrl+A selects all",
                                    )
                                    .size(12.2)
                                    .color(Color32::from_rgb(104, 108, 116)),
                                );
                            }
                        });
                    });

                ui.add_space(8.0);

                // Square slider directly under "Select All" switching between Standalone Notes & Annotation on PDF's
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    let prev_filter = self.category_filter;
                    draw_category_square_slider(
                        ui,
                        &mut self.category_filter,
                        standalone_count,
                        pdf_annot_count,
                    );
                    if self.category_filter != prev_filter {
                        self.multi_selected.clear();
                        if self.category_filter == NoteCategoryFilter::PdfAnnotations {
                            self.start_pdf_index_build_if_needed();
                        }
                        let (lock, cvar) = &*self.render_queue;
                        let mut st = lock.lock().unwrap();
                        st.category_filter = self.category_filter;
                        st.pending_visible.clear();
                        cvar.notify_all();
                    }
                    ui.add_space(12.0);
                    let count_summary = if self.category_filter
                        == NoteCategoryFilter::PdfAnnotations
                        && self.only_with_matching_pdf
                        && self.pdf_index_built
                    {
                        let matched_count = self
                            .notebooks
                            .iter()
                            .enumerate()
                            .filter(|&(i, nb)| {
                                nb.is_pdf_annotation && self.notebook_has_matching_pdf(i, nb)
                            })
                            .count();
                        format!(
                            "{standalone_count} standalone • {matched_count} with matching PDF (of {pdf_annot_count} PDOC)"
                        )
                    } else {
                        format!("{standalone_count} standalone • {pdf_annot_count} PDF annotations")
                    };
                    ui.label(
                        RichText::new(count_summary)
                            .size(12.2)
                            .color(Color32::from_rgb(104, 108, 116)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(12.0);
                        let (btn_text, btn_fill, btn_fg) = if self.exclude_markers_in_pdf {
                            (
                                format!("{MI_FORMAT_CLEAR} Markers Removed on Export"),
                                Color32::from_rgb(26, 102, 76),
                                Color32::WHITE,
                            )
                        } else {
                            (
                                format!("{MI_FORMAT_CLEAR} Remove Markers on Export"),
                                Color32::from_rgb(245, 243, 238),
                                Color32::from_rgb(45, 48, 54),
                            )
                        };
                        if ui
                            .add(
                                egui::Button::new(RichText::new(btn_text).size(12.5).strong().color(btn_fg))
                                    .fill(btn_fill)
                                    .min_size(Vec2::new(190.0, 30.0)),
                            )
                            .on_hover_text(
                                "Toggle to exclude grey marker / highlighter indications when exporting to PDF",
                            )
                            .clicked()
                        {
                            self.exclude_markers_in_pdf = !self.exclude_markers_in_pdf;
                        }
                    });
                });

                ui.add_space(12.0);

                if self.category_filter == NoteCategoryFilter::PdfAnnotations
                    && self.only_with_matching_pdf
                    && self.pdf_index_building
                {
                    ui.vertical_centered(|ui| {
                        ui.add_space(56.0);
                        ui.spinner();
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("Matching PDF annotations against documents/ PDFs…")
                                .size(15.5)
                                .color(Color32::from_rgb(100, 104, 112)),
                        );
                    });
                    ctx.request_repaint();
                    return;
                }

                if visible_indices.is_empty() {
                    let empty_msg = match self.category_filter {
                        NoteCategoryFilter::StandaloneNotes => {
                            if self.notebooks.is_empty() {
                                "No notebooks found yet."
                            } else if !query.is_empty() || self.only_with_strokes {
                                "No standalone notes match your search or filter."
                            } else {
                                "No standalone notes found. Try switching to \"Annotation on PDF's\" above."
                            }
                        }
                        NoteCategoryFilter::PdfAnnotations => {
                            if self.only_with_matching_pdf && pdf_annot_count > 0 && query.is_empty() && !self.only_with_strokes {
                                "No PDF annotations with a matching PDF found.\nTip: Close the PDF or sleep/wake your Kindle to flush its .sdr folder, or uncheck \"Only notes with matching PDF\" in Filter."
                            } else if !query.is_empty() || self.only_with_strokes || self.only_with_matching_pdf {
                                "No PDF annotations match your search or filter."
                            } else {
                                "No PDF annotations (PDOC folders) found."
                            }
                        }
                    };
                    ui.vertical_centered(|ui| {
                        ui.add_space(56.0);
                        ui.label(
                            RichText::new(empty_msg)
                                .size(16.5)
                                .color(Color32::from_rgb(100, 104, 112)),
                        );
                    });
                    return;
                }

                let mut action_inspect: Option<usize> = None;
                let mut action_rename: Option<usize> = None;
                let mut action_toggle_select: Vec<usize> = Vec::new();
                let mut visible_unloaded: Vec<(usize, DiscoveredStub)> = Vec::new();

                let avail_w = ui.available_width().max(260.0);
                let card_w = 246.0f32;
                let card_h = 400.0f32;
                let card_gap = 20.0f32;
                let cols = ((avail_w + card_gap) / (card_w + card_gap))
                    .floor()
                    .max(1.0) as usize;
                let total_rows = visible_indices.len().div_ceil(cols);
                let row_h = card_h + card_gap;

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show_rows(ui, row_h, total_rows, |ui, row_range| {
                        for row_idx in row_range {
                            let start = row_idx * cols;
                            let end = (start + cols).min(visible_indices.len());
                            let row_chunk = &visible_indices[start..end];
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = card_gap;
                                for &nb_idx in row_chunk {
                                    let is_selected = self.selected_notebook == nb_idx;
                                    let is_multi_selected = self.multi_selected.contains(&nb_idx);

                                    // Queue unloaded visible cards for background rendering (newest first)
                                    if let Some(stub) = self.unloaded_stubs.get(&nb_idx) {
                                        visible_unloaded.push((nb_idx, stub.clone()));
                                    }

                                    // Only request PDF background textures for already-parsed visible PDOC cards
                                    let pdf_req = if !self.unloaded_stubs.contains_key(&nb_idx) {
                                        let nb = &self.notebooks[nb_idx];
                                        if nb.is_pdf_annotation {
                                            nb.attached_pdf_path.clone().map(|p| {
                                                let pg_num = notebook_display_page_indices(nb)
                                                    .first()
                                                    .and_then(|&page_idx| nb.pages.get(page_idx))
                                                    .map(|page| page.page_number.max(1))
                                                    .unwrap_or(1);
                                                (p, pg_num)
                                            })
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    };
                                    let (pdf_bg_tex, pdf_bg_loading) =
                                        if let Some((pdf_path, pg_num)) = pdf_req {
                                            self.ensure_pdf_bg_texture(ctx, &pdf_path, pg_num, 440)
                                        } else {
                                            (None, false)
                                        };

                                    let nb = &self.notebooks[nb_idx];
                                    let is_ready = self.rendered_indices.contains(&nb_idx)
                                        && !self.unloaded_stubs.contains_key(&nb_idx)
                                        && !pdf_bg_loading;

                                    let act = draw_notebook_greeting_card(
                                        ui,
                                        nb,
                                        is_selected,
                                        is_multi_selected,
                                        ctrl_held,
                                        card_w,
                                        card_h,
                                        self.template_override,
                                        if self.include_template_in_pdf {
                                            self.template_opacity
                                        } else {
                                            0.0
                                        },
                                        is_ready,
                                        pdf_bg_tex,
                                    );
                                    if act.toggle_select {
                                        action_toggle_select.push(nb_idx);
                                    } else if act.rename {
                                        action_rename = Some(nb_idx);
                                    } else if act.open {
                                        action_inspect = Some(nb_idx);
                                    }
                                }
                            });
                            ui.add_space(card_gap);
                        }
                    });

                // Sort visible unrendered cards newest-first ("last notes taken first")
                // and push to background worker; off-screen older notes wait until scrolled down.
                if !visible_unloaded.is_empty() {
                    visible_unloaded.sort_by(|a, b| {
                        b.1.modified_unix_secs
                            .cmp(&a.1.modified_unix_secs)
                            .then_with(|| a.0.cmp(&b.0))
                    });
                    let (lock, cvar) = &*self.render_queue;
                    let mut st = lock.lock().unwrap();
                    if st.generation == self.scan_generation {
                        st.category_filter = self.category_filter;
                        let in_flight = st.in_flight.clone();
                        st.pending_visible = visible_unloaded
                            .into_iter()
                            .filter(|(idx, _)| !in_flight.contains(idx))
                            .collect();
                        if !st.pending_visible.is_empty() {
                            cvar.notify_one();
                        }
                    }
                } else {
                    let (lock, _) = &*self.render_queue;
                    let mut st = lock.lock().unwrap();
                    if st.generation == self.scan_generation {
                        st.category_filter = self.category_filter;
                        st.pending_visible.clear();
                    }
                }

                for idx in action_toggle_select {
                    self.toggle_multi_select(idx);
                }
                if let Some(idx) = action_rename {
                    self.ensure_notebook_loaded(idx);
                    let current = self.notebooks[idx].title.clone();
                    self.rename_modal = Some(RenameModalState {
                        notebook_idx: idx,
                        name_input: current,
                    });
                }
                if let Some(idx) = action_inspect {
                    self.ensure_notebook_loaded(idx);
                    if self.selected_notebook != idx || self.selected_export_pages.is_empty() {
                        self.reset_selected_export_pages(idx);
                    }
                    self.selected_notebook = idx;
                    self.selected_page = 0;
                    self.view_mode = ViewMode::PageInspector;
                }
            });
    }

    /// Detailed Multi-Page Preview & PDF Export Inspector.
    fn render_page_inspector(&mut self, ctx: &egui::Context) {
        let visible_page_indices = self
            .notebooks
            .get(self.selected_notebook)
            .map(notebook_display_page_indices)
            .unwrap_or_default();
        if !visible_page_indices.contains(&self.selected_page) {
            if let Some(&first_page) = visible_page_indices.first() {
                self.selected_page = first_page;
            }
        }

        // Left sidebar: miniature template strip of all discovered notebooks
        egui::SidePanel::left("inspector_notebook_rail")
            .resizable(true)
            .default_width(255.0)
            .width_range(210.0..=340.0)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(244, 242, 236))
                    .inner_margin(egui::Margin::symmetric(12.0, 12.0))
                    .stroke(UiStroke::new(1.0_f32, Color32::from_rgb(220, 216, 208))),
            )
            .show(ctx, |ui| {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(format!("{MI_ARROW_BACK} Back to Grid View"))
                                .size(13.0)
                                .strong(),
                        )
                        .min_size(Vec2::new(ui.available_width(), 30.0)),
                    )
                    .clicked()
                {
                    self.view_mode = ViewMode::GalleryGreeting;
                }
                ui.add_space(10.0);
                ui.label(
                    RichText::new(format!("Notebooks ({})", self.notebooks.len()))
                        .size(12.5)
                        .strong()
                        .color(Color32::from_rgb(90, 93, 100)),
                );
                ui.add_space(6.0);

                let mut rail_indices: Vec<usize> = self
                    .notebooks
                    .iter()
                    .enumerate()
                    .filter(|&(i, nb)| match self.category_filter {
                        NoteCategoryFilter::StandaloneNotes => !nb.is_pdf_annotation,
                        NoteCategoryFilter::PdfAnnotations => {
                            nb.is_pdf_annotation
                                && (!self.only_with_matching_pdf
                                    || !self.pdf_index_built
                                    || self.notebook_has_matching_pdf(i, nb))
                        }
                    })
                    .map(|(i, _)| i)
                    .collect();
                if !rail_indices.contains(&self.selected_notebook)
                    && self.selected_notebook < self.notebooks.len()
                {
                    rail_indices.insert(0, self.selected_notebook);
                }
                sort_notebook_indices(
                    &self.notebooks,
                    &mut rail_indices,
                    self.sort_by,
                    self.sort_descending,
                );

                let mut newly_selected = None;
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for idx in rail_indices {
                        let nb = &self.notebooks[idx];
                        let is_sel = idx == self.selected_notebook;
                        let bg = if is_sel {
                            Color32::from_rgb(223, 238, 230)
                        } else {
                            Color32::from_rgb(252, 251, 248)
                        };
                        let border = if is_sel {
                            Color32::from_rgb(33, 105, 76)
                        } else {
                            Color32::from_rgb(222, 218, 210)
                        };

                        let resp = egui::Frame::none()
                            .fill(bg)
                            .stroke(UiStroke::new(if is_sel { 1.6_f32 } else { 1.0_f32 }, border))
                            .rounding(Rounding::same(8.0))
                            .inner_margin(egui::Margin::symmetric(8.0, 8.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    // Tiny live page miniature (42x56) with hover lift
                                    let (mini_rect, mini_resp) = ui.allocate_exact_size(
                                        Vec2::new(42.0, 56.0),
                                        Sense::click(),
                                    );
                                    let mini_hovered = mini_resp.hovered();
                                    let draw_rect = if mini_hovered {
                                        mini_rect.expand(1.5)
                                    } else {
                                        mini_rect
                                    };
                                    let is_ready = self.rendered_indices.contains(&idx)
                                        && !self.unloaded_stubs.contains_key(&idx);
                                    if is_ready {
                                        if let Some(first_page) = notebook_display_page_indices(nb)
                                            .first()
                                            .and_then(|&page_idx| nb.pages.get(page_idx))
                                        {
                                            paint_notebook_sheet(
                                                ui.painter(),
                                                draw_rect,
                                                first_page,
                                                nb.template,
                                                self.template_override,
                                                true,
                                                self.template_opacity,
                                            );
                                        } else {
                                            let blank_page = NotebookPage::empty_with_template(
                                                1,
                                                nb.template,
                                            );
                                            paint_notebook_sheet(
                                                ui.painter(),
                                                draw_rect,
                                                &blank_page,
                                                nb.template,
                                                self.template_override,
                                                true,
                                                self.template_opacity,
                                            );
                                        }
                                    } else {
                                        let time = ui.input(|i| i.time);
                                        draw_loading_reading_line_animation(ui.painter(), draw_rect, time);
                                    }
                                    if mini_hovered {
                                        ui.painter().rect_stroke(
                                            draw_rect,
                                            Rounding::same(4.0),
                                            UiStroke::new(1.8_f32, Color32::from_rgb(26, 102, 76)),
                                        );
                                        newly_selected = newly_selected.or_else(|| {
                                            mini_resp.clicked().then_some(idx)
                                        });
                                    }
                                    let _ = mini_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                                    ui.add_space(4.0);
                                    ui.vertical(|ui| {
                                        ui.label(
                                            RichText::new(truncate_label(&nb.title, 24))
                                                .size(13.0)
                                                .strong()
                                                .color(Color32::from_rgb(28, 30, 33)),
                                        );
                                        if nb.folder_name != nb.title {
                                            ui.label(
                                                RichText::new(truncate_label(&nb.folder_name, 26))
                                                    .size(10.8)
                                                    .color(Color32::from_rgb(122, 126, 134)),
                                            );
                                        }
                                        ui.label(
                                            RichText::new(format!(
                                                "{} • {} pg",
                                                nb.template.label(),
                                                nb.pages.len()
                                            ))
                                            .size(11.5)
                                            .color(Color32::from_rgb(100, 104, 112)),
                                        );
                                    });
                                });
                            });
                        if resp
                            .response
                            .interact(Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            newly_selected = Some(idx);
                        }
                        ui.add_space(6.0);
                    }
                });

                if let Some(idx) = newly_selected {
                    self.ensure_notebook_loaded(idx);
                    self.selected_notebook = idx;
                    self.selected_page = 0;
                    self.reset_selected_export_pages(idx);
                }
            });

        // Right inspector & Export Controls panel
        egui::SidePanel::right("inspector_export_panel")
            .resizable(true)
            .default_width(305.0)
            .width_range(260.0..=395.0)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(245, 243, 238))
                    .inner_margin(egui::Margin::symmetric(16.0, 14.0))
                    .stroke(UiStroke::new(1.0_f32, Color32::from_rgb(220, 216, 208))),
            )
            .show(ctx, |ui| {
                let Some(nb_idx) = (self.selected_notebook < self.notebooks.len())
                    .then_some(self.selected_notebook)
                else {
                    ui.label("No notebook selected.");
                    return;
                };

                let doc_title = self.notebooks[nb_idx].title.clone();
                let doc_folder = self.notebooks[nb_idx].folder_name.clone();
                let doc_book_id = self.notebooks[nb_idx].book_id.clone();
                let doc_is_pdf_annot = self.notebooks[nb_idx].is_pdf_annotation;
                let doc_pdoc_id = self.notebooks[nb_idx].pdoc_id.clone();
                let doc_attached_pdf_path = self.notebooks[nb_idx].attached_pdf_path.clone();
                let doc_attached_pdf_name = self.notebooks[nb_idx].attached_pdf_name.clone();
                let doc_tpl = self.notebooks[nb_idx].template;
                let page_count = self.notebooks[nb_idx].pages.len();
                let visible_page_count = visible_page_indices.len();
                let displayed_page_count = if doc_is_pdf_annot {
                    visible_page_count
                } else {
                    page_count
                };
                let stroke_count = self.notebooks[nb_idx].total_strokes();
                let source_path = self.notebooks[nb_idx].source_display_path.clone();
                let modified_label = self.notebooks[nb_idx].modified_label.clone();
                let diag = self.notebooks[nb_idx].diagnostics.clone();

                // Ensure selected_export_pages stays bounded to page_count
                self.selected_export_pages.retain(|&p| p < page_count);
                if self.selected_export_pages.is_empty() && page_count == 1 {
                    // Keep easy access; don't force if user explicitly clicked None
                }

                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&doc_title)
                                .font(FontId::proportional(17.5))
                                .strong()
                                .color(Color32::from_rgb(24, 26, 29)),
                        )
                        .wrap(),
                    );
                });
                if doc_folder != doc_title && !doc_folder.is_empty() {
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Folder: {doc_folder}"))
                                .size(11.5)
                                .color(Color32::from_rgb(112, 116, 124)),
                        )
                        .wrap(),
                    );
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "{displayed_page_count} page(s) • {stroke_count} strokes • {modified_label}"
                        ))
                        .size(12.2)
                        .color(Color32::from_rgb(95, 99, 106)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button(format!("{MI_EDIT} Rename…"))
                            .on_hover_text("Assign or change the notebook display name")
                            .clicked()
                        {
                            self.rename_modal = Some(RenameModalState {
                                notebook_idx: nb_idx,
                                name_input: doc_title.clone(),
                            });
                        }
                    });
                });
                if let Some(ref bid) = doc_book_id {
                    ui.label(
                        RichText::new(format!("Book ID: {bid}"))
                            .size(11.0)
                            .monospace()
                            .color(Color32::from_rgb(120, 124, 132)),
                    );
                }
                if doc_is_pdf_annot {
                    ui.add_space(4.0);
                    let (badge_bg, badge_fg, badge_txt) =
                        if let Some(ref pdf_name) = doc_attached_pdf_name {
                            (
                                Color32::from_rgb(225, 240, 248),
                                Color32::from_rgb(22, 78, 122),
                                format!("{MI_PDF} Attached PDF: {pdf_name}"),
                            )
                        } else {
                            (
                                Color32::from_rgb(252, 240, 214),
                                Color32::from_rgb(138, 86, 16),
                                format!(
                                    "{MI_PDF} PDF Annotation (PDOC: {}) — original PDF not in documents/",
                                    doc_pdoc_id.as_deref().unwrap_or("unknown")
                                ),
                            )
                        };
                    egui::Frame::none()
                        .fill(badge_bg)
                        .rounding(Rounding::same(6.0))
                        .inner_margin(egui::Margin::symmetric(8.0, 5.0))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(badge_txt)
                                        .size(11.5)
                                        .strong()
                                        .color(badge_fg),
                                )
                                .wrap(),
                            );
                        });
                }

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(8.0);

                ui.label(
                    RichText::new(format!("{MI_TUNE} Paper Template & PDF Settings"))
                        .size(13.5)
                        .strong()
                        .color(Color32::from_rgb(40, 43, 48)),
                );
                ui.add_space(6.0);

                ui.checkbox(
                    &mut self.include_template_in_pdf,
                    "Include paper template lines in PDF",
                );
                ui.add_space(4.0);
                ui.checkbox(
                    &mut self.exclude_markers_in_pdf,
                    "Remove marker indications when exporting",
                )
                .on_hover_text(
                    "Exclude grey marker / highlighter strokes from the exported PDF (also previews here)",
                );
                ui.add_space(4.0);
                ui.add_enabled_ui(self.include_template_in_pdf, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Template opacity:").size(12.2));
                        ui.add(
                            egui::Slider::new(&mut self.template_opacity, 0.05..=1.0)
                                .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                        );
                    });
                });
                ui.add_space(6.0);

                let current_tpl_label = match self.template_override {
                    None => format!("Auto ({})", doc_tpl.label()),
                    Some(t) => t.label().to_string(),
                };
                egui::ComboBox::from_label("Template")
                    .selected_text(current_tpl_label)
                    .width(195.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.template_override,
                            None,
                            format!("Auto ({})", doc_tpl.label()),
                        );
                        for &tpl in PaperTemplate::ALL {
                            ui.selectable_value(
                                &mut self.template_override,
                                Some(tpl),
                                tpl.label(),
                            );
                        }
                    });

                ui.add_space(10.0);

                // Export Selected Pages controls
                let sel_page_count = visible_page_indices
                    .iter()
                    .filter(|idx| self.selected_export_pages.contains(idx))
                    .count();
                let all_pages_selected = sel_page_count == displayed_page_count;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Pages to export ({sel_page_count}/{displayed_page_count})"
                        ))
                        .size(12.5)
                        .strong()
                        .color(Color32::from_rgb(48, 52, 58)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("None").clicked() {
                            self.selected_export_pages.clear();
                        }
                        if ui.small_button("Current").clicked() {
                            self.selected_export_pages.clear();
                            if self.selected_page < page_count {
                                self.selected_export_pages.insert(self.selected_page);
                            }
                        }
                        if ui.small_button("All").clicked() {
                            self.selected_export_pages.clear();
                            for &i in &visible_page_indices {
                                self.selected_export_pages.insert(i);
                            }
                        }
                    });
                });

                ui.add_space(10.0);

                // Primary Export CTA Button -> Exports selected pages (or all when all are checked)
                let export_cta_label = if all_pages_selected {
                    format!("{MI_PDF} Export All Pages as PDF…")
                } else {
                    format!(
                        "{MI_PDF} Export Selected ({sel_page_count}/{displayed_page_count}) as PDF…"
                    )
                };
                let chosen_pages_vec: Option<Vec<usize>> = if all_pages_selected {
                    None
                } else {
                    Some(self.selected_export_pages.iter().copied().collect())
                };
                if ui
                    .add_enabled(
                        sel_page_count > 0,
                        egui::Button::new(
                            RichText::new(export_cta_label)
                                .font(FontId::proportional(14.8))
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(26, 102, 76))
                        .min_size(Vec2::new(ui.available_width(), 40.0)),
                    )
                    .on_hover_text(
                        "Export the checked pages below (or all pages) as a vector .pdf file",
                    )
                    .clicked()
                {
                    self.trigger_export_dialog_pages(nb_idx, chosen_pages_vec.clone());
                }

                ui.add_space(6.0);
                if ui
                    .add_enabled(
                        sel_page_count > 0,
                        egui::Button::new(RichText::new("Specify Save Path Manually…").size(12.2))
                            .min_size(Vec2::new(ui.available_width(), 28.0)),
                    )
                    .clicked()
                {
                    self.open_manual_save_modal_pages(nb_idx, chosen_pages_vec);
                }

                ui.add_space(14.0);
                ui.separator();
                ui.add_space(8.0);

                // Page thumbnails for quick multi-page jumping & page export selection
                let page_strip_title = if doc_is_pdf_annot {
                    "Annotated PDF pages (check to include in PDF)"
                } else {
                    "Pages in Notebook (check to include in PDF)"
                };
                ui.label(
                    RichText::new(page_strip_title)
                        .size(12.5)
                        .strong()
                        .color(Color32::from_rgb(55, 58, 64)),
                );
                ui.add_space(6.0);

                let pages_snapshot: Vec<(usize, usize, NotebookPage)> = visible_page_indices
                    .iter()
                    .filter_map(|&page_idx| {
                        self.notebooks[nb_idx]
                            .pages
                            .get(page_idx)
                            .cloned()
                            .map(|page| {
                                let pdf_page_number = page.page_number.max(1);
                                (page_idx, pdf_page_number, page)
                            })
                    })
                    .collect();
                let strip_pdf_bgs: Vec<(Option<egui::TextureId>, bool)> = pages_snapshot
                    .iter()
                    .map(|(_, pdf_page_number, _)| {
                        if doc_is_pdf_annot {
                            if let Some(ref pdf_path) = doc_attached_pdf_path {
                                return self.ensure_pdf_bg_texture(
                                    ctx,
                                    pdf_path,
                                    *pdf_page_number,
                                    260,
                                );
                            }
                        }
                        (None, false)
                    })
                    .collect();
                let tpl_opacity = if self.include_template_in_pdf {
                    self.template_opacity
                } else {
                    0.0
                };
                egui::ScrollArea::horizontal()
                    .id_salt("page_strip")
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for (display_idx, (p_idx, pdf_page_number, pg)) in
                                pages_snapshot.iter().enumerate()
                            {
                                let is_cur = *p_idx == self.selected_page;
                                let mut is_checked = self.selected_export_pages.contains(p_idx);
                                let (pg_bg_tex, pg_bg_loading) = strip_pdf_bgs[display_idx];
                                ui.vertical(|ui| {
                                    let (r, resp) = ui.allocate_exact_size(
                                        Vec2::new(62.0, 82.0),
                                        Sense::click(),
                                    );
                                    if pg_bg_loading {
                                        let time = ui.input(|i| i.time);
                                        draw_loading_reading_line_animation(
                                            ui.painter(),
                                            r,
                                            time + (display_idx as f64) * 0.25,
                                        );
                                        ui.ctx().request_repaint();
                                    } else {
                                        paint_notebook_sheet_with_bg(
                                            ui.painter(),
                                            r,
                                            pg,
                                            doc_tpl,
                                            self.template_override,
                                            self.include_template_in_pdf && pg_bg_tex.is_none(),
                                            tpl_opacity,
                                            !self.exclude_markers_in_pdf,
                                            pg_bg_tex,
                                        );
                                    }
                                    if is_cur {
                                        ui.painter().rect_stroke(
                                            r,
                                            Rounding::same(4.0),
                                            UiStroke::new(2.2_f32, Color32::from_rgb(26, 102, 76)),
                                        );
                                    }
                                    if resp.clicked() {
                                        self.selected_page = *p_idx;
                                    }
                                    let page_label = if doc_is_pdf_annot {
                                        *pdf_page_number
                                    } else {
                                        *p_idx + 1
                                    };
                                    if ui
                                        .checkbox(&mut is_checked, format!("Pg {page_label}"))
                                        .changed()
                                    {
                                        if is_checked {
                                            self.selected_export_pages.insert(*p_idx);
                                        } else {
                                            self.selected_export_pages.remove(p_idx);
                                        }
                                    }
                                });
                            }
                        });
                    });

                ui.add_space(12.0);
                ui.collapsing("Format & KDF/Ion Diagnostics", |ui| {
                    ui.label(RichText::new(format!("Source: {source_path}")).size(11.5));
                    ui.label(
                        RichText::new(format!(
                            "SQLite tables: {}",
                            if diag.sqlite_tables.is_empty() {
                                "Ion stream".to_string()
                            } else {
                                diag.sqlite_tables.join(", ")
                            }
                        ))
                        .size(11.5),
                    );
                    ui.label(
                        RichText::new(format!(
                            "KDF fragments: {} (custom symbols: {})",
                            diag.fragment_count, diag.custom_symbols_count
                        ))
                        .size(11.5),
                    );
                    if !diag.fragment_types.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "Fragment types: {}",
                                diag.fragment_types.join(", ")
                            ))
                            .size(11.0)
                            .color(Color32::from_rgb(100, 104, 112)),
                        );
                    }
                    let _ = &mut self.show_diagnostics;
                });
            });

        // Central canvas: High-resolution Vector Kindle Scribe Page Preview
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(232, 230, 224))
                    .inner_margin(egui::Margin::symmetric(18.0, 12.0)),
            )
            .show(ctx, |ui| {
                let Some(page) = self
                    .notebooks
                    .get(self.selected_notebook)
                    .and_then(|doc| doc.pages.get(self.selected_page))
                    .cloned()
                else {
                    return;
                };
                let (doc_tpl, doc_is_pdf_annot, doc_attached_pdf_path) = {
                    let doc = &self.notebooks[self.selected_notebook];
                    (
                        doc.template,
                        doc.is_pdf_annotation,
                        doc.attached_pdf_path.clone(),
                    )
                };
                let total_pdf_pages = if doc_is_pdf_annot {
                    doc_attached_pdf_path
                        .as_deref()
                        .and_then(|p| self.cached_pdf_page_count(p))
                } else {
                    None
                };
                let page_count = visible_page_indices.len();
                if page_count == 0 {
                    return;
                }
                let current_display_index = visible_page_indices
                    .iter()
                    .position(|&page_idx| page_idx == self.selected_page)
                    .unwrap_or(0);

                let mut updated_pdf_page: Option<usize> = None;

                // Toolbar above page preview: Pagination + PDF Page Target + Zoom controls
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(current_display_index > 0, egui::Button::new("◀ Prev Page"))
                        .clicked()
                    {
                        self.selected_page = visible_page_indices[current_display_index - 1];
                    }
                    ui.label(
                        RichText::new(format!(
                            "Page {} of {}",
                            current_display_index + 1,
                            page_count
                        ))
                        .size(13.5)
                        .strong(),
                    );
                    if ui
                        .add_enabled(
                            current_display_index + 1 < page_count,
                            egui::Button::new("Next Page ▶"),
                        )
                        .clicked()
                    {
                        self.selected_page = visible_page_indices[current_display_index + 1];
                    }

                    if doc_is_pdf_annot {
                        ui.separator();
                        let mut target_pdf_page = page.page_number.max(1);
                        let max_pdf_page = total_pdf_pages.unwrap_or(9999).max(1);
                        ui.label(RichText::new("PDF Page:").size(13.0).strong());
                        if ui
                            .add_enabled(target_pdf_page > 1, egui::Button::new("◀"))
                            .on_hover_text("Move this annotation layer to the previous PDF page")
                            .clicked()
                        {
                            updated_pdf_page = Some(target_pdf_page - 1);
                        }
                        if ui
                            .add(
                                egui::DragValue::new(&mut target_pdf_page)
                                    .range(1..=max_pdf_page)
                                    .speed(0.2),
                            )
                            .on_hover_text("Assign which PDF page receives these annotations")
                            .changed()
                        {
                            updated_pdf_page = Some(target_pdf_page.clamp(1, max_pdf_page));
                        }
                        if let Some(total) = total_pdf_pages {
                            ui.label(RichText::new(format!("of {total}")).size(12.5));
                        }
                        if ui
                            .add_enabled(
                                total_pdf_pages.map_or(true, |total| target_pdf_page < total),
                                egui::Button::new("▶"),
                            )
                            .on_hover_text("Move this annotation layer to the next PDF page")
                            .clicked()
                        {
                            updated_pdf_page = Some((target_pdf_page + 1).min(max_pdf_page));
                        }
                    }

                    ui.separator();

                    if ui.button("−").clicked() {
                        self.zoom = (self.zoom - 0.15).clamp(0.45, 2.75);
                    }
                    ui.label(RichText::new(format!("{:.0}%", self.zoom * 100.0)).size(13.0));
                    if ui.button("+").clicked() {
                        self.zoom = (self.zoom + 0.15).clamp(0.45, 2.75);
                    }
                    if ui.button("Fit Height").clicked() {
                        self.zoom = 1.0;
                    }
                });

                if let Some(new_pdf_page) = updated_pdf_page {
                    if let Some(nb_doc) = self.notebooks.get_mut(self.selected_notebook) {
                        if let Some(nb_page) = nb_doc.pages.get_mut(self.selected_page) {
                            nb_page.page_number = new_pdf_page.max(1);
                        }
                    }
                }

                ui.add_space(8.0);

                let Some(page) = self
                    .notebooks
                    .get(self.selected_notebook)
                    .and_then(|doc| doc.pages.get(self.selected_page))
                    .cloned()
                else {
                    return;
                };
                let tpl_override = self.template_override;
                let show_tpl = self.include_template_in_pdf;
                let tpl_opacity = if show_tpl { self.template_opacity } else { 0.0 };

                let (central_pdf_tex, central_pdf_size, central_pdf_loading) = if doc_is_pdf_annot
                {
                    if let Some(ref pdf_path) = doc_attached_pdf_path {
                        self.ensure_pdf_bg_texture_with_size(
                            ctx,
                            pdf_path,
                            page.page_number.max(1),
                            1200,
                        )
                    } else {
                        (None, None, false)
                    }
                } else {
                    (None, None, false)
                };

                egui::ScrollArea::both()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let avail = ui.available_size();
                        let aspect = match central_pdf_size {
                            Some([w, h]) if w > 0 && h > 0 => (w as f32 / h as f32).clamp(0.4, 2.0),
                            _ => (page.width / page.height).clamp(0.5, 1.5),
                        };
                        let base_h = (avail.y - 24.0).max(420.0);
                        let target_h = base_h * self.zoom;
                        let target_w = target_h * aspect;

                        ui.vertical_centered(|ui| {
                            let (sheet_rect, _) = ui.allocate_exact_size(
                                Vec2::new(target_w, target_h),
                                Sense::hover(),
                            );
                            // Soft page shadow
                            let shadow_rect = sheet_rect.translate(Vec2::new(4.0, 6.0));
                            ui.painter().rect_filled(
                                shadow_rect,
                                Rounding::same(4.0),
                                Color32::from_rgba_unmultiplied(0, 0, 0, 28),
                            );
                            if central_pdf_loading {
                                let time = ui.input(|i| i.time);
                                draw_loading_reading_line_animation(ui.painter(), sheet_rect, time);
                                ui.ctx().request_repaint();
                            } else {
                                paint_notebook_sheet_with_bg(
                                    ui.painter(),
                                    sheet_rect,
                                    &page,
                                    doc_tpl,
                                    tpl_override,
                                    show_tpl && central_pdf_tex.is_none(),
                                    tpl_opacity,
                                    !self.exclude_markers_in_pdf,
                                    central_pdf_tex,
                                );
                            }
                        });
                    });
            });
    }

    fn render_save_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.save_modal.clone() else {
            return;
        };
        let mut close_modal = false;
        let mut confirm_save = false;

        egui::Window::new("Save Exported PDF As")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(500.0, 165.0))
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Choose destination path for the exported .pdf file:")
                        .size(13.5),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut modal.dest_path_input)
                            .desired_width(370.0),
                    );
                    if ui.button("Browse…").clicked() {
                        let p = PathBuf::from(&modal.dest_path_input);
                        let fname = p
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Notebook.pdf");
                        if let Some(chosen) = prompt_save_pdf_dialog(fname, p.parent()) {
                            modal.dest_path_input = chosen.display().to_string();
                        }
                    }
                });
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Save PDF")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(26, 102, 76))
                            .min_size(Vec2::new(110.0, 32.0)),
                        )
                        .clicked()
                    {
                        confirm_save = true;
                    }
                    if ui
                        .add(egui::Button::new("Cancel").min_size(Vec2::new(90.0, 32.0)))
                        .clicked()
                    {
                        close_modal = true;
                    }
                });
            });

        if confirm_save {
            if let Some(doc) = self.notebooks.get(modal.notebook_idx).cloned() {
                let target = PathBuf::from(modal.dest_path_input.trim());
                self.perform_pdf_export_pages(&doc, target, modal.page_indices.as_deref());
            }
            self.save_modal = None;
        } else if close_modal {
            self.save_modal = None;
        } else {
            self.save_modal = Some(modal);
        }
    }

    fn render_open_file_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.open_file_modal.clone() else {
            return;
        };
        let mut close_modal = false;
        let mut confirm_open = false;

        egui::Window::new("Upload Standalone .nbk File")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(500.0, 165.0))
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Enter or browse to a Kindle Scribe 'nbk' / '.nbk' file:")
                        .size(13.5),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut modal.file_path_input)
                            .desired_width(370.0),
                    );
                    if ui.button("Browse…").clicked() {
                        if let Some(chosen) = prompt_open_nbk_file() {
                            modal.file_path_input = chosen.display().to_string();
                        }
                    }
                });
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Open Notebook")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(26, 102, 76))
                            .min_size(Vec2::new(125.0, 32.0)),
                        )
                        .clicked()
                    {
                        confirm_open = true;
                    }
                    if ui
                        .add(egui::Button::new("Cancel").min_size(Vec2::new(90.0, 32.0)))
                        .clicked()
                    {
                        close_modal = true;
                    }
                });
            });

        if confirm_open {
            let target = PathBuf::from(modal.file_path_input.trim());
            self.open_file_modal = None;
            self.open_standalone_nbk_path(target);
        } else if close_modal {
            self.open_file_modal = None;
        } else {
            self.open_file_modal = Some(modal);
        }
    }

    fn render_bulk_export_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.bulk_export_modal.clone() else {
            return;
        };
        let mut close_modal = false;
        let mut confirm_export = false;
        let count = modal.notebook_indices.len();

        egui::Window::new(format!("Bulk Export {count} Notebooks to PDF"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(500.0, 165.0))
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!(
                        "Choose destination folder for {count} exported .pdf files:"
                    ))
                    .size(13.5),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut modal.dest_folder_input)
                            .desired_width(370.0),
                    );
                    if ui.button("Browse…").clicked() {
                        let p = PathBuf::from(&modal.dest_folder_input);
                        if let Some(chosen) = prompt_export_folder_dialog(Some(&p)) {
                            modal.dest_folder_input = chosen.display().to_string();
                        }
                    }
                });
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Export All")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(26, 102, 76))
                            .min_size(Vec2::new(115.0, 32.0)),
                        )
                        .clicked()
                    {
                        confirm_export = true;
                    }
                    if ui
                        .add(egui::Button::new("Cancel").min_size(Vec2::new(90.0, 32.0)))
                        .clicked()
                    {
                        close_modal = true;
                    }
                });
            });

        if confirm_export {
            let folder = PathBuf::from(modal.dest_folder_input.trim());
            let indices = modal.notebook_indices.clone();
            self.bulk_export_modal = None;
            self.perform_bulk_pdf_export(&indices, folder);
        } else if close_modal {
            self.bulk_export_modal = None;
        } else {
            self.bulk_export_modal = Some(modal);
        }
    }

    fn render_delete_confirm_modal(&mut self, ctx: &egui::Context) {
        let Some(modal) = self.delete_modal.clone() else {
            return;
        };
        let mut close_modal = false;
        let mut confirm_delete = false;
        let count = modal.notebook_indices.len();

        let titles: Vec<String> = modal
            .notebook_indices
            .iter()
            .filter_map(|&idx| self.notebooks.get(idx).map(|n| n.title.clone()))
            .collect();

        egui::Window::new("Confirm Delete Notebooks")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(470.0, 235.0))
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(Color32::from_rgb(253, 236, 236))
                    .stroke(UiStroke::new(1.0_f32, Color32::from_rgb(218, 128, 128)))
                    .rounding(Rounding::same(6.0))
                    .inner_margin(egui::Margin::symmetric(12.0, 10.0))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!(
                                "⚠ Delete {count} selected notebook(s)?"
                            ))
                            .size(15.0)
                            .strong()
                            .color(Color32::from_rgb(156, 26, 26)),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("This action cannot be undone!")
                                .size(13.8)
                                .strong()
                                .color(Color32::from_rgb(142, 22, 22)),
                        );
                    });

                ui.add_space(10.0);
                ui.label(
                    RichText::new("The following notebook(s) will be permanently deleted:")
                        .size(12.8)
                        .color(Color32::from_rgb(70, 74, 82)),
                );
                ui.add_space(4.0);
                for title in titles.iter().take(5) {
                    ui.label(
                        RichText::new(format!("• {}", truncate_label(title, 52)))
                            .size(12.5)
                            .color(Color32::from_rgb(35, 38, 42)),
                    );
                }
                if titles.len() > 5 {
                    ui.label(
                        RichText::new(format!("• … and {} more", titles.len() - 5))
                            .size(12.3)
                            .italics()
                            .color(Color32::from_rgb(95, 100, 108)),
                    );
                }

                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(format!("Delete ({count})"))
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(178, 42, 42))
                            .min_size(Vec2::new(125.0, 32.0)),
                        )
                        .clicked()
                    {
                        confirm_delete = true;
                    }
                    if ui
                        .add(egui::Button::new("Cancel").min_size(Vec2::new(95.0, 32.0)))
                        .clicked()
                    {
                        close_modal = true;
                    }
                });
            });

        if confirm_delete {
            let indices = modal.notebook_indices.clone();
            self.delete_modal = None;
            self.perform_delete_notebooks(&indices);
        } else if close_modal {
            self.delete_modal = None;
        }
    }

    fn render_rename_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.rename_modal.clone() else {
            return;
        };
        let Some(doc) = self.notebooks.get(modal.notebook_idx).cloned() else {
            self.rename_modal = None;
            return;
        };

        let mut close_modal = false;
        let mut save_name = false;

        egui::Window::new("Rename Notebook")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(450.0, 210.0))
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Enter a display name for this Kindle Scribe notebook:")
                        .size(13.5)
                        .strong(),
                );
                ui.add_space(6.0);
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut modal.name_input)
                        .desired_width(420.0)
                        .hint_text("e.g. VerwanteSnelheden"),
                );
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    save_name = true;
                }
                ui.add_space(6.0);
                if let Some(ref bid) = doc.book_id {
                    ui.label(
                        RichText::new(format!(
                            "Saved permanently for Book ID {bid} (Amazon stores user titles in device cc.db rather than inside .nbk)."
                        ))
                        .size(11.3)
                        .color(Color32::from_rgb(100, 104, 112)),
                    );
                }
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Save Name").strong().color(Color32::WHITE))
                                .fill(Color32::from_rgb(26, 102, 76))
                                .min_size(Vec2::new(105.0, 30.0)),
                        )
                        .clicked()
                    {
                        save_name = true;
                    }
                    if ui
                        .add(egui::Button::new("Cancel").min_size(Vec2::new(90.0, 30.0)))
                        .clicked()
                    {
                        close_modal = true;
                    }
                });
            });

        if save_name {
            let trimmed = modal.name_input.trim().to_string();
            if !trimmed.is_empty() {
                if let Err(err) = save_notebook_name(&doc, &trimmed) {
                    self.export_toast = Some((format!("Could not save notebook name: {err}"), false));
                } else {
                    self.export_toast = Some((format!("Renamed notebook to '{trimmed}'"), true));
                }
                if let Some(nb) = self.notebooks.get_mut(modal.notebook_idx) {
                    nb.title = trimmed;
                }
            }
            self.rename_modal = None;
        } else if close_modal {
            self.rename_modal = None;
        } else {
            self.rename_modal = Some(modal);
        }
    }

    fn persist_settings(&self) {
        let s = AppSettings {
            default_export_dir: self.default_export_dir.trim().to_string(),
            default_export_opacity: self.default_export_opacity.clamp(0.0, 1.0),
            export_with_marker: !self.exclude_markers_in_pdf,
        };
        s.save();
    }

    fn render_settings_modal(&mut self, ctx: &egui::Context) {
        if !self.show_settings_modal {
            return;
        }
        let mut open = self.show_settings_modal;
        let mut close_clicked = false;
        let mut changed = false;

        egui::Window::new(format!("{MI_SETTINGS} Settings"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(500.0, 340.0))
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Export Settings")
                        .size(15.0)
                        .strong()
                        .color(Color32::from_rgb(28, 32, 36)),
                );
                ui.add_space(6.0);

                // 1. Default Export Directory
                ui.label(
                    RichText::new("1. Default Export directory")
                        .size(13.0)
                        .strong()
                        .color(Color32::from_rgb(48, 52, 58)),
                );
                ui.label(
                    RichText::new("Leave empty to ask every time where to export.")
                        .size(11.5)
                        .color(Color32::from_rgb(104, 108, 116)),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let dir_edit = ui.add(
                        egui::TextEdit::singleline(&mut self.default_export_dir)
                            .desired_width(310.0)
                            .hint_text("Ask every time (empty)"),
                    );
                    if dir_edit.changed() {
                        changed = true;
                        if !self.default_export_dir.trim().is_empty() {
                            self.last_export_dir =
                                Some(expand_user_path(self.default_export_dir.trim()));
                        }
                    }
                    if ui
                        .add(egui::Button::new("Browse…").min_size(Vec2::new(76.0, 26.0)))
                        .clicked()
                    {
                        let start_dir = if self.default_export_dir.trim().is_empty() {
                            self.last_export_dir.as_deref()
                        } else {
                            None
                        };
                        if let Some(chosen) = prompt_export_folder_dialog(start_dir) {
                            self.default_export_dir = chosen.display().to_string();
                            self.last_export_dir = Some(chosen);
                            changed = true;
                        }
                    }
                    if ui
                        .add_enabled(
                            !self.default_export_dir.is_empty(),
                            egui::Button::new("Clear").min_size(Vec2::new(58.0, 26.0)),
                        )
                        .clicked()
                    {
                        self.default_export_dir.clear();
                        changed = true;
                    }
                });

                ui.add_space(12.0);

                // 2. Default Export Opacity (Slider with percentage)
                ui.label(
                    RichText::new("2. Default export opacity")
                        .size(13.0)
                        .strong()
                        .color(Color32::from_rgb(48, 52, 58)),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let slider = ui.add(
                        egui::Slider::new(&mut self.default_export_opacity, 0.0..=1.0)
                            .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                    );
                    if slider.changed() {
                        self.template_opacity = self.default_export_opacity;
                        changed = true;
                    }
                    ui.label(
                        RichText::new(format!("{:.0}%", self.default_export_opacity * 100.0))
                            .size(12.8)
                            .strong()
                            .color(Color32::from_rgb(26, 102, 76)),
                    );
                });

                ui.add_space(12.0);

                // 3. Export with marker (round boolean toggle)
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("3. Export with marker")
                                .size(13.0)
                                .strong()
                                .color(Color32::from_rgb(48, 52, 58)),
                        );
                        ui.label(
                            RichText::new(
                                "Include grey highlighter / marker indications when exporting to PDF.",
                            )
                            .size(11.5)
                            .color(Color32::from_rgb(104, 108, 116)),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mut with_marker = !self.exclude_markers_in_pdf;
                        if draw_round_toggle_switch(ui, &mut with_marker).changed() {
                            self.exclude_markers_in_pdf = !with_marker;
                            changed = true;
                        }
                    });
                });

                ui.add_space(14.0);
                ui.separator();
                ui.add_space(10.0);

                // About Section
                ui.label(
                    RichText::new("About")
                        .size(15.0)
                        .strong()
                        .color(Color32::from_rgb(28, 32, 36)),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Kindle Scribe Notebook Studio")
                            .size(13.2)
                            .strong()
                            .color(Color32::from_rgb(35, 38, 42)),
                    );
                    ui.add_space(6.0);
                    egui::Frame::none()
                        .fill(Color32::from_rgb(216, 243, 226))
                        .rounding(Rounding::same(10.0))
                        .inner_margin(egui::Margin::symmetric(8.0, 2.0))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                                    .size(11.8)
                                    .strong()
                                    .color(Color32::from_rgb(21, 94, 52)),
                            );
                        });
                });
                ui.add_space(2.0);
                ui.label(
                    RichText::new(env!("CARGO_PKG_DESCRIPTION"))
                        .size(11.8)
                        .color(Color32::from_rgb(95, 100, 108)),
                );
                ui.label(
                    RichText::new("Pure-Rust KDF + Binary Ion 1.0 engine • Vector PDF 1.7 exporter")
                        .size(11.3)
                        .color(Color32::from_rgb(115, 120, 128)),
                );

                ui.add_space(14.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Done").strong().color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(26, 102, 76))
                            .min_size(Vec2::new(88.0, 30.0)),
                        )
                        .clicked()
                    {
                        close_clicked = true;
                    }
                });
            });

        if changed {
            self.persist_settings();
            debug_log!(
                "SETTINGS",
                "Saved settings: dir='{}', opacity={:.0}%, export_with_marker={}",
                self.default_export_dir,
                self.default_export_opacity * 100.0,
                !self.exclude_markers_in_pdf
            );
        }
        self.show_settings_modal = open && !close_clicked;
    }
}

fn notebook_matches_pdf_index(
    nb: &NotebookDocument,
    unloaded_stub: Option<&DiscoveredStub>,
    pdf_index: Option<&PdfAttachmentIndex>,
) -> bool {
    if nb.attached_pdf_path.is_some()
        || nb.attached_pdf_name.is_some()
        || nb.attached_pdf_remote_uri.is_some()
    {
        return true;
    }
    let Some(idx) = pdf_index else {
        return false;
    };
    if let Some(ref pid) = nb.pdoc_id {
        if idx.by_pdoc_id.contains_key(&pid.to_ascii_lowercase()) {
            return true;
        }
    }
    if let Some(ref bid) = nb.book_id {
        if idx.by_pdoc_id.contains_key(&bid.to_ascii_lowercase()) {
            return true;
        }
    }
    if let Some(stub) = unloaded_stub {
        if let Some(ref pid) = stub.pdoc_id {
            if idx.by_pdoc_id.contains_key(&pid.to_ascii_lowercase()) {
                return true;
            }
        }
    }
    false
}

fn expand_user_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(trimmed)
}

fn unique_pdf_dest_path(folder: &Path, suggested_filename: &str) -> PathBuf {
    let stem = suggested_filename
        .strip_suffix(".pdf")
        .or_else(|| suggested_filename.strip_suffix(".PDF"))
        .unwrap_or(suggested_filename);
    let mut candidate = folder.join(format!("{stem}.pdf"));
    let mut n = 2usize;
    while candidate.exists() {
        candidate = folder.join(format!("{stem} ({n}).pdf"));
        n += 1;
    }
    candidate
}

fn draw_round_toggle_switch(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let desired_size = Vec2::new(44.0, 24.0);
    let (rect, mut response) = ui.allocate_exact_size(desired_size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);

    if ui.is_rect_visible(rect) {
        let how_on = ui.ctx().animate_bool(response.id, *on);
        let track_bg = Color32::from_rgb(
            (184.0 + (26.0 - 184.0) * how_on).round() as u8,
            (180.0 + (102.0 - 180.0) * how_on).round() as u8,
            (172.0 + (76.0 - 172.0) * how_on).round() as u8,
        );
        let radius = rect.height() * 0.5;
        ui.painter().rect_filled(rect, Rounding::same(radius), track_bg);
        if response.hovered() {
            ui.painter().rect_stroke(
                rect,
                Rounding::same(radius),
                UiStroke::new(1.2_f32, Color32::from_rgb(26, 102, 76)),
            );
        }
        let knob_x = egui::lerp(
            (rect.min.x + radius)..=(rect.max.x - radius),
            how_on,
        );
        ui.painter().circle_filled(
            Pos2::new(knob_x, rect.center().y),
            radius - 3.0,
            Color32::WHITE,
        );
    }

    response
}

fn delete_notebook_from_storage(doc: &NotebookDocument) -> Result<(), String> {
    let mut remote_err: Option<String> = None;

    if is_mtp_uri(&doc.source_display_path) {
        let uri = doc.source_display_path.trim();
        let mut deleted_remote = false;

        #[cfg(windows)]
        {
            match crate::mtp_windows::delete_windows_wpd_uri(uri) {
                Ok(()) => deleted_remote = true,
                Err(e) => {
                    if doc.local_nbk_path.is_none() {
                        remote_err = Some(e);
                    }
                }
            }
        }

        #[cfg(target_os = "macos")]
        {
            match crate::mtp_macos::delete_macos_mtp_uri(uri) {
                Ok(()) => deleted_remote = true,
                Err(e) => {
                    if doc.local_nbk_path.is_none() {
                        remote_err = Some(e);
                    }
                }
            }
        }

        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let target_uri = if uri.ends_with("/nbk") {
                uri.trim_end_matches("/nbk").to_string()
            } else {
                uri.to_string()
            };
            for bin in ["kioclient6", "kioclient", "kioclient5"] {
                if let Ok(out) = Command::new(bin).args(["rm", &target_uri]).output() {
                    if out.status.success() {
                        deleted_remote = true;
                        break;
                    }
                }
            }
            if !deleted_remote {
                if let Ok(out) = Command::new("gio").args(["remove", &target_uri]).output() {
                    if out.status.success() {
                        deleted_remote = true;
                    }
                }
            }
        }

        if !deleted_remote && doc.local_nbk_path.is_none() && remote_err.is_none() {
            remote_err = Some("MTP delete command failed".to_string());
        }
    }

    if let Some(ref local_path) = doc.local_nbk_path {
        if local_path.exists() {
            let is_nbk_dir_entry = local_path
                .file_name()
                .and_then(|s| s.to_str())
                .map(|n| n.eq_ignore_ascii_case("nbk"))
                .unwrap_or(false)
                && local_path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .map(|p| p.contains("!!PDOC!!") || is_inside_notebooks_dir(local_path))
                    .unwrap_or(false);

            if is_nbk_dir_entry {
                if let Some(parent_dir) = local_path.parent() {
                    fs::remove_dir_all(parent_dir)
                        .map_err(|e| format!("failed to remove {}: {e}", parent_dir.display()))?;
                }
            } else {
                fs::remove_file(local_path)
                    .map_err(|e| format!("failed to remove {}: {e}", local_path.display()))?;
            }
        }
    }

    if let Some(err) = remote_err {
        return Err(err);
    }
    Ok(())
}

fn is_inside_notebooks_dir(path: &Path) -> bool {
    path.parent()
        .and_then(|p| p.parent())
        .and_then(|gp| gp.file_name())
        .and_then(|s| s.to_str())
        .map(|name| name == ".notebooks")
        .unwrap_or(false)
}

/// Renders a clean minimal E-Ink loading placeholder sheet (without drawing any paper
/// template lines until the note actually finishes rendering).
fn draw_loading_reading_line_animation(painter: &egui::Painter, rect: Rect, time: f64) {
    painter.rect_filled(rect, Rounding::same(4.0), Color32::from_rgb(246, 244, 239));
    painter.rect_stroke(
        rect,
        Rounding::same(4.0),
        UiStroke::new(1.0_f32, Color32::from_rgb(218, 214, 205)),
    );

    let clip_painter = painter.with_clip_rect(rect);

    // Subtle horizontal shimmer beam moving smoothly across the clean sheet
    let h_cycle = 1.4;
    let h_phase = ((time % h_cycle) / h_cycle) as f32;
    let bar_w = rect.width() * 0.42;
    let bar_x = rect.min.x - bar_w + (rect.width() + bar_w * 2.0) * h_phase;
    let bar_left = bar_x.clamp(rect.min.x + 10.0, rect.max.x - 10.0);
    let bar_right = (bar_x + bar_w).clamp(rect.min.x + 10.0, rect.max.x - 10.0);
    let mid_y = rect.center().y;

    if bar_right > bar_left {
        let beam_rect = Rect::from_min_max(
            Pos2::new(bar_left, mid_y - 3.0),
            Pos2::new(bar_right, mid_y + 3.0),
        );
        clip_painter.rect_filled(
            beam_rect,
            Rounding::same(3.0),
            Color32::from_rgba_unmultiplied(26, 102, 76, 55),
        );
    }

    if rect.width() > 90.0 {
        clip_painter.text(
            Pos2::new(rect.center().x, mid_y + 16.0),
            egui::Align2::CENTER_CENTER,
            "Rendering…",
            FontId::proportional(11.0),
            Color32::from_rgb(138, 142, 148),
        );
    }
}

fn draw_skeleton_notebook_card(ui: &mut egui::Ui, card_w: f32, idx: usize) {
    let card_fill = Color32::from_rgb(255, 254, 251);
    let border_col = Color32::from_rgb(222, 218, 208);

    egui::Frame::none()
        .fill(card_fill)
        .stroke(UiStroke::new(1.0_f32, border_col))
        .rounding(Rounding::same(10.0))
        .inner_margin(egui::Margin::symmetric(14.0, 14.0))
        .show(ui, |ui| {
            ui.set_width(card_w - 28.0);
            ui.vertical(|ui| {
                let preview_w = card_w - 28.0;
                let preview_h = preview_w * 1.32;
                let (sheet_rect, _) =
                    ui.allocate_exact_size(Vec2::new(preview_w, preview_h), Sense::hover());

                let shadow_rect = sheet_rect.translate(Vec2::new(2.5, 3.5));
                ui.painter().rect_filled(
                    shadow_rect,
                    Rounding::same(4.0),
                    Color32::from_rgba_unmultiplied(0, 0, 0, 18),
                );

                let time = ui.input(|i| i.time);
                draw_loading_reading_line_animation(ui.painter(), sheet_rect, time);
                ui.ctx().request_repaint();

                ui.add_space(10.0);
                ui.label(
                    RichText::new(format!("Reading Notebook #{}…", idx + 1))
                        .size(14.2)
                        .strong()
                        .color(Color32::from_rgb(85, 88, 95)),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new("Scanning MTP payload & KFX fragments…")
                        .size(11.4)
                        .color(Color32::from_rgb(130, 134, 142)),
                );
                ui.add_space(10.0);
            });
        });
}

/// Renders a square-cornered two-position slider under "Select All" switching between
/// "Standalone Notes" and "Annotation on PDF's".
fn draw_category_square_slider(
    ui: &mut egui::Ui,
    filter: &mut NoteCategoryFilter,
    standalone_count: usize,
    pdf_annot_count: usize,
) {
    let total_w = 356.0f32;
    let total_h = 34.0f32;
    let half_w = total_w * 0.5;
    let (track_rect, _) = ui.allocate_exact_size(Vec2::new(total_w, total_h), Sense::hover());

    let left_rect = Rect::from_min_size(track_rect.min, Vec2::new(half_w, total_h));
    let right_rect = Rect::from_min_size(
        Pos2::new(track_rect.min.x + half_w, track_rect.min.y),
        Vec2::new(half_w, total_h),
    );

    let left_resp = ui
        .interact(
            left_rect,
            ui.make_persistent_id("cat_slider_standalone"),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(format!("Show Standalone Notes ({standalone_count})"));
    let right_resp = ui
        .interact(
            right_rect,
            ui.make_persistent_id("cat_slider_pdf_annot"),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(format!(
            "Show Annotation on PDF's ({pdf_annot_count})"
        ));

    if left_resp.clicked() {
        *filter = NoteCategoryFilter::StandaloneNotes;
    } else if right_resp.clicked() {
        *filter = NoteCategoryFilter::PdfAnnotations;
    }

    let is_pdf = *filter == NoteCategoryFilter::PdfAnnotations;
    let slide_t = ui
        .ctx()
        .animate_bool(ui.make_persistent_id("cat_slider_anim"), is_pdf);

    // Square outer track
    ui.painter().rect_filled(
        track_rect,
        Rounding::same(4.0),
        Color32::from_rgb(232, 229, 221),
    );
    ui.painter().rect_stroke(
        track_rect,
        Rounding::same(4.0),
        UiStroke::new(1.0_f32, Color32::from_rgb(200, 195, 184)),
    );

    // Subtle hover highlight on inactive half
    if !is_pdf && right_resp.hovered() {
        ui.painter().rect_filled(
            right_rect.shrink(2.0),
            Rounding::same(3.0),
            Color32::from_rgba_unmultiplied(26, 102, 76, 18),
        );
    } else if is_pdf && left_resp.hovered() {
        ui.painter().rect_filled(
            left_rect.shrink(2.0),
            Rounding::same(3.0),
            Color32::from_rgba_unmultiplied(26, 102, 76, 18),
        );
    }

    // Animated square active slider thumb
    let pad = 2.0f32;
    let thumb_w = half_w - pad;
    let thumb_x = track_rect.min.x + pad + slide_t * (half_w - pad);
    let thumb_rect = Rect::from_min_size(
        Pos2::new(thumb_x, track_rect.min.y + pad),
        Vec2::new(thumb_w, total_h - pad * 2.0),
    );
    ui.painter().rect_filled(
        thumb_rect,
        Rounding::same(3.0),
        Color32::from_rgb(26, 102, 76),
    );

    let active_text_col = Color32::WHITE;
    let inactive_text_col = Color32::from_rgb(52, 56, 62);

    ui.painter().text(
        left_rect.center(),
        egui::Align2::CENTER_CENTER,
        "Standalone Notes",
        FontId::proportional(12.8),
        if !is_pdf {
            active_text_col
        } else {
            inactive_text_col
        },
    );
    ui.painter().text(
        right_rect.center(),
        egui::Align2::CENTER_CENTER,
        "Annotation on PDF's",
        FontId::proportional(12.8),
        if is_pdf {
            active_text_col
        } else {
            inactive_text_col
        },
    );
}

/// Draws a Kindle Scribe visual notebook card on the greeting shelf, returning [`CardAction`].
#[allow(clippy::too_many_arguments)]
fn draw_notebook_greeting_card(
    ui: &mut egui::Ui,
    nb: &NotebookDocument,
    is_selected: bool,
    is_multi_selected: bool,
    ctrl_held: bool,
    card_w: f32,
    card_h: f32,
    template_override: Option<PaperTemplate>,
    template_opacity: f32,
    thumbnail_ready: bool,
    pdf_bg_tex: Option<egui::TextureId>,
) -> CardAction {
    let mut act = CardAction::default();

    let border_col = if is_multi_selected || is_selected {
        Color32::from_rgb(26, 102, 76)
    } else {
        Color32::from_rgb(218, 214, 205)
    };
    let card_fill = if is_multi_selected {
        Color32::from_rgb(241, 249, 244)
    } else {
        Color32::from_rgb(255, 254, 251)
    };

    let card_resp = egui::Frame::none()
        .fill(card_fill)
        .stroke(UiStroke::new(
            if is_multi_selected {
                2.4_f32
            } else if is_selected {
                1.8_f32
            } else {
                1.0_f32
            },
            border_col,
        ))
        .rounding(Rounding::same(10.0))
        .inner_margin(egui::Margin::symmetric(14.0, 14.0))
        .show(ui, |ui| {
            let inner_w = card_w - 28.0;
            let inner_h = card_h - 28.0;
            ui.set_width(inner_w);
            ui.set_min_height(inner_h);
            ui.set_max_height(inner_h);
            ui.vertical(|ui| {
                // Visual Paper-Template Sheet Preview (3:4 Kindle Scribe aspect ratio)
                let preview_w = inner_w;
                let preview_h = preview_w * 1.32;
                let (sheet_rect, sheet_resp) =
                    ui.allocate_exact_size(Vec2::new(preview_w, preview_h), Sense::click());
                let pointer_over_sheet = ui
                    .ctx()
                    .input(|input| input.pointer.hover_pos())
                    .map(|pos| sheet_rect.contains(pos))
                    .unwrap_or(false);
                let thumb_hovered = sheet_resp.hovered() || pointer_over_sheet;
                let hover_t = ui.ctx().animate_bool(sheet_resp.id, thumb_hovered);
                let _ = sheet_resp.clone().on_hover_cursor(egui::CursorIcon::PointingHand);

                let visual_rect = sheet_rect
                    .expand(3.0 * hover_t)
                    .translate(Vec2::new(0.0, -2.0 * hover_t));

                // Subtle drop shadow under paper miniature (deepens smoothly on hover)
                let shadow_alpha = (20.0 + 30.0 * hover_t) as u8;
                ui.painter().rect_filled(
                    visual_rect.translate(Vec2::new(2.5 + 2.5 * hover_t, 3.5 + 4.5 * hover_t)),
                    Rounding::same(4.0),
                    Color32::from_rgba_unmultiplied(0, 0, 0, shadow_alpha),
                );

                if thumbnail_ready {
                    if let Some(first_page) = nb.pages.first() {
                        paint_notebook_sheet_with_bg(
                            ui.painter(),
                            visual_rect,
                            first_page,
                            nb.template,
                            template_override,
                            template_opacity > 0.005 && pdf_bg_tex.is_none(),
                            template_opacity,
                            true,
                            pdf_bg_tex,
                        );
                    } else {
                        // Show the notebook's paper template even if it has 0 pages yet
                        let blank_page = NotebookPage::empty_with_template(1, nb.template);
                        paint_notebook_sheet_with_bg(
                            ui.painter(),
                            visual_rect,
                            &blank_page,
                            nb.template,
                            template_override,
                            template_opacity > 0.005 && pdf_bg_tex.is_none(),
                            template_opacity,
                            true,
                            pdf_bg_tex,
                        );
                    }
                } else {
                    let time = ui.input(|i| i.time);
                    draw_loading_reading_line_animation(ui.painter(), visual_rect, time);
                    ui.ctx().request_repaint();
                }

                if is_multi_selected {
                    ui.painter().rect_filled(
                        visual_rect,
                        Rounding::same(4.0),
                        Color32::from_rgba_unmultiplied(26, 102, 76, 20),
                    );
                    ui.painter().rect_stroke(
                        visual_rect,
                        Rounding::same(4.0),
                        UiStroke::new(2.2_f32, Color32::from_rgb(26, 102, 76)),
                    );
                } else if hover_t > 0.01 {
                    let wash_alpha = (18.0 * hover_t) as u8;
                    ui.painter().rect_filled(
                        visual_rect,
                        Rounding::same(4.0),
                        Color32::from_rgba_unmultiplied(26, 102, 76, wash_alpha),
                    );
                    let stroke_alpha = (255.0 * hover_t) as u8;
                    ui.painter().rect_stroke(
                        visual_rect,
                        Rounding::same(4.0),
                        UiStroke::new(
                            2.2_f32,
                            Color32::from_rgba_unmultiplied(26, 102, 76, stroke_alpha),
                        ),
                    );
                }

                // Little multi-select square checkbox in the top-left of the template preview
                let check_rect = Rect::from_min_size(
                    Pos2::new(visual_rect.min.x + 8.0, visual_rect.min.y + 7.0),
                    Vec2::new(20.0, 20.0),
                );
                let check_hit_rect = check_rect.expand(4.0);
                let check_resp = ui
                    .interact(
                        check_hit_rect,
                        ui.make_persistent_id(("nb_multi_check", nb.id.as_str(), nb.source_display_path.as_str())),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(if is_multi_selected {
                        "Deselect notebook (or Ctrl+Click)"
                    } else {
                        "Select notebook for bulk export/delete (or Ctrl+Click)"
                    });

                let rename_rect = Rect::from_min_size(
                    Pos2::new(visual_rect.max.x - 35.0, visual_rect.min.y + 7.0),
                    Vec2::new(28.0, 28.0),
                );
                let rename_resp = ui
                    .interact(
                        rename_rect,
                        ui.make_persistent_id((
                            "nb_rename",
                            nb.id.as_str(),
                            nb.source_display_path.as_str(),
                        )),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Rename notebook");
                if rename_resp.clicked() {
                    act.rename = true;
                }
                if thumb_hovered {
                    let rename_fill = if rename_resp.hovered() {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 250)
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 224)
                    };
                    ui.painter()
                        .rect_filled(rename_rect, Rounding::same(6.0), rename_fill);
                    ui.painter().rect_stroke(
                        rename_rect,
                        Rounding::same(6.0),
                        UiStroke::new(1.0_f32, Color32::from_rgb(180, 184, 188)),
                    );
                    ui.painter().text(
                        rename_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        MI_EDIT,
                        FontId::proportional(14.0),
                        Color32::from_rgb(72, 76, 82),
                    );
                }

                let check_bg = if is_multi_selected {
                    Color32::from_rgb(26, 102, 76)
                } else if check_resp.hovered() {
                    Color32::from_rgb(235, 245, 239)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 238)
                };
                let check_border = if is_multi_selected || check_resp.hovered() {
                    Color32::from_rgb(26, 102, 76)
                } else {
                    Color32::from_rgb(90, 96, 104)
                };
                ui.painter().rect_filled(check_rect, Rounding::same(4.0), check_bg);
                ui.painter().rect_stroke(
                    check_rect,
                    Rounding::same(4.0),
                    UiStroke::new(1.7_f32, check_border),
                );
                if is_multi_selected {
                    let p1 = Pos2::new(check_rect.min.x + 4.5, check_rect.center().y + 0.5);
                    let p2 = Pos2::new(check_rect.center().x - 1.0, check_rect.max.y - 4.5);
                    let p3 = Pos2::new(check_rect.max.x - 4.0, check_rect.min.y + 5.0);
                    let tick_stroke = UiStroke::new(2.2_f32, Color32::WHITE);
                    ui.painter().line_segment([p1, p2], tick_stroke);
                    ui.painter().line_segment([p2, p3], tick_stroke);
                }

                // Source color matches the connection badge: Kindle notebooks are green,
                // while notebooks opened from local files are blue.
                let (source_badge_bg, source_badge_fg) = if notebook_is_from_kindle_source(nb) {
                    (Color32::from_rgb(216, 243, 226), Color32::from_rgb(21, 94, 52))
                } else {
                    (Color32::from_rgb(222, 235, 250), Color32::from_rgb(28, 72, 130))
                };
                let (pill_text, pill_bg, pill_fg) = if !thumbnail_ready {
                    (
                        if nb.is_pdf_annotation {
                            "PDF Note"
                        } else {
                            "Loading…"
                        },
                        Color32::from_rgb(110, 114, 120),
                        Color32::WHITE,
                    )
                } else {
                    let pill_text = if nb.is_pdf_annotation {
                        if nb.attached_pdf_path.is_some() {
                            "PDF Overlay"
                        } else {
                            "PDF Notes"
                        }
                    } else {
                        template_override.unwrap_or(nb.template).label()
                    };
                    (pill_text, source_badge_bg, source_badge_fg)
                };
                if !thumb_hovered {
                    let pill_rect = Rect::from_min_size(
                        Pos2::new(visual_rect.max.x - 98.0, visual_rect.min.y + 7.0),
                        Vec2::new(91.0, 20.0),
                    );
                    ui.painter()
                        .rect_filled(pill_rect, Rounding::same(10.0), pill_bg);
                    ui.painter().text(
                        pill_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        pill_text,
                        FontId::proportional(10.5),
                        pill_fg,
                    );
                }

                // Hover CTA badge at the bottom of the thumbnail
                if hover_t > 0.12 && !check_resp.hovered() {
                    let badge_alpha = (225.0 * hover_t) as u8;
                    let text_alpha = (255.0 * hover_t) as u8;
                    let hover_pill = Rect::from_center_size(
                        Pos2::new(visual_rect.center().x, visual_rect.max.y - 18.0),
                        Vec2::new(124.0, 24.0),
                    );
                    ui.painter().rect_filled(
                        hover_pill,
                        Rounding::same(12.0),
                        Color32::from_rgba_unmultiplied(26, 102, 76, badge_alpha),
                    );
                    ui.painter().text(
                        hover_pill.center(),
                        egui::Align2::CENTER_CENTER,
                        if ctrl_held {
                            "Ctrl+Click Select"
                        } else {
                            "Open Preview"
                        },
                        FontId::proportional(11.5),
                        Color32::from_rgba_unmultiplied(255, 255, 255, text_alpha),
                    );
                }

                let pointer_in_check = ui
                    .ctx()
                    .input(|i| i.pointer.interact_pos())
                    .map(|p| check_hit_rect.contains(p))
                    .unwrap_or(false);
                if check_resp.clicked() || (sheet_resp.clicked() && pointer_in_check) {
                    act.toggle_select = true;
                } else if sheet_resp.clicked() && !rename_resp.clicked() {
                    if ctrl_held {
                        act.toggle_select = true;
                    } else {
                        act.open = true;
                    }
                }

                ui.add_space(8.0);

                // Primary Notebook Name (single-line truncated for fixed virtualized row height)
                let title_resp = ui
                    .add(
                        egui::Label::new(
                            RichText::new(truncate_label(&nb.title, 26))
                                .size(14.3)
                                .strong()
                                .color(Color32::from_rgb(25, 27, 30)),
                        )
                        .truncate()
                        .sense(Sense::click()),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(&nb.title);
                if title_resp.clicked() {
                    if ctrl_held {
                        act.toggle_select = true;
                    } else {
                        act.open = true;
                    }
                }

                // Secondary text: attached PDF (for PDOC annotations) or folder/file name
                if nb.is_pdf_annotation {
                    if let Some(ref pdf_name) = nb.attached_pdf_name {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("{MI_PDF} {}", truncate_label(pdf_name, 28)))
                                    .size(11.2)
                                    .strong()
                                    .color(Color32::from_rgb(22, 78, 122)),
                            )
                            .truncate(),
                        )
                        .on_hover_text(pdf_name);
                    } else if let Some(ref pid) = nb.pdoc_id {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("PDOC: {}", truncate_label(pid, 24)))
                                    .size(11.0)
                                    .color(Color32::from_rgb(138, 86, 16)),
                            )
                            .truncate(),
                        );
                    }
                } else if nb.folder_name != nb.title && !nb.folder_name.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(truncate_label(&nb.folder_name, 30))
                                .size(11.2)
                                .color(Color32::from_rgb(108, 112, 120)),
                        )
                        .truncate(),
                    );
                }

                ui.add_space(2.0);
                let meta_line = if !thumbnail_ready {
                    if nb.modified_label.is_empty() || nb.title == nb.modified_label {
                        "Queued for rendering…".to_string()
                    } else {
                        format!("{} • Waiting…", nb.modified_label)
                    }
                } else if nb.title == nb.modified_label {
                    format!("{} pg • {} strokes", nb.pages.len(), nb.total_strokes())
                } else {
                    format!(
                        "{} pg • {} strokes • {}",
                        nb.pages.len(),
                        nb.total_strokes(),
                        nb.modified_label
                    )
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(meta_line)
                            .size(11.4)
                            .color(Color32::from_rgb(104, 108, 116)),
                    )
                    .truncate(),
                );
            });
        });

    if card_resp.response.clicked() && !act.toggle_select && !act.rename {
        if ctrl_held {
            act.toggle_select = true;
        } else {
            act.open = true;
        }
    }

    act
}

/// Renders a Kindle Scribe page (warm E-Ink paper or original PDF page background, vector paper
/// template, 20% highlighters, and pressure-sensitive ink strokes) inside `rect`.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
fn paint_notebook_sheet(
    painter: &egui::Painter,
    rect: Rect,
    page: &NotebookPage,
    notebook_template: PaperTemplate,
    template_override: Option<PaperTemplate>,
    show_template: bool,
    template_opacity: f32,
) {
    paint_notebook_sheet_with_bg(
        painter,
        rect,
        page,
        notebook_template,
        template_override,
        show_template,
        template_opacity,
        true,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_notebook_sheet_with_bg(
    painter: &egui::Painter,
    rect: Rect,
    page: &NotebookPage,
    notebook_template: PaperTemplate,
    template_override: Option<PaperTemplate>,
    show_template: bool,
    template_opacity: f32,
    show_markers: bool,
    pdf_bg_tex: Option<egui::TextureId>,
) {
    // Paper fill (white when rendering PDF background, warm E-Ink paper otherwise)
    let fill_col = if pdf_bg_tex.is_some() {
        Color32::WHITE
    } else {
        Color32::from_rgb(252, 251, 247)
    };
    painter.rect_filled(rect, Rounding::same(4.0), fill_col);

    let clip_painter = painter.with_clip_rect(rect);
    if let Some(tex_id) = pdf_bg_tex {
        clip_painter.image(
            tex_id,
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
    }

    painter.rect_stroke(
        rect,
        Rounding::same(4.0),
        UiStroke::new(1.0_f32, Color32::from_rgb(208, 205, 196)),
    );
    let sx = rect.width() / page.width.max(1.0);
    let sy = rect.height() / page.height.max(1.0);
    let (lp, tp, wp, hp) = if pdf_bg_tex.is_some() {
        if let Some([l, t, w, h]) = page.pdf_overlay_rect_pct {
            (l, t, w, h)
        } else {
            (0.0, 0.0, 100.0, 100.0)
        }
    } else {
        (0.0, 0.0, 100.0, 100.0)
    };
    let scale = (sx * (wp / 100.0)).min(sy * (hp / 100.0));

    let map_pt = |x: f32, y: f32| -> Pos2 {
        let u = (lp + (x / page.width.max(1.0)) * wp) / 100.0;
        let v = (tp + (y / page.height.max(1.0)) * hp) / 100.0;
        Pos2::new(rect.min.x + u * rect.width(), rect.min.y + v * rect.height())
    };

    // 1. Vector Paper Template
    let tpl_op = template_opacity.clamp(0.0, 1.0);
    if show_template && tpl_op > 0.005 {
        let geom = resolve_page_template_geometry(page, notebook_template, template_override);
        if !geom.is_empty() {
            for line in &geom.lines {
                let w_px = (line.width * scale).clamp(0.65, 2.5);
                clip_painter.line_segment(
                    [map_pt(line.x1, line.y1), map_pt(line.x2, line.y2)],
                    UiStroke::new(w_px, to_egui_color(line.color, tpl_op)),
                );
            }
            for r in &geom.rects {
                let min_p = map_pt(r.x, r.y);
                let max_p = map_pt(r.x + r.w, r.y + r.h);
                let w_px = (r.stroke_width * scale).clamp(0.7, 2.0);
                clip_painter.rect_stroke(
                    Rect::from_min_max(min_p, max_p),
                    Rounding::same(1.0),
                    UiStroke::new(w_px, to_egui_color(r.color, tpl_op)),
                );
            }
            for dot in &geom.dots {
                let rad = (dot.radius * scale).clamp(0.75, 2.5);
                clip_painter.circle_filled(
                    map_pt(dot.x, dot.y),
                    rad,
                    to_egui_color(dot.color, tpl_op),
                );
            }
        }
    }

    // 2. Highlighters first (20% opacity continuous polylines)
    if show_markers {
        for stroke in page.strokes.iter().filter(|s| s.tool == PenTool::Highlighter) {
            paint_single_stroke(&clip_painter, stroke, &map_pt, scale);
        }
    }

    // 3. Pen / Fountain / Marker / Pencil strokes on top
    for stroke in page.strokes.iter().filter(|s| s.tool != PenTool::Highlighter) {
        paint_single_stroke(&clip_painter, stroke, &map_pt, scale);
    }
}

fn paint_single_stroke<F>(painter: &egui::Painter, stroke: &Stroke, map_pt: &F, scale: f32)
where
    F: Fn(f32, f32) -> Pos2,
{
    if stroke.points.is_empty() {
        return;
    }
    let alpha = stroke.effective_opacity();
    let col = to_egui_color(stroke.color, alpha);
    let base_w = (stroke.width * scale).max(0.65);

    if stroke.points.len() == 1 {
        let p = stroke.points[0];
        painter.circle_filled(map_pt(p.x, p.y), (base_w * 0.5).max(0.8), col);
        return;
    }

    // On thumbnail cards (`scale < 0.018`), thin points in screen space so dense sketches
    // render in sub-millisecond frame times without losing visual fidelity.
    if stroke.tool == PenTool::Highlighter || scale < 0.018 {
        let mut poly: Vec<Pos2> = Vec::with_capacity(stroke.points.len().min(128));
        let min_dist_sq = if scale < 0.018 { 2.25 } else { 0.0 };
        let mut last_kept: Option<Pos2> = None;
        for p in &stroke.points {
            let sp = map_pt(p.x, p.y);
            let keep = match last_kept {
                None => true,
                Some(prev) => {
                    let dx = sp.x - prev.x;
                    let dy = sp.y - prev.y;
                    dx * dx + dy * dy >= min_dist_sq
                }
            };
            if keep {
                poly.push(sp);
                last_kept = Some(sp);
            }
        }
        if let Some(last) = stroke.points.last() {
            let lp = map_pt(last.x, last.y);
            if poly.last() != Some(&lp) {
                poly.push(lp);
            }
        }
        painter.add(egui::Shape::line(poly, UiStroke::new(base_w, col)));
    } else if stroke.width_factors.len() == stroke.points.len() && !stroke.width_factors.is_empty() {
        for i in 0..stroke.points.len() - 1 {
            let wf_avg = (stroke.width_factors[i] + stroke.width_factors[i + 1]) * 0.5;
            let w = (base_w * wf_avg).max(0.65);
            painter.line_segment(
                [
                    map_pt(stroke.points[i].x, stroke.points[i].y),
                    map_pt(stroke.points[i + 1].x, stroke.points[i + 1].y),
                ],
                UiStroke::new(w, col),
            );
        }
    } else {
        for seg in stroke.points.windows(2) {
            let p_avg = (seg[0].pressure + seg[1].pressure) * 0.5;
            let w = (base_w * (0.55 + 0.65 * p_avg)).max(0.85);
            painter.line_segment(
                [map_pt(seg[0].x, seg[0].y), map_pt(seg[1].x, seg[1].y)],
                UiStroke::new(w, col),
            );
        }
    }
}

fn to_egui_color(c: StrokeColor, opacity: f32) -> Color32 {
    let a = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgba_unmultiplied(c.r, c.g, c.b, a)
}

fn standalone_source_identity(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn notebook_is_from_kindle_source(notebook: &NotebookDocument) -> bool {
    is_mtp_uri(&notebook.source_display_path)
        || Path::new(&notebook.source_display_path)
            .components()
            .any(|component| {
                component
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(".notebooks")
            })
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn configure_scribe_theme(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "Fredoka-Regular".to_owned(),
        FontData::from_static(include_bytes!("../assets/fonts/Fredoka-Regular.ttf")),
    );
    fonts.font_data.insert(
        "Fredoka-SemiBold".to_owned(),
        FontData::from_static(include_bytes!("../assets/fonts/Fredoka-SemiBold.ttf")),
    );
    let mut mi_font = FontData::from_static(include_bytes!(
        "../assets/fonts/MaterialIcons-Regular.ttf"
    ));
    mi_font.tweak.y_offset_factor = 0.08;
    fonts.font_data.insert("MaterialIcons".to_owned(), mi_font);

    if let Some(prop) = fonts.families.get_mut(&FontFamily::Proportional) {
        prop.insert(0, "Fredoka-Regular".to_owned());
        prop.insert(1, "MaterialIcons".to_owned());
    }
    fonts.families.insert(
        FontFamily::Name("Fredoka-SemiBold".into()),
        vec!["Fredoka-SemiBold".to_owned(), "MaterialIcons".to_owned()],
    );
    fonts.families.insert(
        FontFamily::Name("MaterialIcons".into()),
        vec!["MaterialIcons".to_owned()],
    );
    ctx.set_fonts(fonts);

    let mut visuals = egui::Visuals::light();
    visuals.panel_fill = Color32::from_rgb(250, 249, 245);
    visuals.window_fill = Color32::from_rgb(252, 251, 248);
    visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(245, 243, 238);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(255, 255, 253);
    visuals.widgets.inactive.bg_stroke = UiStroke::new(1.0_f32, Color32::from_rgb(205, 201, 192));
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(233, 242, 237);
    visuals.widgets.hovered.bg_stroke = UiStroke::new(1.2_f32, Color32::from_rgb(33, 105, 76));
    visuals.selection.bg_fill = Color32::from_rgb(209, 235, 221);
    visuals.selection.stroke = UiStroke::new(1.2_f32, Color32::from_rgb(24, 92, 65));
    ctx.set_visuals(visuals);
}

fn notebook_display_page_indices(doc: &NotebookDocument) -> Vec<usize> {
    if !doc.is_pdf_annotation {
        return (0..doc.pages.len()).collect();
    }

    let mut annotated_pages: Vec<usize> = doc
        .pages
        .iter()
        .enumerate()
        .filter(|(_, page)| page.strokes.iter().any(|stroke| !stroke.points.is_empty()))
        .map(|(page_idx, _)| page_idx)
        .collect();

    if annotated_pages.is_empty() && !doc.pages.is_empty() {
        return vec![0];
    }

    annotated_pages.sort_by_key(|&page_idx| doc.pages[page_idx].page_number.max(1));
    annotated_pages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NotebookDiagnostics, StrokePoint};

    fn make_page_display_test_doc(
        is_pdf_annotation: bool,
        page_count: usize,
        annotated_pages: &[usize],
    ) -> NotebookDocument {
        let mut pages: Vec<NotebookPage> = (1..=page_count)
            .map(|page_number| NotebookPage::empty_with_template(page_number, PaperTemplate::Blank))
            .collect();
        for &page_idx in annotated_pages {
            if let Some(page) = pages.get_mut(page_idx) {
                page.strokes.push(Stroke {
                    tool: PenTool::Ballpoint,
                    color: StrokeColor::BLACK,
                    width: 1.0,
                    opacity: None,
                    width_factors: Vec::new(),
                    points: vec![StrokePoint {
                        x: 1.0,
                        y: 1.0,
                        pressure: 1.0,
                    }],
                });
            }
        }
        NotebookDocument {
            id: "display-test".to_string(),
            book_id: None,
            title: "Display test".to_string(),
            folder_name: "display-test".to_string(),
            is_pdf_annotation,
            pdoc_id: is_pdf_annotation.then(|| "display-test".to_string()),
            attached_pdf_path: None,
            attached_pdf_name: None,
            attached_pdf_remote_uri: None,
            source_display_path: String::new(),
            local_nbk_path: None,
            template: PaperTemplate::Blank,
            pages,
            modified_label: String::new(),
            modified_unix_secs: 0,
            file_size_bytes: 0,
            diagnostics: NotebookDiagnostics::default(),
        }
    }

    #[test]
    fn test_pdf_annotation_display_sorts_by_assigned_pdf_page_number() {
        let mut doc = make_page_display_test_doc(true, 4, &[1, 2, 3]);
        crate::nbk::swap_first_and_last_annotated_page_numbers(&mut doc.pages);
        assert_eq!(doc.pages[0].page_number, 1);
        assert_eq!(doc.pages[1].page_number, 4);
        assert_eq!(doc.pages[2].page_number, 3);
        assert_eq!(doc.pages[3].page_number, 2);
        assert_eq!(notebook_display_page_indices(&doc), vec![3, 2, 1]);
    }

    #[test]
    fn test_pdf_annotation_display_preserves_stored_page_order() {
        let doc = make_page_display_test_doc(true, 4, &[1, 3]);
        assert_eq!(notebook_display_page_indices(&doc), vec![1, 3]);
    }

    #[test]
    fn test_pdf_annotation_keeps_page_order_when_first_page_has_strokes() {
        let doc = make_page_display_test_doc(true, 4, &[0, 3]);
        assert_eq!(notebook_display_page_indices(&doc), vec![0, 3]);
    }

    #[test]
    fn test_pdf_annotation_display_falls_back_to_first_page_when_unmarked() {
        let doc = make_page_display_test_doc(true, 4, &[]);
        assert_eq!(notebook_display_page_indices(&doc), vec![0]);
    }

    #[test]
    fn test_notebook_source_indicator_distinguishes_kindle_and_local_files() {
        let mut notebook = make_page_display_test_doc(false, 1, &[]);
        notebook.source_display_path =
            "mtp:/Kindle Scribe/Internal Storage/.notebooks/id/nbk".to_string();
        assert!(notebook_is_from_kindle_source(&notebook));

        notebook.source_display_path = "/mnt/kindle/.notebooks/id/nbk".to_string();
        assert!(notebook_is_from_kindle_source(&notebook));

        notebook.source_display_path = "/home/user/Downloads/MyNotebook.data".to_string();
        assert!(!notebook_is_from_kindle_source(&notebook));
    }

    #[test]
    fn test_standalone_files_named_nbk_keep_distinct_source_identity() {
        let first = standalone_source_identity(Path::new("/scribe/one/nbk"));
        let second = standalone_source_identity(Path::new("/scribe/two/nbk"));
        assert_ne!(first, second);
    }

    #[test]
    fn test_standalone_display_keeps_all_pages() {
        let doc = make_page_display_test_doc(false, 4, &[1, 3]);
        assert_eq!(notebook_display_page_indices(&doc), vec![0, 1, 2, 3]);
    }

    #[test]
    fn test_delete_notebook_from_storage_removes_folder_and_standalone_file() {
        let base = std::env::temp_dir().join("kindle_scribe_delete_test");
        let _ = fs::remove_dir_all(&base);

        // 1. Standard .notebooks/<UUID>!!PDOC!!notebook/nbk directory
        let nb_dir = base.join(".notebooks").join("abc123!!PDOC!!notebook");
        fs::create_dir_all(&nb_dir).unwrap();
        let nbk_file = nb_dir.join("nbk");
        fs::write(&nbk_file, b"dummy").unwrap();
        fs::write(nb_dir.join("nbk-journal"), b"journal").unwrap();

        let doc_dir = NotebookDocument {
            id: "abc123".to_string(),
            book_id: None,
            title: "Dir Notebook".to_string(),
            folder_name: "abc123".to_string(),
            is_pdf_annotation: true,
            pdoc_id: Some("abc123".to_string()),
            attached_pdf_path: None,
            attached_pdf_name: None,
            attached_pdf_remote_uri: None,
            source_display_path: nbk_file.display().to_string(),
            local_nbk_path: Some(nbk_file.clone()),
            template: PaperTemplate::Blank,
            pages: Vec::new(),
            modified_label: "now".to_string(),
            modified_unix_secs: 0,
            file_size_bytes: 5,
            diagnostics: NotebookDiagnostics::default(),
        };
        delete_notebook_from_storage(&doc_dir).unwrap();
        assert!(!nb_dir.exists(), "notebook directory should be removed");

        // 2. Standalone .nbk file
        let standalone = base.join("standalone.nbk");
        fs::write(&standalone, b"dummy2").unwrap();
        let doc_file = NotebookDocument {
            id: "standalone".to_string(),
            book_id: None,
            title: "Standalone".to_string(),
            folder_name: "standalone".to_string(),
            is_pdf_annotation: false,
            pdoc_id: None,
            attached_pdf_path: None,
            attached_pdf_name: None,
            attached_pdf_remote_uri: None,
            source_display_path: standalone.display().to_string(),
            local_nbk_path: Some(standalone.clone()),
            template: PaperTemplate::Blank,
            pages: Vec::new(),
            modified_label: "now".to_string(),
            modified_unix_secs: 0,
            file_size_bytes: 6,
            diagnostics: NotebookDiagnostics::default(),
        };
        delete_notebook_from_storage(&doc_file).unwrap();
        assert!(!standalone.exists(), "standalone .nbk file should be removed");
        assert!(base.exists(), "parent dir of standalone file must stay");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_app_settings_roundtrip_and_unique_export_path() {
        let orig = AppSettings {
            default_export_dir: "/home/user/Kindle \"Notes\"".to_string(),
            default_export_opacity: 0.42,
            export_with_marker: false,
        };
        let serialized = orig.to_json_string();
        let parsed = AppSettings::from_json_str(&serialized);
        assert_eq!(parsed.default_export_dir, orig.default_export_dir);
        assert!((parsed.default_export_opacity - 0.42).abs() < 1e-3);
        assert!(!parsed.export_with_marker);

        let dir = std::env::temp_dir().join("kindle_scribe_unique_pdf_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let first = unique_pdf_dest_path(&dir, "Physics.pdf");
        assert_eq!(first, dir.join("Physics.pdf"));
        fs::write(&first, b"%PDF-1.7\n").unwrap();
        let second = unique_pdf_dest_path(&dir, "Physics.pdf");
        assert_eq!(second, dir.join("Physics (2).pdf"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_pdoc_matching_pdf_filter_helper() {
        use crate::mtp::{PdfMatchEntry, RemotePdfFetch};

        let make_pdoc = |id: &str, pdoc_id: Option<&str>, attached: Option<&str>| NotebookDocument {
            id: id.to_string(),
            book_id: None,
            title: id.to_string(),
            folder_name: id.to_string(),
            is_pdf_annotation: true,
            pdoc_id: pdoc_id.map(str::to_string),
            attached_pdf_path: attached.map(PathBuf::from),
            attached_pdf_name: attached.map(|_| "Doc.pdf".to_string()),
            attached_pdf_remote_uri: None,
            source_display_path: String::new(),
            local_nbk_path: None,
            template: PaperTemplate::Blank,
            pages: Vec::new(),
            modified_label: "2026-12-13".to_string(),
            modified_unix_secs: 0,
            file_size_bytes: 0,
            diagnostics: NotebookDiagnostics::default(),
        };

        let mut idx = PdfAttachmentIndex::default();
        idx.by_pdoc_id.insert(
            "abc999".to_string(),
            PdfMatchEntry {
                local_pdf: Some(PathBuf::from("/tmp/MyPaper.pdf")),
                pdf_name: "MyPaper.pdf".to_string(),
                remote_uri: None,
                fetch: RemotePdfFetch::LocalOnly,
            },
        );

        let matched_via_index = make_pdoc("abc999", Some("ABC999"), None);
        let unmatched = make_pdoc("missing123", Some("missing123"), None);
        let already_attached = make_pdoc("local1", None, Some("/tmp/Already.pdf"));

        assert!(notebook_matches_pdf_index(&matched_via_index, None, Some(&idx)));
        assert!(!notebook_matches_pdf_index(&unmatched, None, Some(&idx)));
        assert!(notebook_matches_pdf_index(&already_attached, None, Some(&idx)));
        assert!(!notebook_matches_pdf_index(&matched_via_index, None, None));
    }
}

