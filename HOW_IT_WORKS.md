# How Scribe2PDF Reads Amazon `.nbk` Files and Exports Them to PDF

Scribe2PDF is a native Rust desktop and CLI application (`app/`) that decodes proprietary Amazon Kindle Scribe notebook (`nbk` / `.nbk`) files and exports them—either as standalone vector notebooks or as stroke overlays on top of annotated PDFs—into standards-compliant **Vector PDF 1.7** documents.

---

## High-Level Pipeline

```text
Input (.nbk file, directory, or MTP URI)
   │
   ▼
[app/src/nbk.rs]  ──► Unwrap KDF fingerprints & stage SQLite + journals
   │
   ├─► Layer 1: Standard SQLite (`rusqlite`) query of `fragments` & deltas
   ├─► Layer 2: Pure-Rust SQLite B-tree reader (`app/src/sqlite_raw.rs`)
   └─► Layer 3: Raw embedded Amazon Ion scanner (`E0 01 00 EA`)
   │
   ▼
[app/src/ion.rs + yj_symbols.rs]
   ├─► Pass 1: Load `$ion_symbol_table` / `bcDocSymbol` (`$418`) + `YJ_symbols`
   └─► Pass 2: Decode Binary Ion 1.0 fragments (`document_data`, `section`,
               `storyline`, `book_metadata`, `external_resource`, `bcRawMedia`)
   │
   ▼
[app/src/nbk.rs]
   ├─► Separate normal pages from `note_template_collection` templates
   ├─► Decode `nmdl.stroke` double-delta binary arrays (`0x01 0x01`),
   │   `$250` vector shapes, and fallback binary/SVG/protobuf stroke blobs
   └─► Normalize coordinates into 2520 PPI (`NotebookDocument` in `model.rs`)
   │
   ▼
[app/src/pdf.rs + template_render.rs + pdf_bg.rs]
   ├─► Standalone notes: Build Vector PDF 1.7 from scratch (`/FlateDecode`)
   └─► PDF annotations (`PDOC`): Incremental vector overlay on original PDF
       (with Ghostscript normalization & `pdftoppm` raster fallback)
```

---

## 1. What Is Inside an Amazon `.nbk` File?

A Kindle Scribe `.nbk` file is not a flat image or simple vector format—it is an **Amazon KDF (Kindle Digital Format)** container, which is structurally a **SQLite 3 database** storing **Amazon Binary Ion 1.0** fragments and binary media blobs (often alongside `-journal` / `-wal` files):

- **Optional KDF Fingerprint Wrapper**: Some KDF files inject 1024-byte `SQLiteFingerprintWrapper` records starting with `FA 50 0A 5F` at byte offset `1024` and every `+1 MiB` thereafter, which breaks standard SQLite readers unless stripped first.
- **`fragments` (and `local_delta_fragments`) tables**: Store `(id, payload_type, payload_value)` rows. On real Scribe devices, `payload_type` is often simply `"blob"`, while the true KFX fragment type (`section`, `storyline`, `document_data`, `book_metadata`, `metadata`, `external_resource`) is encoded as the top-level Binary Ion annotation inside `payload_value`.
- **Binary Ion 1.0 & `YJ_symbols`**: Amazon Ion encodes structs using numeric symbol IDs instead of repeated string keys. Standard KFX/Kindle symbols (`YJ_symbols`, IDs `10..851`) and notebook-specific local symbols (such as `nmdl.*` keys) are mapped via `$ion_symbol_table` (`$3`) / `bcDocSymbol` (`$418`) fragments.
- **Standalone Ion fallback**: Non-SQLite files containing a Binary Ion 1.0 header (`E0 01 00 EA`) are also supported directly via `parse_standalone_ion_nbk`.

---

## 2. How `app/src/nbk.rs` Reads and Decodes `.nbk` Files

### Step 1: Path Resolution & Safe Staging
1. `resolve_nbk_file` accepts either a direct `nbk` / `.nbk` file or a Kindle notebook folder (e.g., `<UUID>!!PDOC!!notebook/`) containing an `nbk` file.
2. `read_nbk_notebook` inspects the first 16 bytes for the SQLite 3 magic header (`SQLite format 3\0`).
3. `stage_sqlite_with_journals` copies the database into a private temporary directory (`/tmp/kindle_scribe_nbk_stage/...`) so SQLite can replay rollback journals without ever writing to a read-only or MTP-mounted Kindle Scribe:
   - Before writing the staged copy, `unwrap_kdf_fingerprints` checks offset `1024` for `FA 50 0A 5F` and drains every 1024-byte fingerprint block at `1024 + k * 1 MiB`.
   - If the file was not fingerprint-wrapped, companion `-journal`, `-wal`, and `-shm` files are copied alongside the staged `nbk`.

