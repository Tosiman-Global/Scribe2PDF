use std::collections::HashMap;

/// Tracks Amazon Ion 1.0 system symbols ($1..$9), imported shared symbol tables (such as `YJ_symbols`
/// using the exact `max_id` declared in `$ion_symbol_table`), and local symbols appended by the `.nbk` file.
#[derive(Debug, Clone)]
pub struct SymbolTable {
    by_id: HashMap<u64, String>,
    next_local_id: u64,
}

impl Default for SymbolTable {
    fn default() -> Self {
        Self::new_kfx_default()
    }
}

impl SymbolTable {
    pub fn new_kfx_default() -> Self {
        let mut by_id = HashMap::new();
        // Ion 1.0 system symbols ($1..$9)
        by_id.insert(1, "$ion".to_string());
        by_id.insert(2, "$ion_1_0".to_string());
        by_id.insert(3, "$ion_symbol_table".to_string());
        by_id.insert(4, "name".to_string());
        by_id.insert(5, "version".to_string());
        by_id.insert(6, "imports".to_string());
        by_id.insert(7, "symbols".to_string());
        by_id.insert(8, "max_id".to_string());
        by_id.insert(9, "$ion_shared_symbol_table".to_string());

        // Core KFX / YJ_symbols used across Kindle KDF containers and Scribe notebooks
        let known_yj: &[(u64, &str)] = &[
            (10, "language"),
            (15, "font_family"),
            (16, "font_style"),
            (17, "font_weight"),
            (19, "color"),
            (21, "background_color"),
            (32, "letter_spacing"),
            (33, "word_spacing"),
            (42, "line_height"),
            (43, "margin_bottom"),
            (44, "baseline_style"),
            (45, "white_space"),
            (56, "width"),
            (57, "height"),
            (58, "top"),
            (59, "left"),
            (64, "max_height"),
            (65, "max_width"),
            (66, "box_width"),
            (67, "box_height"),
            (70, "kfx_fill_color"),
            (72, "shape_opacity"),
            (75, "stroke_color"),
            (76, "stroke_width"),
            (98, "transform"),
            (141, "page_templates"),
            (145, "content"),
            (146, "content_list"),
            (153, "title"),
            (154, "description"),
            (155, "id_old"),
            (156, "layout"),
            (157, "style"),
            (159, "type"),
            (161, "format"),
            (162, "mime_type"),
            (164, "external_resource"),
            (165, "location"),
            (169, "reading_orders"),
            (170, "sections"),
            (174, "section_name"),
            (175, "resource_name"),
            (176, "story_name"),
            (178, "reading_order_name"),
            (249, "path_points"),
            (250, "shape_list"),
            (258, "metadata"),
            (259, "storyline"),
            (260, "section"),
            (261, "style_def"),
            (266, "anchor"),
            (269, "text"),
            (270, "container"),
            (272, "shape_container"),
            (273, "line"),
            (306, "unit"),
            (307, "value"),
            (351, "default"),
            (417, "bcRawMedia"),
            (418, "bcDocSymbol"),
            (490, "book_metadata"),
            (491, "categorised_metadata"),
            (492, "key"),
            (495, "category"),
            (498, "fill_color"),
            (538, "document_data"),
            (598, "id"),
            (608, "cf_entry"),
            (609, "template_layout"),
        ];
        for &(id, name) in known_yj {
            by_id.insert(id, name.to_string());
        }

        Self {
            by_id,
            next_local_id: 10,
        }
    }

    /// Resets local symbols based on an Ion `$ion_symbol_table` definition:
    /// `imports: [{ name: "YJ_symbols", max_id: M, ... }], symbols: ["...", ...]`
    pub fn apply_symbol_table_imports_and_locals(
        &mut self,
        imported_max_ids: &[u64],
        append: bool,
        locals: &[String],
    ) {
        if !append {
            let mut base = if imported_max_ids.is_empty() {
                // Standard Ion: start at 10 when no imports are specified
                10
            } else {
                10 + imported_max_ids.iter().copied().sum::<u64>()
            };
            if base < 10 {
                base = 10;
            }
            self.next_local_id = base;
        }
        for sym in locals {
            let id = self.next_local_id;
            self.next_local_id += 1;
            if !sym.is_empty() {
                self.by_id.insert(id, sym.clone());
            }
        }
    }

    pub fn insert_custom(&mut self, id: u64, name: String) {
        self.by_id.insert(id, name);
        if id >= self.next_local_id {
            self.next_local_id = id + 1;
        }
    }

    pub fn resolve(&self, id: u64) -> String {
        if let Some(name) = self.by_id.get(&id) {
            name.clone()
        } else {
            format!("${id}")
        }
    }

    pub fn get(&self, id: u64) -> Option<&str> {
        self.by_id.get(&id).map(|s| s.as_str())
    }

    pub fn custom_symbol_count(&self) -> usize {
        self.by_id.keys().filter(|&&id| id > 610).count()
    }
}