### Step 2: Three-Layer Fragment Extraction (`parse_sqlite_nbk`)
Kindle Scribe SQLite schemas sometimes contain non-standard `sqlite_master` rows that cause SQLite's C engine to reject the file with `malformed database schema (?)`. `parse_sqlite_nbk` handles this with three progressive fallbacks:
1. **Layer 1 — `rusqlite` (`load_kdf_fragments_table`, `merge_local_delta_fragments`, `load_generic_table_blobs`)**:
   - Opens the staged DB, lists tables from `sqlite_master`, and retries with `PRAGMA writable_schema = ON; PRAGMA ignore_check_constraints = ON;` if needed.
   - Dynamically inspects `fragments` columns, reads payloads, and applies insertions/updates/deletions from `local_delta_fragments`.
2. **Layer 2 — Pure-Rust SQLite B-tree Reader (`app/src/sqlite_raw.rs` -> `read_sqlite_btree_raw`)**:
   - If Layer 1 yields no fragments, Scribe2PDF parses the SQLite 3 page header, walks Page 1 (`sqlite_master`) and table B-trees (`0x0D` leaf / `0x05` interior) and overflow pages directly in Rust, completely bypassing SQLite's C schema parser.
   - If Page 1 is unreadable, it scans leaf pages `2..=page_count` for 3-column fragment records.
3. **Layer 3 — Embedded Ion Stream Scanner (`scan_embedded_ion_streams`)**:
   - If both SQLite layers fail, scans raw bytes for every Amazon Ion 1.0 Beginning-of-Value Marker (`E0 01 00 EA`) and feeds those slices as `ion_stream` fragments.

### Step 3: Symbol Table & Binary Ion Parsing (`assemble_notebook_from_fragments`)
1. **Pass 1 (Symbol Tables)**: Scans for `$ion_symbol_table`, `$3`, `$418`, or `bcDocSymbol` fragments first and calls `parse_ion_stream` + `apply_symbol_table_struct` (`app/src/ion.rs`, `app/src/yj_symbols.rs`). This registers `YJ_symbols` imports and notebook-local symbol IDs (like `nmdl.stroke`, `nmdl.stroke_points`, `nmdl.canvas_width`, etc.) before decoding content.
2. **Pass 2 (Ion & Media Indexing)**:
   - `find_ion_bvm_offset` locates `E0 01 00 EA` even inside KFX `ENT ` / `CONT` entity headers (up to 128 bytes in).
   - Non-Ion `bcRawMedia` (`$417`) payloads and raw blobs are indexed in `raw_media_map`.
   - Top-level Ion annotations (`section`, `storyline`, `document_data`, `book_metadata`, `external_resource`) are resolved into `DecodedFragment::resolved_type`, and `external_resource` (`$164`) entries map `resource_name` (`$175`) to `location` (`$165`).

### Step 4: Metadata, Page Order, and Template Separation
- **Title & Identification**: Searches `book_metadata` (`$490`), `metadata` (`$258`), and `document_data` (`$538`) for title fields (`extract_title_from_ion`) and `book_id`. Falls back to user-saved names (`notebook_names.json`), sibling `scribe.db` / `cc.db` databases, sidecar `.json` files, modified timestamp, or cleaned folder name.
- **PDF Annotation (`PDOC`) Detection**: `detect_pdoc_from_paths` checks whether the folder or path follows Kindle Scribe's `<id>!!PDOC!!notebook` naming convention so the app knows to link and overlay the strokes onto the original PDF.
- **Reading Order vs. Template Collection**: `collect_reading_order_sections_filtered` inspects `reading_orders` (`$169`) in `document_data` / `metadata`. Crucially, it separates:
  - Normal page `sections` (`ordered_section_ids`), and
  - `note_template_collection` (`template_section_ids`).
  
  Template sections and the storylines they reference are marked visited **before** page extraction so background grid/ruled lines never get mixed into the user's handwritten strokes. At the same time, `extract_template_geometry_from_ion` extracts the exact vector geometry (`$250` `shape_list`) from `note_template_collection` and scales it via `scale_template_geometry` for 1:1 background rendering.
- **HWR Preview**: `extract_hwr_preview_from_fragments` collects top-down, left-to-right handwriting recognition word candidates (`$749`) from the first storyline containing recognized text.

### Step 5: Reconstructing Pages, Strokes, and Shapes
For each page section, `assemble_notebook_from_fragments` follows references (`story_name` / `$176`, `resource_name` / `$175`, `location` / `$165`, etc.) through the fragment graph and decodes strokes via `extract_strokes_from_ion`:

1. **Primary Kindle Scribe `nmdl.stroke` Format (`try_parse_nmdl_stroke_struct` & `decode_nmdl_stroke_values`)**:
   - Reads `nmdl.brush_type` (`0` = Ballpoint, `1` = Highlighter/grey marker, `5` = Pencil, `6` = Fountain Pen, `7` = Marker if width > 120 canvas units else Ballpoint), `nmdl.color`, `nmdl.thickness`, `nmdl.stroke_bounds` (`[x0, y0, x1, y1]`), `transform` (`$98` 2D affine matrix from lasso move/copy-paste/scale operations), and `nmdl.stroke_points`.
   - `nmdl.position_x`, `nmdl.position_y`, `nmdl.pressure`, and `nmdl.thickness_adjust_factor` are stored as compact binary blobs starting with `0x01 0x01` followed by a little-endian `u32` point count, packed **4-bit nibble opcodes** (two points per byte), and variable-length deltas (`0`, `1`, `2`, or `3`-byte unsigned integers or inline `0..3` literals with sign bit `0x8`).
   - Values are reconstructed using **double-delta integration** (`change += inc; value += change;`), offset by the stroke bounding box `(bx, by)`, and transformed by any stroke/parent `transform` affine matrix (scaling stroke width proportionally). For calligraphic brushes like Fountain Pen (`brush_type = 6`), `nmdl.thickness_adjust_factor` is preserved as per-point `width_factors` multipliers (`~0.33x`–`2.1x`).
2. **Vector Shape Containers (`try_parse_shape_container` / `decode_shape_container_polylines`)**:
   - Decodes KFX `$250` `shape_list` items with `$59` (`left`), `$58` (`top`), and `$98` (`transform` 2D affine matrix).
   - Supports both `$249` `path_points` vector opcodes (`0` = MoveTo, `1` = LineTo, `2` = Quadratic Bézier, `3` = Cubic Bézier, `4` = ClosePath) and `shape_dimensions` primitives (`rectangle`, `ellipse`/`circle`, `line`, `polygon`/`polyline`).
3. **Generic Ion & Binary Stroke Fallbacks (`try_parse_ion_stroke_struct` & `decode_binary_strokes`)**:
   - Supports inline Ion point arrays (`[{x, y, p}]`, `[x, y, p]`, flat `[x0, y0, ...]`, parallel `xs`/`ys`, or SVG path strings).
   - `decode_binary_strokes` recursively handles:
     1. Zlib (`78 01/5E/9C/DA`) and Gzip (`1F 8B`) decompression,
     2. Nested Binary Ion streams,
     3. Tagged multi-stroke binary containers (`SCRB`, `STRK`, `INK\0`, `INK1`, `NBKS`),
     4. SVG/XML `<path d="...">` payloads,
     5. Fixed-stride `f32`, `i32`, or `u16` point buffers (validated with `is_continuous_stroke`), and
     6. Protobuf / Wacom WILL packed ZigZag `sint32` delta streams.

### Step 6: Coordinate Normalization (`normalize_page_coordinates`)
All page dimensions and stroke coordinates are normalized to Kindle Scribe's **2520 PPI** sub-pixel canvas space (`CANVAS_UNITS_PER_PT = 2520.0 / 72.0 = 35.0` units per PDF point; default 3rd-Gen Scribe page is `16682 × 22243` units). Coordinates detected in 300 PPI pixel space (e.g., `1860 × 2480`) are scaled by `2520 / 300 = 8.4`, and normalized `[0..1]` coordinates are scaled by page width/height.

---

## 3. How `app/src/pdf.rs` Exports to Vector PDF 1.7

The PDF exporter operates in two distinct modes depending on whether the notebook is a standalone notebook or a PDF annotation (`is_pdf_annotation && attached_pdf_path.is_some()`).

### Mode A: Standalone Notebooks (`render_notebook_pdf_bytes_for_pages`)
Scribe2PDF writes a complete, standards-compliant **PDF 1.7** byte stream directly in pure Rust (`%PDF-1.7`, Catalog, Pages tree, Info dictionary, shared `/ExtGState` resources, per-page `/Page` + `/FlateDecode` zlib-compressed content streams, `xref` table, and `trailer`):

1. **Coordinate Mapping**: Converts 2520 PPI top-left canvas coordinates into 72 DPI bottom-left PDF points:
   - `x_pt = x / 35.0`
   - `y_pt = (page_height - y) / 35.0`
2. **Graphics States (`/ExtGState`)**:
   - `/GS0`: 100% opaque, `/BM /Normal` (Ballpoint & Fountain Pen)
   - `/GS1`: 20% opacity, `/BM /Multiply` (Highlighter—drawn as a single continuous PDF path `m ... l S` so overlapping stroke joints do not darken)
   - `/GS2`: 88% opacity, `/BM /Normal` (Marker)
   - `/GS3`: 78% opacity, `/BM /Normal` (Pencil)
   - `/GS4`: Configurable template opacity (`options.template_opacity`)
3. **Layering Order (`build_page_content_stream`)**:
   - **Paper Template Layer**: Uses `resolve_page_template_geometry` (`app/src/template_render.rs`), preferring the `.nbk`'s embedded `note_template_collection` vector lines/dots unless overridden by the user, or falling back to procedural vector geometry for all 10 templates (`RuledNarrow`, `RuledMedium`, `RuledWide`, `SquareGrid`, `DotGrid`, `Checklist`, `Cornell`, `DailyPlanner`, `MusicStaff`, `Blank`).
   - **Highlighter Strokes**: Drawn under opaque ink using `/GS1` (unless `options.exclude_markers` is enabled to strip marker indications on export).
   - **Pen / Fountain Pen / Marker / Pencil Strokes**: Drawn on top. Fountain Pen strokes with `nmdl.thickness_adjust_factor` `width_factors` emit exact per-segment calligraphic widths (`base_w_pt * wf_mid`), while generic pressure-sensitive strokes emit `0.42 + 0.88 * pressure_mid`; single-point taps emit filled Bézier circles (`write_pdf_circle_fill`).

### Mode B: PDF Annotation Overlay (`render_annotated_pdf_overlay`)
When exporting notes taken on an existing PDF (`PDOC`), `pdf.rs` preserves the original PDF and overlays the Scribe strokes on top:

1. **Vector Incremental Update (`try_classic_pdf_vector_overlay`)**:
   - If the original PDF uses PDF 1.5+ compressed object/xref streams (`/ObjStm` or `/XRef`), it first attempts to normalize it to PDF 1.4 with Ghostscript (`gs -sDEVICE=pdfwrite -dCompatibilityLevel=1.4`).
   - `parse_classic_pdf` parses the `xref` table(s) and recursively walks `/Pages` -> `/Kids` to gather each page's `/MediaBox` / `/CropBox`, `/Rotate` angle, and inherited `/Resources`.
   - For each annotated page, `build_overlay_strokes_stream` maps Scribe `[0..width, 0..height]` coordinates onto the PDF page's `box_rect` while respecting `/Rotate` (`0`, `90`, `180`, `270`).
   - Wraps the original `/Contents` in `q ... Q` graphics-state save/restore streams, appends the `/FlateDecode`-compressed stroke overlay stream, merges `/ScribeGS0..3` into `/Resources`, updates `/Pages` if exporting a subset of pages, and appends an incremental `xref` + `trailer` with `/Prev`.
2. **Raster Fallback (`render_pdf_overlay_raster_fallback`)**:
   - If classic vector parsing cannot handle the source PDF (e.g., Ghostscript is unavailable on a compressed PDF), `app/src/pdf_bg.rs` (`render_pdf_page_rgba`) invokes Poppler's `pdftoppm -png` to rasterize each page, embeds it as a zlib-compressed `/Image` XObject (`/BgImg`), and draws the Scribe strokes as crisp vectors on top.

---

## Key Source Files Reference

| File | Responsibility |
| :--- | :--- |
| `app/src/nbk.rs` | Staging, KDF fingerprint unwrapping, SQLite/Ion/nmdl parsing, stroke & template extraction |
| `app/src/sqlite_raw.rs` | Pure-Rust SQLite 3 B-tree reader & embedded Ion stream scanner |
| `app/src/ion.rs` | Amazon Binary Ion 1.0 parser and encoder |
| `app/src/yj_symbols.rs` | Ion system symbols and Kindle KFX `YJ_symbols` lookup/resolution |
| `app/src/model.rs` | Core data structures (`NotebookDocument`, `NotebookPage`, `Stroke`, `PaperTemplate`, `2520 PPI` constants) |
| `app/src/template_render.rs` | Embedded template resolution and procedural vector template generators |
| `app/src/pdf.rs` | Vector PDF 1.7 writer and PDF annotation vector/raster overlay engine |
| `app/src/pdf_bg.rs` | Poppler `pdftoppm` / `pdfinfo` wrapper and PNG-to-RGBA decoder for PDF backgrounds |
| `app/src/mtp.rs` | Local & MTP device discovery (`mtp:/Kindle Scribe/Internal Storage/.notebooks`) and PDOC PDF matching |
| `app/src/main.rs` | CLI (`--list`, `--export`) and GUI (`eframe`/`egui`) entry point |
