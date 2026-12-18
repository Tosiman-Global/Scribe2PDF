use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
#[cfg(feature = "sqlite-bundled")]
use rusqlite::{Connection, OpenFlags};

#[cfg(feature = "sqlite-bundled")]
use crate::ion::encode_ion_stream;
use crate::ion::{
    apply_symbol_table_struct, find_ion_bvm_offset, parse_ion_stream, IonValue,
};
use crate::model::{
    NotebookDiagnostics, NotebookDocument, NotebookPage, PaperTemplate, PenTool, Stroke,
    StrokeColor, StrokePoint, TemplateDot, TemplateGeometry, TemplateLine, DEFAULT_PAGE_HEIGHT,
    DEFAULT_PAGE_WIDTH,
};
use crate::sqlite_raw::{
    describe_sqlite_page1, read_sqlite_btree_raw, scan_embedded_ion_streams,
};
use crate::yj_symbols::SymbolTable;

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// Custom binary stroke magic used in Scribe binary stroke blobs & round-trip fixtures (`SCRB` v1).
pub const SCRIBE_STROKE_MAGIC: &[u8; 4] = b"SCRB";

#[derive(Debug, Clone)]
struct RawFragment {
    id: String,
    ftype: String,
    payload: Vec<u8>,
}

/// Resolves an input path (either an `nbk` / `.nbk` file or a `<UUID>!!PDOC!!notebook/` folder) to the actual `nbk` file.
pub fn resolve_nbk_file(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    if path.is_dir() {
        let exact = path.join("nbk");
        if exact.is_file() {
            return Some(exact);
        }
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() {
                    if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                        if ext.eq_ignore_ascii_case("nbk") {
                            return Some(p);
                        }
                    }
                }
            }
        }
    }
    None
}

/// Reads and decodes a Kindle Scribe `.nbk` file (or notebook directory).
pub fn read_nbk_notebook(
    input_path: &Path,
    display_source: Option<String>,
) -> Result<NotebookDocument, String> {
    let nbk_file = resolve_nbk_file(input_path).ok_or_else(|| {
        format!(
            "No Kindle Scribe 'nbk' file found at '{}'",
            input_path.display()
        )
    })?;

    let meta = fs::metadata(&nbk_file)
        .map_err(|e| format!("Cannot read metadata of '{}': {e}", nbk_file.display()))?;
    let file_size_bytes = meta.len();
    let modified_sys = meta.modified().ok();
    let modified_label = format_modified_time(modified_sys);
    let modified_unix_secs = modified_sys
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let fallback_id = derive_notebook_id(&nbk_file);
    let fallback_title = clean_notebook_folder_title(&fallback_id);
    let sibling_meta = read_sibling_metadata_hints(&nbk_file);

    let mut header = [0u8; 16];
    let header_read = {
        let mut f = fs::File::open(&nbk_file)
            .map_err(|e| format!("Failed to open '{}': {e}", nbk_file.display()))?;
        f.read(&mut header).unwrap_or(0)
    };
    debug_log!(
        "NBK",
        "Reading '{}' ({} bytes, id='{}')",
        nbk_file.display(),
        file_size_bytes,
        fallback_id
    );

    if header_read >= 16 && &header == SQLITE_MAGIC {
        let staged = stage_sqlite_with_journals(&nbk_file)?;
        parse_sqlite_nbk(
            &staged,
            &nbk_file,
            display_source.unwrap_or_else(|| nbk_file.display().to_string()),
            fallback_id,
            sibling_meta.0.unwrap_or(fallback_title),
            sibling_meta.1,
            modified_label,
            modified_unix_secs,
            file_size_bytes,
        )
    } else {
        // Standalone Binary Ion or raw stroke stream fallback
        let raw_bytes = fs::read(&nbk_file)
            .map_err(|e| format!("Failed to read '{}': {e}", nbk_file.display()))?;
        if find_ion_bvm_offset(&raw_bytes).is_some() {
            parse_standalone_ion_nbk(
                &raw_bytes,
                &nbk_file,
                display_source.unwrap_or_else(|| nbk_file.display().to_string()),
                fallback_id,
                sibling_meta.0.unwrap_or(fallback_title),
                sibling_meta.1,
                modified_label,
                modified_unix_secs,
                file_size_bytes,
            )
        } else {
            Err(format!(
                "File '{}' is not a valid Kindle Scribe notebook (expected SQLite KDF or Binary Ion header)",
                nbk_file.display()
            ))
        }
    }
}

/// Removes Amazon KDF `SQLiteFingerprintWrapper` 1024-byte blocks (`FA 50 0A 5F` at offset 1024 and every +1 MiB).
pub fn unwrap_kdf_fingerprints(mut data: Vec<u8>) -> (Vec<u8>, bool) {
    const FINGERPRINT_OFFSET: usize = 1024;
    const FINGERPRINT_RECORD_LEN: usize = 1024;
    const DATA_STEP: usize = 1024 * 1024;
    const SIG: &[u8; 4] = b"\xFA\x50\x0A\x5F";

    if data.len() < FINGERPRINT_OFFSET + FINGERPRINT_RECORD_LEN
        || &data[FINGERPRINT_OFFSET..FINGERPRINT_OFFSET + 4] != SIG
    {
        return (data, false);
    }

    let mut off = FINGERPRINT_OFFSET;
    let mut unwrapped = false;
    while data.len() >= off + FINGERPRINT_RECORD_LEN && &data[off..off + 4] == SIG {
        data.drain(off..off + FINGERPRINT_RECORD_LEN);
        unwrapped = true;
        off += DATA_STEP;
    }
    (data, unwrapped)
}

/// Copies `nbk` plus any `nbk-journal` / `nbk-wal` into a private writable temporary folder so SQLite can
/// cleanly recover uncommitted journal pages without writing to the Kindle Scribe MTP mount.
fn stage_sqlite_with_journals(nbk_file: &Path) -> Result<PathBuf, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

    let stage_root = std::env::temp_dir().join("kindle_scribe_nbk_stage");
    fs::create_dir_all(&stage_root)
        .map_err(|e| format!("Cannot create temp staging folder: {e}"))?;

    let unique_hash = stable_path_hash(nbk_file);
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let slot_dir = stage_root.join(format!("slot_{unique_hash:016x}_{pid}_{seq}"));
    let _ = fs::remove_dir_all(&slot_dir);
    fs::create_dir_all(&slot_dir)
        .map_err(|e| format!("Cannot create staging slot: {e}"))?;

    let dest_nbk = slot_dir.join("nbk");
    let raw_bytes = fs::read(nbk_file)
        .map_err(|e| format!("Cannot read '{}' for staging: {e}", nbk_file.display()))?;
    let (clean_bytes, stripped_fingerprints) = unwrap_kdf_fingerprints(raw_bytes);
    fs::write(&dest_nbk, &clean_bytes)
        .map_err(|e| format!("Cannot write staged '{}' to temp: {e}", nbk_file.display()))?;

    let mut copied_journals = Vec::new();
    // Only copy companion SQLite rollback journals when the main DB did not use KDF fingerprint wrapping
    if !stripped_fingerprints {
        if let Some(parent) = nbk_file.parent() {
            let base_name = nbk_file
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("nbk");
            for suffix in ["-journal", "-wal", "-shm"] {
                let candidate = parent.join(format!("{base_name}{suffix}"));
                if candidate.is_file() {
                    if fs::copy(&candidate, slot_dir.join(format!("nbk{suffix}"))).is_ok() {
                        copied_journals.push(suffix);
                    }
                }
            }
        }
    }
    debug_log!(
        "NBK",
        "Staged '{}' (kdf_fingerprints_stripped={}, journals={copied_journals:?}, staged_bytes={})",
        nbk_file.display(),
        stripped_fingerprints,
        clean_bytes.len()
    );

    Ok(dest_nbk)
}

#[allow(clippy::too_many_arguments)]
fn parse_sqlite_nbk(
    staged_db: &Path,
    original_nbk: &Path,
    source_display_path: String,
    id: String,
    default_title: String,
    hinted_template: Option<PaperTemplate>,
    modified_label: String,
    modified_unix_secs: u64,
    file_size_bytes: u64,
) -> Result<NotebookDocument, String> {
    let mut diagnostics = NotebookDiagnostics::default();
    let mut tables = Vec::new();
    let mut raw_fragments = Vec::new();
    #[allow(unused_mut)]
    let mut sqlite_err_msg: Option<String> = None;

    // Layer 1: Standard `rusqlite` open (with `PRAGMA writable_schema=ON` fallback on malformed schema)
    #[cfg(feature = "sqlite-bundled")]
    match Connection::open_with_flags(
        staged_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .or_else(|_| {
        Connection::open_with_flags(
            staged_db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    }) {
        Ok(conn) => {
            let mut schema_ok = try_query_sqlite_tables(&conn, &mut tables);
            if schema_ok.is_err() {
                // Retry with writable_schema=ON in case KDF/Scribe sqlite_master has non-standard rows
                let _ = conn.execute_batch(
                    "PRAGMA writable_schema = ON; PRAGMA ignore_check_constraints = ON;",
                );
                tables.clear();
                schema_ok = try_query_sqlite_tables(&conn, &mut tables);
            }

            match schema_ok {
                Ok(()) => {
                    if tables.iter().any(|t| t.eq_ignore_ascii_case("fragments")) {
                        if let Err(e) =
                            load_kdf_fragments_table(&conn, &mut raw_fragments, &mut diagnostics)
                        {
                            diagnostics.warnings.push(e.clone());
                            sqlite_err_msg = Some(e);
                        }
                    }
                    if tables
                        .iter()
                        .any(|t| t.eq_ignore_ascii_case("local_delta_fragments"))
                    {
                        merge_local_delta_fragments(&conn, &mut raw_fragments);
                    }
                    for table in &tables {
                        if !table.eq_ignore_ascii_case("fragments")
                            && !table.starts_with("sqlite_")
                            && !table.eq_ignore_ascii_case("capabilities")
                            && !table.eq_ignore_ascii_case("gc_reachability")
                            && !table.eq_ignore_ascii_case("fragment_properties")
                            && !table.eq_ignore_ascii_case("local_delta_fragments")
                            && !table.eq_ignore_ascii_case("local_action_fragments")
                            && !table.eq_ignore_ascii_case("kfxid_translation")
                        {
                            load_generic_table_blobs(&conn, table, &mut raw_fragments);
                        }
                    }
                }
                Err(e) => {
                    // Even if sqlite_master listing failed, try querying `fragments` directly
                    let _ = conn.execute_batch(
                        "PRAGMA writable_schema = ON; PRAGMA ignore_check_constraints = ON;",
                    );
                    if let Err(fe) =
                        load_kdf_fragments_table(&conn, &mut raw_fragments, &mut diagnostics)
                    {
                        sqlite_err_msg = Some(format!("{e}; direct fragments: {fe}"));
                    } else {
                        tables.push("fragments".to_string());
                    }
                }
            }
        }
        Err(e) => {
            sqlite_err_msg = Some(format!("SQLite error opening notebook: {e}"));
        }
    }

    // Layer 2: Pure-Rust SQLite 3 B-tree page reader fallback (bypasses SQLite C schema parser completely)
    if raw_fragments.is_empty() {
        let raw_bytes = fs::read(staged_db)
            .or_else(|_| fs::read(original_nbk))
            .map_err(|e| format!("Failed reading '{}': {e}", original_nbk.display()))?;

        match read_sqlite_btree_raw(&raw_bytes) {
            Ok(extracted) => {
                if tables.is_empty() {
                    for sch in &extracted.schemas {
                        if sch.obj_type.eq_ignore_ascii_case("table") && !sch.name.is_empty() {
                            tables.push(sch.name.clone());
                        }
                    }
                }
                for (fid, ftype, payload) in extracted.fragments {
                    raw_fragments.push(RawFragment {
                        id: fid,
                        ftype,
                        payload,
                    });
                }
                for (fid, ftype, payload) in extracted.extra_blobs {
                    raw_fragments.push(RawFragment {
                        id: fid,
                        ftype,
                        payload,
                    });
                }
                if !raw_fragments.is_empty() {
                    diagnostics.warnings.push(format!(
                        "Decoded via raw SQLite B-tree reader (page_size={}, pages={})",
                        extracted.page_size, extracted.page_count
                    ));
                }
            }
            Err(e) => {
                diagnostics
                    .warnings
                    .push(format!("Raw SQLite B-tree reader note: {e}"));
            }
        }

        // Layer 3: Scan for embedded Amazon Ion 1.0 streams (`E0 01 00 EA`) directly inside the file
        if raw_fragments.is_empty() {
            let ion_streams = scan_embedded_ion_streams(&raw_bytes);
            if !ion_streams.is_empty() {
                for (idx, (off, blob)) in ion_streams.into_iter().enumerate() {
                    raw_fragments.push(RawFragment {
                        id: format!("ion_stream_{idx}_at_{off}"),
                        ftype: "ion_stream".to_string(),
                        payload: blob,
                    });
                }
                diagnostics.warnings.push(
                    "Recovered embedded Amazon Ion streams directly from file bytes.".to_string(),
                );
            }
        }

        if raw_fragments.is_empty() {
            let diag_hdr = describe_sqlite_page1(&raw_bytes);
            let reason = sqlite_err_msg.unwrap_or_else(|| "no fragments found".to_string());
            return Err(format!(
                "Could not decode SQLite/KDF notebook ({reason}) [{diag_hdr}]"
            ));
        }
    }

    diagnostics.sqlite_tables = tables;
    diagnostics.fragment_count = raw_fragments.len();
    let mut ftype_set = BTreeMap::new();
    for rf in &raw_fragments {
        *ftype_set.entry(rf.ftype.clone()).or_insert(0usize) += 1;
    }
    diagnostics.fragment_types = ftype_set
        .into_iter()
        .map(|(k, v)| format!("{k} ({v})"))
        .collect();

    assemble_notebook_from_fragments(
        raw_fragments,
        original_nbk,
        source_display_path,
        id,
        default_title,
        hinted_template,
        modified_label,
        modified_unix_secs,
        file_size_bytes,
        diagnostics,
    )
}

#[cfg(feature = "sqlite-bundled")]
fn try_query_sqlite_tables(conn: &Connection, tables: &mut Vec<String>) -> Result<(), String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name IS NOT NULL ORDER BY name")
        .map_err(|e| format!("Failed reading sqlite_master: {e}"))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| format!("Failed querying tables: {e}"))?;
    for t in rows.flatten() {
        tables.push(t);
    }
    Ok(())
}

#[cfg(feature = "sqlite-bundled")]
fn load_kdf_fragments_table(
    conn: &Connection,
    out: &mut Vec<RawFragment>,
    diagnostics: &mut NotebookDiagnostics,
) -> Result<(), String> {
    // Inspect columns of `fragments` dynamically
    let mut col_names = Vec::new();
    if let Ok(mut pragma) = conn.prepare("PRAGMA table_info(fragments)") {
        if let Ok(rows) = pragma.query_map([], |r| r.get::<_, String>(1)) {
            for c in rows.flatten() {
                col_names.push(c);
            }
        }
    }

    let id_col = col_names
        .iter()
        .find(|c| c.eq_ignore_ascii_case("id") || c.to_ascii_lowercase().contains("id"))
        .cloned()
        .unwrap_or_else(|| "id".to_string());
    let type_col = col_names
        .iter()
        .find(|c| c.to_ascii_lowercase().contains("type"))
        .cloned()
        .unwrap_or_else(|| "payload_type".to_string());
    let val_col = col_names
        .iter()
        .find(|c| {
            let l = c.to_ascii_lowercase();
            l.contains("value") || l.contains("blob") || l.contains("data") || l == "payload"
        })
        .cloned()
        .unwrap_or_else(|| "payload_value".to_string());

    let query = format!("SELECT \"{id_col}\", \"{type_col}\", \"{val_col}\" FROM fragments");
    let mut stmt = conn
        .prepare(&query)
        .map_err(|e| format!("Failed preparing fragments query: {e}"))?;

    let mut rows = stmt
        .query([])
        .map_err(|e| format!("Failed querying fragments: {e}"))?;
    while let Ok(Some(row)) = rows.next() {
        let id = value_ref_to_string(row.get_ref(0).ok());
        let ftype = value_ref_to_string(row.get_ref(1).ok());
        let payload = match row.get_ref(2) {
            Ok(rusqlite::types::ValueRef::Blob(b)) => b.to_vec(),
            Ok(rusqlite::types::ValueRef::Text(t)) => t.to_vec(),
            _ => Vec::new(),
        };
        if !payload.is_empty() {
            out.push(RawFragment { id, ftype, payload });
        }
    }

    if out.is_empty() {
        diagnostics
            .warnings
            .push("SQLite 'fragments' table was present but contained 0 non-empty rows.".to_string());
    }
    Ok(())
}

#[cfg(feature = "sqlite-bundled")]
fn merge_local_delta_fragments(conn: &Connection, out: &mut Vec<RawFragment>) {
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, payload_type, payload_value, deleted FROM local_delta_fragments",
    ) else {
        return;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return;
    };
    while let Ok(Some(row)) = rows.next() {
        let id = value_ref_to_string(row.get_ref(0).ok());
        if id.is_empty() {
            continue;
        }
        let deleted = row.get::<_, i64>(3).unwrap_or(0);
        out.retain(|rf| rf.id != id);
        if deleted == 0 {
            let ftype = value_ref_to_string(row.get_ref(1).ok());
            let payload = match row.get_ref(2) {
                Ok(rusqlite::types::ValueRef::Blob(b)) => b.to_vec(),
                Ok(rusqlite::types::ValueRef::Text(t)) => t.to_vec(),
                _ => Vec::new(),
            };
            if !payload.is_empty() {
                out.push(RawFragment { id, ftype, payload });
            }
        }
    }
}

#[cfg(feature = "sqlite-bundled")]
fn load_generic_table_blobs(conn: &Connection, table: &str, out: &mut Vec<RawFragment>) {
    let safe_table = table.replace('"', "\"\"");
    let Ok(mut stmt) = conn.prepare(&format!("SELECT * FROM \"{safe_table}\" LIMIT 5000")) else {
        return;
    };
    let col_count = stmt.column_count();
    let Ok(mut rows) = stmt.query([]) else {
        return;
    };
    let mut row_idx = 0usize;
    while let Ok(Some(row)) = rows.next() {
        row_idx += 1;
        let mut row_label = format!("{table}:{row_idx}");
        for c in 0..col_count {
            match row.get_ref(c) {
                Ok(rusqlite::types::ValueRef::Text(t)) => {
                    let s = String::from_utf8_lossy(t);
                    if c == 0 && !s.is_empty() && s.len() < 120 {
                        row_label = s.into_owned();
                    } else if s.len() > 2 && s.len() < 200 {
                        out.push(RawFragment {
                            id: format!("{row_label}:col{c}"),
                            ftype: format!("table:{table}"),
                            payload: t.to_vec(),
                        });
                    }
                }
                Ok(rusqlite::types::ValueRef::Blob(b)) if !b.is_empty() => {
                    out.push(RawFragment {
                        id: row_label.clone(),
                        ftype: format!("table:{table}"),
                        payload: b.to_vec(),
                    });
                }
                _ => {}
            }
        }
    }
}

#[cfg(feature = "sqlite-bundled")]
fn value_ref_to_string(v: Option<rusqlite::types::ValueRef<'_>>) -> String {
    match v {
        Some(rusqlite::types::ValueRef::Text(t)) => String::from_utf8_lossy(t).into_owned(),
        Some(rusqlite::types::ValueRef::Integer(i)) => format!("${i}"),
        Some(rusqlite::types::ValueRef::Blob(b)) => String::from_utf8_lossy(b).into_owned(),
        _ => String::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_standalone_ion_nbk(
    raw_bytes: &[u8],
    original_nbk: &Path,
    source_display_path: String,
    id: String,
    default_title: String,
    hinted_template: Option<PaperTemplate>,
    modified_label: String,
    modified_unix_secs: u64,
    file_size_bytes: u64,
) -> Result<NotebookDocument, String> {
    let mut diagnostics = NotebookDiagnostics::default();
    diagnostics.fragment_count = 1;
    diagnostics.fragment_types.push("ion_stream (1)".to_string());
    let frags = vec![RawFragment {
        id: id.clone(),
        ftype: "ion_stream".to_string(),
        payload: raw_bytes.to_vec(),
    }];
    assemble_notebook_from_fragments(
        frags,
        original_nbk,
        source_display_path,
        id,
        default_title,
        hinted_template,
        modified_label,
        modified_unix_secs,
        file_size_bytes,
        diagnostics,
    )
}

#[derive(Debug, Clone)]
struct DecodedFragment {
    id: String,
    resolved_type: String,
    ion_values: Vec<IonValue>,
    raw_blob: Option<Vec<u8>>,
}

#[allow(clippy::too_many_arguments)]
fn assemble_notebook_from_fragments(
    raw_fragments: Vec<RawFragment>,
    original_nbk: &Path,
    source_display_path: String,
    id: String,
    default_title: String,
    hinted_template: Option<PaperTemplate>,
    modified_label: String,
    modified_unix_secs: u64,
    file_size_bytes: u64,
    mut diagnostics: NotebookDiagnostics,
) -> Result<NotebookDocument, String> {
    let mut symtab = SymbolTable::new_kfx_default();

    // Pass 1: Load `$ion_symbol_table` / `$418` (`bcDocSymbol`) fragments first so all custom Scribe symbols resolve
    for rf in &raw_fragments {
        let ftype_lower = rf.ftype.to_ascii_lowercase();
        let id_lower = rf.id.to_ascii_lowercase();
        let is_symtab = ftype_lower.contains("symbol_table")
            || ftype_lower == "$3"
            || ftype_lower == "$418"
            || ftype_lower.contains("bcdocsymbol")
            || id_lower.contains("symbol_table");
        if is_symtab && find_ion_bvm_offset(&rf.payload).is_some() {
            if let Ok(vals) = parse_ion_stream(&rf.payload, &mut symtab) {
                for v in &vals {
                    // Apply even if unannotated struct when stored in `$ion_symbol_table` fragment row
                    apply_symbol_table_struct(v.unwrap_annotated(), &mut symtab);
                }
            }
        }
    }

    // Pass 2: Parse all Ion fragments and index raw media (`bcRawMedia` / `$417`)
    let mut decoded_fragments = Vec::new();
    let mut raw_media_map: HashMap<String, Vec<u8>> = HashMap::new();
    let mut resource_location_map: HashMap<String, String> = HashMap::new();

    for rf in raw_fragments {
        let resolved_type = resolve_fragment_type_name(&rf.ftype, &symtab);
        let is_raw_media = resolved_type == "bcRawMedia"
            || rf.ftype == "$417"
            || resolved_type.contains("raw_media");

        if is_raw_media && find_ion_bvm_offset(&rf.payload).is_none() {
            diagnostics.raw_blobs_inspected += 1;
            raw_media_map.insert(rf.id.clone(), rf.payload.clone());
            let trimmed_id = resolve_fragment_type_name(&rf.id, &symtab);
            raw_media_map.insert(trimmed_id, rf.payload.clone());
            decoded_fragments.push(DecodedFragment {
                id: rf.id,
                resolved_type,
                ion_values: Vec::new(),
                raw_blob: Some(rf.payload),
            });
        } else if find_ion_bvm_offset(&rf.payload).is_some() {
            match parse_ion_stream(&rf.payload, &mut symtab) {
                Ok(ion_values) => {
                    if is_raw_media {
                        raw_media_map.insert(rf.id.clone(), rf.payload.clone());
                    }
                    decoded_fragments.push(DecodedFragment {
                        id: rf.id,
                        resolved_type,
                        ion_values,
                        raw_blob: None,
                    });
                }
                Err(err) => {
                    diagnostics
                        .warnings
                        .push(format!("Fragment '{}' Ion parse warning: {err}", rf.id));
                    raw_media_map.insert(rf.id.clone(), rf.payload.clone());
                    decoded_fragments.push(DecodedFragment {
                        id: rf.id,
                        resolved_type,
                        ion_values: Vec::new(),
                        raw_blob: Some(rf.payload),
                    });
                }
            }
        } else {
            diagnostics.raw_blobs_inspected += 1;
            raw_media_map.insert(rf.id.clone(), rf.payload.clone());
            decoded_fragments.push(DecodedFragment {
                id: rf.id,
                resolved_type,
                ion_values: Vec::new(),
                raw_blob: Some(rf.payload),
            });
        }
    }

    diagnostics.custom_symbols_count = symtab.custom_symbol_count();

    // Re-resolve fragment types and ids now that all stream-level symbol tables are loaded.
    // In real Kindle Scribe `.nbk` files, SQLite `payload_type` is simply `"blob"`, while the actual
    // KFX fragment type (`section` / `storyline` / `document_data` / `metadata` / `book_metadata`)
    // is stored as the top-level Binary Ion annotation on the fragment payload!
    for df in &mut decoded_fragments {
        df.resolved_type = resolve_fragment_type_name(&df.resolved_type, &symtab);
        if df.resolved_type.eq_ignore_ascii_case("blob")
            || df.resolved_type.eq_ignore_ascii_case("ion_stream")
            || df.resolved_type.is_empty()
        {
            if let Some(IonValue::Annotated(annots, _)) = df.ion_values.first() {
                if let Some(&first_ann) = annots.first() {
                    let ann_name = symtab.resolve(first_ann);
                    if !ann_name.is_empty() {
                        df.resolved_type = ann_name;
                    }
                }
            } else if df.id == "document_data" {
                df.resolved_type = "document_data".to_string();
            } else if df.id == "book_metadata" {
                df.resolved_type = "book_metadata".to_string();
            } else if df.id == "metadata" {
                df.resolved_type = "metadata".to_string();
            }
        }
        let resolved_id = resolve_fragment_type_name(&df.id, &symtab);
        if resolved_id != df.id {
            if let Some(blob) = &df.raw_blob {
                raw_media_map.insert(resolved_id.clone(), blob.clone());
            }
            df.id = resolved_id;
        }
    }

    // Index `external_resource` ($164) mappings: resource_name -> location (`bcRawMedia` id)
    for df in &decoded_fragments {
        if df.resolved_type == "external_resource" || df.resolved_type == "$164" {
            for v in &df.ion_values {
                if let Some((res_name, loc)) = extract_resource_mapping(v, &df.id, &symtab) {
                    resource_location_map.insert(res_name, loc);
                }
            }
        }
    }

    // Extract title & notebook-wide template
    let mut detected_title: Option<String> = None;
    let mut detected_template: Option<PaperTemplate> = hinted_template;
    let mut detected_book_id: Option<String> = None;

    for df in &decoded_fragments {
        if df.resolved_type == "book_metadata"
            || df.resolved_type == "metadata"
            || df.resolved_type == "document_data"
            || df.resolved_type == "$490"
            || df.resolved_type == "$258"
            || df.resolved_type == "$538"
            || df.resolved_type.starts_with("table:")
        {
            for v in &df.ion_values {
                if detected_title.is_none() {
                    detected_title = extract_title_from_ion(v, &symtab);
                }
                if detected_book_id.is_none() {
                    detected_book_id = extract_book_id_from_ion(v, &symtab);
                }
                if detected_template.is_none() {
                    detected_template = extract_template_from_ion(v, &symtab);
                }
            }
        }
    }

    // Also scan remaining Ion fragments for template hints if still unset
    if detected_template.is_none() {
        for df in &decoded_fragments {
            for v in &df.ion_values {
                if let Some(tpl) = extract_template_from_ion(v, &symtab) {
                    detected_template = Some(tpl);
                    break;
                }
            }
            if detected_template.is_some() {
                break;
            }
        }
    }

    // Build lookup maps for storylines and sections
    let mut by_id_and_type: HashMap<String, Vec<&DecodedFragment>> = HashMap::new();
    for df in &decoded_fragments {
        by_id_and_type.entry(df.id.clone()).or_default().push(df);
    }

    // Determine ordered section/page IDs and template-collection IDs from `document_data` / `metadata`
    let mut ordered_section_ids = Vec::new();
    let mut template_section_ids = HashSet::new();
    for target_type in ["document_data", "$538", "metadata", "$258", "container"] {
        for df in &decoded_fragments {
            if df.resolved_type == target_type {
                for v in &df.ion_values {
                    collect_reading_order_sections_filtered(
                        v,
                        &symtab,
                        &mut ordered_section_ids,
                        &mut template_section_ids,
                    );
                }
            }
        }
        if !ordered_section_ids.is_empty() {
            break;
        }
    }

    // Resolve `nmdl.template_id` -> `PaperTemplate` + embedded vector `TemplateGeometry`
    // from template sections (`note_template_collection`)
    let mut template_by_section_id: HashMap<String, PaperTemplate> = HashMap::new();
    let mut embedded_tpl_by_section_id: HashMap<String, (f32, f32, TemplateGeometry)> =
        HashMap::new();
    for df in &decoded_fragments {
        if template_section_ids.contains(&df.id)
            || df.resolved_type == "section"
            || df.resolved_type == "$260"
        {
            for v in &df.ion_values {
                if let Some(tpl) = extract_template_from_ion(v, &symtab) {
                    template_by_section_id.insert(df.id.clone(), tpl);
                }
            }
        }
    }

    let mut pages = Vec::new();
    let mut visited_fragment_ids = HashSet::new();

    // Mark template sections and all storylines they reference as visited so template grid lines
    // never bleed into handwritten page strokes during orphan scanning, and extract their exact
    // vector geometry (`$250` `shape_list`) for 1:1 template rendering.
    for tpl_sec_id in &template_section_ids {
        if let Some(list) = by_id_and_type.get(tpl_sec_id) {
            let mut tpl_refs = Vec::new();
            let mut tpl_w = 1860.0f32;
            let mut tpl_h = 2480.0f32;
            let mut tpl_geom = TemplateGeometry::default();
            for &df in list {
                visited_fragment_ids.insert(format!("{}:{}", df.resolved_type, df.id));
                for v in &df.ion_values {
                    extract_template_geometry_from_ion(
                        v,
                        &symtab,
                        &mut tpl_w,
                        &mut tpl_h,
                        &mut tpl_geom,
                    );
                    collect_referenced_story_and_resource_ids(v, &symtab, &mut tpl_refs);
                }
            }
            let mut seen_tpl_refs = HashSet::new();
            while let Some(ref_id) = tpl_refs.pop() {
                if !seen_tpl_refs.insert(ref_id.clone()) {
                    continue;
                }
                if let Some(targets) = by_id_and_type.get(&ref_id) {
                    for &tdf in targets {
                        visited_fragment_ids.insert(format!("{}:{}", tdf.resolved_type, tdf.id));
                        for tv in &tdf.ion_values {
                            extract_template_geometry_from_ion(
                                tv,
                                &symtab,
                                &mut tpl_w,
                                &mut tpl_h,
                                &mut tpl_geom,
                            );
                            collect_referenced_story_and_resource_ids(tv, &symtab, &mut tpl_refs);
                        }
                    }
                }
            }
            if !tpl_geom.is_empty() {
                embedded_tpl_by_section_id.insert(tpl_sec_id.clone(), (tpl_w, tpl_h, tpl_geom));
            }
        }
    }

    // Reconstruct pages via KFX `section` -> `storyline` / `page_templates` graph
    let mut section_frags: Vec<&DecodedFragment> = Vec::new();
    for sec_id in &ordered_section_ids {
        if let Some(list) = by_id_and_type.get(sec_id) {
            for &df in list {
                if df.resolved_type == "section" || df.resolved_type == "$260" || list.len() == 1 {
                    section_frags.push(df);
                }
            }
        }
    }
    if section_frags.is_empty() {
        for df in &decoded_fragments {
            if (df.resolved_type == "section"
                || df.resolved_type == "$260"
                || df.resolved_type.contains("page"))
                && !template_section_ids.contains(&df.id)
                && df.resolved_type != "page_templates"
            {
                section_frags.push(df);
            }
        }
    }

    let mut used_blobs = HashSet::new();
    for sec_df in section_frags {
        if !visited_fragment_ids.insert(format!("{}:{}", sec_df.resolved_type, sec_df.id)) {
            continue;
        }
        let mut page_w = DEFAULT_PAGE_WIDTH;
        let mut page_h = DEFAULT_PAGE_HEIGHT;
        let mut page_tpl: Option<PaperTemplate> = None;
        let mut page_tpl_id: Option<String> = None;
        let mut pdf_overlay_rect_pct: Option<[f32; 4]> = None;
        let mut page_strokes: Vec<Stroke> = Vec::new();
        let mut referenced_ids: Vec<(String, Option<[f32; 6]>)> = Vec::new();

        for v in &sec_df.ion_values {
            extract_dimensions_from_ion(v, &symtab, &mut page_w, &mut page_h, true);
            if pdf_overlay_rect_pct.is_none() {
                pdf_overlay_rect_pct = extract_section_pdf_rect_pct(v, &symtab);
            }
            if page_tpl_id.is_none() {
                page_tpl_id = extract_template_id_ref(v, &symtab);
            }
            if page_tpl.is_none() {
                page_tpl = extract_template_from_ion(v, &symtab).or_else(|| {
                    page_tpl_id
                        .as_deref()
                        .and_then(|tid| template_by_section_id.get(tid).copied())
                });
            }
            extract_strokes_from_ion_with_xform(
                v,
                &symtab,
                &raw_media_map,
                &resource_location_map,
                &mut used_blobs,
                &mut page_strokes,
                &mut diagnostics,
                None,
            );
            collect_referenced_story_and_resource_ids_with_xform(
                v,
                &symtab,
                None,
                &mut referenced_ids,
            );
        }

        // Follow referenced storylines / stroke layers
        let mut queue = referenced_ids;
        let mut seen_refs = HashSet::new();
        while let Some((ref_id, parent_xform)) = queue.pop() {
            if !seen_refs.insert(ref_id.clone()) {
                continue;
            }
            if let Some(targets) = by_id_and_type.get(&ref_id) {
                for &tdf in targets {
                    visited_fragment_ids.insert(format!("{}:{}", tdf.resolved_type, tdf.id));
                    for tv in &tdf.ion_values {
                        extract_dimensions_from_ion(tv, &symtab, &mut page_w, &mut page_h, false);
                        if page_tpl_id.is_none() {
                            page_tpl_id = extract_template_id_ref(tv, &symtab);
                        }
                        if page_tpl.is_none() {
                            page_tpl = extract_template_from_ion(tv, &symtab).or_else(|| {
                                page_tpl_id
                                    .as_deref()
                                    .and_then(|tid| template_by_section_id.get(tid).copied())
                            });
                        }
                        extract_strokes_from_ion_with_xform(
                            tv,
                            &symtab,
                            &raw_media_map,
                            &resource_location_map,
                            &mut used_blobs,
                            &mut page_strokes,
                            &mut diagnostics,
                            parent_xform,
                        );
                        collect_referenced_story_and_resource_ids_with_xform(
                            tv,
                            &symtab,
                            parent_xform,
                            &mut queue,
                        );
                    }
                    if let Some(blob) = &tdf.raw_blob {
                        if used_blobs.insert(tdf.id.clone()) {
                            decode_binary_strokes(
                                blob,
                                PenTool::Ballpoint,
                                StrokeColor::BLACK,
                                None,
                                &mut symtab,
                                &mut page_strokes,
                                &mut diagnostics,
                            );
                        }
                    }
                }
            } else if let Some(loc) = resource_location_map.get(&ref_id) {
                if let Some(blob) = raw_media_map.get(loc) {
                    if used_blobs.insert(loc.clone()) {
                        decode_binary_strokes(
                            blob,
                            PenTool::Ballpoint,
                            StrokeColor::BLACK,
                            None,
                            &mut symtab,
                            &mut page_strokes,
                            &mut diagnostics,
                        );
                    }
                }
            }
        }

        normalize_page_coordinates(&mut page_w, &mut page_h, &mut page_strokes);
        let embedded_template = page_tpl_id
            .as_deref()
            .and_then(|tid| embedded_tpl_by_section_id.get(tid))
            .map(|(tw, th, raw_geom)| scale_template_geometry(raw_geom, *tw, *th, page_w, page_h));
        pages.push(NotebookPage {
            page_number: pages.len() + 1,
            width: page_w,
            height: page_h,
            template: page_tpl,
            embedded_template,
            pdf_overlay_rect_pct,
            strokes: page_strokes,
        });
    }

    // Fallback pass: ONLY if no pages were found via `reading_orders` / `section` fragments,
    // recover strokes from standalone stroke/ink/storyline/raw_media fragments.
    if pages.is_empty() {
        for df in &decoded_fragments {
            let key = format!("{}:{}", df.resolved_type, df.id);
            if visited_fragment_ids.contains(&key)
                || df.resolved_type.contains("symbol_table")
                || df.resolved_type == "book_metadata"
                || df.resolved_type == "metadata"
                || df.resolved_type == "container"
                || df.resolved_type == "document_data"
            {
                continue;
            }
            let mut frag_strokes = Vec::new();
            for v in &df.ion_values {
                extract_strokes_from_ion(
                    v,
                    &symtab,
                    &raw_media_map,
                    &resource_location_map,
                    &mut used_blobs,
                    &mut frag_strokes,
                    &mut diagnostics,
                );
            }
            if let Some(blob) = &df.raw_blob {
                if !used_blobs.contains(&df.id) {
                    used_blobs.insert(df.id.clone());
                    decode_binary_strokes(
                        blob,
                        PenTool::Ballpoint,
                        StrokeColor::BLACK,
                        None,
                        &mut symtab,
                        &mut frag_strokes,
                        &mut diagnostics,
                    );
                }
            }
            if !frag_strokes.is_empty() {
                let mut pw = DEFAULT_PAGE_WIDTH;
                let mut ph = DEFAULT_PAGE_HEIGHT;
                for v in &df.ion_values {
                    extract_dimensions_from_ion(v, &symtab, &mut pw, &mut ph, true);
                }
                normalize_page_coordinates(&mut pw, &mut ph, &mut frag_strokes);
                pages.push(NotebookPage {
                    page_number: pages.len() + 1,
                    width: pw,
                    height: ph,
                    template: None,
                    embedded_template: None,
                    pdf_overlay_rect_pct: None,
                    strokes: frag_strokes,
                });
            }
        }
    }

    // Ensure every valid notebook has at least 1 page (e.g. a newly created blank/templated notebook on Kindle)
    if pages.is_empty() {
        pages.push(NotebookPage {
            page_number: 1,
            width: DEFAULT_PAGE_WIDTH,
            height: DEFAULT_PAGE_HEIGHT,
            template: detected_template,
            embedded_template: None,
            pdf_overlay_rect_pct: None,
            strokes: Vec::new(),
        });
    }

    let final_template = detected_template
        .or_else(|| pages.iter().find_map(|p| p.template))
        .unwrap_or(PaperTemplate::RuledMedium);

    let hwr_preview = extract_hwr_preview_from_fragments(&decoded_fragments, &symtab);

    let sibling_db_title = lookup_sibling_db_title(original_nbk, &id, detected_book_id.as_deref());
    let saved_name = lookup_saved_notebook_name(&id, detected_book_id.as_deref());
    let folder_name = id.clone();

    let (is_pdf_annotation, mut pdoc_id) =
        detect_pdoc_from_paths(&folder_name, original_nbk, &source_display_path);
    if is_pdf_annotation && pdoc_id.is_none() {
        pdoc_id = detected_book_id.clone();
    }

    let final_title = saved_name
        .or_else(|| detected_title.filter(|t| !t.trim().is_empty()))
        .or(sibling_db_title)
        .unwrap_or_else(|| {
            if modified_unix_secs > 0 && !modified_label.trim().is_empty() {
                modified_label.clone()
            } else {
                default_title
            }
        });

    let total_strokes: usize = pages.iter().map(|p| p.strokes.len()).sum();
    debug_log!(
        "NBK",
        "Decoded '{}' (title='{}', pages={}, strokes={}, tpl={:?}, pdoc={}, custom_symbols={}, fragments={}, warnings={})",
        original_nbk.display(),
        final_title,
        pages.len(),
        total_strokes,
        final_template,
        is_pdf_annotation,
        diagnostics.custom_symbols_count,
        diagnostics.fragment_count,
        diagnostics.warnings.len()
    );

    Ok(NotebookDocument {
        id,
        book_id: detected_book_id,
        title: final_title,
        folder_name,
        is_pdf_annotation,
        pdoc_id,
        attached_pdf_path: None,
        attached_pdf_name: None,
        attached_pdf_remote_uri: None,
        hwr_preview,
        source_display_path,
        local_nbk_path: Some(original_nbk.to_path_buf()),
        template: final_template,
        pages,
        modified_label,
        modified_unix_secs,
        file_size_bytes,
        diagnostics,
    })
}

/// Extracts the `{random_id}` prefix from a Kindle Scribe PDOC folder name such as
/// `{random_id}!!PDOC!!notebook` or `{random_id}!!PDOC`.
pub fn extract_pdoc_id_from_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if !(trimmed.contains("PDOC") || trimmed.to_ascii_uppercase().contains("!!PDOC")) {
        return None;
    }
    let id_part = trimmed
        .split("!!")
        .next()
        .unwrap_or(trimmed)
        .trim();
    if id_part.is_empty() {
        None
    } else {
        Some(id_part.to_string())
    }
}

pub fn detect_pdoc_from_paths(
    folder_name: &str,
    original_nbk: &Path,
    source_display_path: &str,
) -> (bool, Option<String>) {
    if let Some(pid) = extract_pdoc_id_from_name(folder_name) {
        return (true, Some(pid));
    }
    if let Some(fname) = original_nbk.file_name().and_then(|s| s.to_str()) {
        if let Some(pid) = extract_pdoc_id_from_name(fname) {
            return (true, Some(pid));
        }
    }
    if let Some(parent_name) = original_nbk
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
    {
        if let Some(pid) = extract_pdoc_id_from_name(parent_name) {
            return (true, Some(pid));
        }
    }
    // Check the last two path segments of source_display_path (e.g. `<id>!!PDOC!!notebook/nbk`)
    for seg in source_display_path
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .rev()
        .take(2)
    {
        if let Some(pid) = extract_pdoc_id_from_name(seg) {
            return (true, Some(pid));
        }
    }
    let has_pdoc = folder_name.contains("PDOC")
        || folder_name.to_ascii_uppercase().contains("!!PDOC");
    (has_pdoc, None)
}

fn resolve_fragment_type_name(raw: &str, symtab: &SymbolTable) -> String {
    if let Some(num_str) = raw.strip_prefix('$') {
        if let Ok(id) = num_str.parse::<u64>() {
            if let Some(resolved) = symtab.get(id) {
                return resolved.to_string();
            }
        }
    }
    raw.to_string()
}

fn extract_resource_mapping(
    val: &IonValue,
    fallback_name: &str,
    symtab: &SymbolTable,
) -> Option<(String, String)> {
    let fields = val.as_struct_fields()?;
    let mut res_name = None;
    let mut location = None;
    for (fid, fval) in fields {
        let fname = symtab.resolve(*fid);
        if fname == "resource_name" || fname == "$175" || fname == "id" || fname == "name" {
            res_name = fval.as_resolved_string(symtab);
        } else if fname == "location" || fname == "$165" || fname == "raw_media" {
            location = fval.as_resolved_string(symtab);
        }
    }
    let loc = location?;
    Some((res_name.unwrap_or_else(|| fallback_name.to_string()), loc))
}

fn extract_book_id_from_ion(val: &IonValue, symtab: &SymbolTable) -> Option<String> {
    match val.unwrap_annotated() {
        IonValue::Struct(fields) => {
            let mut key_str: Option<&str> = None;
            let mut val_str: Option<&str> = None;
            for (fid, fval) in fields {
                let fname = symtab.resolve(*fid).to_ascii_lowercase();
                if fname == "book_id" {
                    if let Some(s) = fval.as_str(symtab) {
                        let t = s.trim();
                        if !t.is_empty() && !t.starts_with('$') {
                            return Some(t.to_string());
                        }
                    }
                }
                if fname == "key" || fname == "name" || fname == "$492" {
                    key_str = fval.as_str(symtab);
                } else if fname == "value" || fname == "content" || fname == "$307" {
                    val_str = fval.as_str(symtab);
                }
            }
            if let (Some(k), Some(v)) = (key_str, val_str) {
                if k.eq_ignore_ascii_case("book_id") {
                    let t = v.trim();
                    if !t.is_empty() && !t.starts_with('$') {
                        return Some(t.to_string());
                    }
                }
            }
            for (_, fval) in fields {
                if let Some(found) = extract_book_id_from_ion(fval, symtab) {
                    return Some(found);
                }
            }
            None
        }
        IonValue::List(items) | IonValue::Sexp(items) => {
            for item in items {
                if let Some(found) = extract_book_id_from_ion(item, symtab) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_hwr_preview_from_fragments(
    decoded_fragments: &[DecodedFragment],
    symtab: &SymbolTable,
) -> Option<String> {
    // Collect `(top_y, left_x, word)` from `$142` HWR items containing `$749` candidates
    let mut words: Vec<(f32, f32, String)> = Vec::new();
    for df in decoded_fragments {
        if df.resolved_type != "storyline" && df.resolved_type != "$259" {
            continue;
        }
        for v in &df.ion_values {
            collect_hwr_words_from_ion(v, symtab, &mut words);
        }
        if !words.is_empty() {
            // Only extract preview from the first page storyline that has HWR text
            break;
        }
    }
    if words.is_empty() {
        return None;
    }
    words.sort_by(|a, b| {
        let row_a = (a.0 / 280.0).round() as i32;
        let row_b = (b.0 / 280.0).round() as i32;
        row_a
            .cmp(&row_b)
            .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    let mut joined = String::new();
    for (_, _, w) in words.into_iter().take(10) {
        let clean = w.trim();
        if clean.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            if joined.len() + 1 + clean.len() > 64 {
                break;
            }
            joined.push(' ');
        }
        joined.push_str(clean);
    }
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

fn collect_hwr_words_from_ion(
    val: &IonValue,
    symtab: &SymbolTable,
    out: &mut Vec<(f32, f32, String)>,
) {
    match val.unwrap_annotated() {
        IonValue::Struct(fields) => {
            let mut top = 0.0f32;
            let mut left = 0.0f32;
            let mut candidate: Option<String> = None;
            for (fid, fval) in fields {
                let fname = symtab.resolve(*fid);
                if fname == "$58" || fname == "top" {
                    if let Some(n) = fval.as_f64() {
                        top = n as f32;
                    }
                } else if fname == "$59" || fname == "left" {
                    if let Some(n) = fval.as_f64() {
                        left = n as f32;
                    }
                } else if fname == "$749" {
                    if let IonValue::List(items) | IonValue::Sexp(items) = fval.unwrap_annotated() {
                        if let Some(first) = items.first().and_then(|x| x.as_str(symtab)) {
                            let trimmed = first.trim();
                            if !trimmed.is_empty() {
                                candidate = Some(trimmed.to_string());
                            }
                        }
                    }
                }
            }
            if let Some(w) = candidate {
                out.push((top, left, w));
                return;
            }
            for (_, fval) in fields {
                collect_hwr_words_from_ion(fval, symtab, out);
            }
        }
        IonValue::List(items) | IonValue::Sexp(items) => {
            for item in items {
                collect_hwr_words_from_ion(item, symtab, out);
            }
        }
        _ => {}
    }
}

fn extract_title_from_ion(val: &IonValue, symtab: &SymbolTable) -> Option<String> {
    match val.unwrap_annotated() {
        IonValue::Struct(fields) => {
            // Check 2-field `{ key / $492: "title", value / $307: "..." }` pattern in KFX `categorised_metadata`
            let mut key_str: Option<&str> = None;
            let mut val_str: Option<&str> = None;
            for (fid, fval) in fields {
                let fname = symtab.resolve(*fid).to_ascii_lowercase();
                if fname == "title"
                    || fname == "notebook_title"
                    || fname == "notebook_name"
                    || fname == "display_title"
                    || fname == "display_name"
                {
                    if let Some(s) = fval.as_str(symtab) {
                        if is_plausible_title(s) {
                            return Some(s.trim().to_string());
                        }
                    }
                }
                if fname == "key" || fname == "name" || fname == "$492" {
                    key_str = fval.as_str(symtab);
                } else if fname == "value" || fname == "content" || fname == "$307" {
                    val_str = fval.as_str(symtab);
                }
            }
            if let (Some(k), Some(v)) = (key_str, val_str) {
                let kl = k.to_ascii_lowercase();
                if (kl == "title"
                    || kl == "notebook_title"
                    || kl == "notebook_name"
                    || kl == "display_title"
                    || kl == "display_name")
                    && is_plausible_title(v)
                {
                    return Some(v.trim().to_string());
                }
            }
            // Fallback for 2-string structs where symbols weren't mapped to "key"/"value"
            if fields.len() == 2 {
                if let (Some(s0), Some(s1)) = (fields[0].1.as_str(symtab), fields[1].1.as_str(symtab))
                {
                    if s0.eq_ignore_ascii_case("title") && is_plausible_title(s1) {
                        return Some(s1.trim().to_string());
                    }
                    if s1.eq_ignore_ascii_case("title") && is_plausible_title(s0) {
                        return Some(s0.trim().to_string());
                    }
                }
            }
            for (_, fval) in fields {
                if let Some(found) = extract_title_from_ion(fval, symtab) {
                    return Some(found);
                }
            }
            None
        }
        IonValue::List(items) | IonValue::Sexp(items) => {
            for item in items {
                if let Some(found) = extract_title_from_ion(item, symtab) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn is_plausible_title(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.len() <= 160
        && !t.eq_ignore_ascii_case("title")
        && !t.eq_ignore_ascii_case("kindle_title_metadata")
        && !t.starts_with('$')
}

fn extract_template_from_ion(val: &IonValue, symtab: &SymbolTable) -> Option<PaperTemplate> {
    match val.unwrap_annotated() {
        IonValue::Struct(fields) => {
            let mut key_str: Option<&str> = None;
            let mut val_str: Option<&str> = None;
            for (fid, fval) in fields {
                let fname = symtab.resolve(*fid).to_ascii_lowercase();
                if fname.contains("template")
                    || fname.contains("paper")
                    || fname.contains("pattern")
                    || fname == "background_style"
                {
                    if let Some(s) = fval.as_str(symtab) {
                        if let Some(tpl) = PaperTemplate::from_metadata_str(s) {
                            return Some(tpl);
                        }
                    }
                }
                if fname == "key" || fname == "name" {
                    key_str = fval.as_str(symtab);
                } else if fname == "value" {
                    val_str = fval.as_str(symtab);
                }
            }
            if let (Some(k), Some(v)) = (key_str, val_str) {
                let kl = k.to_ascii_lowercase();
                if kl.contains("template") || kl.contains("paper") || kl.contains("layout") {
                    if let Some(tpl) = PaperTemplate::from_metadata_str(v) {
                        return Some(tpl);
                    }
                }
            }
            for (_, fval) in fields {
                if let Some(tpl) = extract_template_from_ion(fval, symtab) {
                    return Some(tpl);
                }
            }
            None
        }
        IonValue::List(items) | IonValue::Sexp(items) => {
            for item in items {
                if let Some(tpl) = extract_template_from_ion(item, symtab) {
                    return Some(tpl);
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_template_id_ref(val: &IonValue, symtab: &SymbolTable) -> Option<String> {
    match val.unwrap_annotated() {
        IonValue::Struct(fields) => {
            for (fid, fval) in fields {
                let fname = symtab.resolve(*fid).to_ascii_lowercase();
                if fname == "nmdl.template_id" || fname == "template_id" {
                    if let Some(s) = fval.as_resolved_string(symtab) {
                        if !s.is_empty() && !s.starts_with('$') {
                            return Some(s);
                        }
                    }
                }
            }
            for (_, fval) in fields {
                if let Some(found) = extract_template_id_ref(fval, symtab) {
                    return Some(found);
                }
            }
            None
        }
        IonValue::List(items) | IonValue::Sexp(items) => {
            for item in items {
                if let Some(found) = extract_template_id_ref(item, symtab) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn collect_reading_order_sections_filtered(
    val: &IonValue,
    symtab: &SymbolTable,
    out_pages: &mut Vec<String>,
    out_templates: &mut HashSet<String>,
) {
    match val.unwrap_annotated() {
        IonValue::Struct(fields) => {
            // Check if this struct is a single reading-order entry (`{ reading_order_name: ..., sections: [...] }`)
            let mut ro_name: Option<String> = None;
            let mut ro_sections: Option<Vec<String>> = None;
            for (fid, fval) in fields {
                let fname = symtab.resolve(*fid);
                if fname == "reading_order_name" || fname == "$178" {
                    ro_name = fval.as_resolved_string(symtab);
                } else if fname == "sections" || fname == "$170" || fname == "$171" || fname == "pages" {
                    if let Some(seq) = fval.as_seq() {
                        let mut list = Vec::new();
                        for item in seq {
                            if let Some(s) = item.as_resolved_string(symtab) {
                                list.push(s);
                            }
                        }
                        if !list.is_empty() {
                            ro_sections = Some(list);
                        }
                    }
                }
            }
            if let Some(secs) = ro_sections {
                if ro_name.as_deref() == Some("note_template_collection") {
                    for s in secs {
                        out_templates.insert(s);
                    }
                } else {
                    for s in secs {
                        if !out_pages.contains(&s) {
                            out_pages.push(s);
                        }
                    }
                }
                return;
            }
            for (_, fval) in fields {
                collect_reading_order_sections_filtered(fval, symtab, out_pages, out_templates);
            }
        }
        IonValue::List(items) | IonValue::Sexp(items) => {
            for item in items {
                collect_reading_order_sections_filtered(item, symtab, out_pages, out_templates);
            }
        }
        _ => {}
    }
}

fn collect_referenced_story_and_resource_ids(
    val: &IonValue,
    symtab: &SymbolTable,
    out: &mut Vec<String>,
) {
    let mut pairs = Vec::new();
    collect_referenced_story_and_resource_ids_with_xform(val, symtab, None, &mut pairs);
    for (id, _) in pairs {
        out.push(id);
    }
}

fn extract_affine_transform(fields: &[(u64, IonValue)], symtab: &SymbolTable) -> Option<[f32; 6]> {
    for (fid, fval) in fields {
        let fname = symtab.resolve(*fid).to_ascii_lowercase();
        if fname == "transform" || fname == "$98" {
            if let Some(seq) = fval.as_seq() {
                let nums: Vec<f32> = seq
                    .iter()
                    .filter_map(|v| v.as_f64().map(|n| n as f32))
                    .collect();
                if nums.len() == 6 {
                    return Some([nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]]);
                }
            }
        }
    }
    None
}

fn compose_opt_affine(
    parent: Option<[f32; 6]>,
    local: Option<[f32; 6]>,
) -> Option<[f32; 6]> {
    match (parent, local) {
        (None, None) => None,
        (Some(p), None) => Some(p),
        (None, Some(l)) => Some(l),
        (Some(p), Some(l)) => Some([
            p[0] * l[0] + p[2] * l[1],
            p[1] * l[0] + p[3] * l[1],
            p[0] * l[2] + p[2] * l[3],
            p[1] * l[2] + p[3] * l[3],
            p[0] * l[4] + p[2] * l[5] + p[4],
            p[1] * l[4] + p[3] * l[5] + p[5],
        ]),
    }
}

fn apply_affine_point(m: [f32; 6], x: f32, y: f32) -> (f32, f32) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

fn affine_scale_factor(m: [f32; 6]) -> f32 {
    let sx = m[0].hypot(m[1]);
    let sy = m[2].hypot(m[3]);
    ((sx + sy) * 0.5).max(0.05)
}

fn collect_referenced_story_and_resource_ids_with_xform(
    val: &IonValue,
    symtab: &SymbolTable,
    parent_xform: Option<[f32; 6]>,
    out: &mut Vec<(String, Option<[f32; 6]>)>,
) {
    match val.unwrap_annotated() {
        IonValue::Struct(fields) => {
            let cur_xform = compose_opt_affine(parent_xform, extract_affine_transform(fields, symtab));
            for (fid, fval) in fields {
                let fname = symtab.resolve(*fid).to_ascii_lowercase();
                if fname == "story_name"
                    || fname == "$176"
                    || fname == "resource_name"
                    || fname == "$175"
                    || fname == "location"
                    || fname == "$165"
                    || fname.contains("stroke_ref")
                    || fname.contains("layer")
                    || fname.contains("ink_ref")
                {
                    if let Some(s) = fval.as_resolved_string(symtab) {
                        out.push((s, cur_xform));
                    } else if let Some(seq) = fval.as_seq() {
                        for item in seq {
                            if let Some(s) = item.as_resolved_string(symtab) {
                                out.push((s, cur_xform));
                            }
                        }
                    }
                } else {
                    collect_referenced_story_and_resource_ids_with_xform(
                        fval,
                        symtab,
                        cur_xform,
                        out,
                    );
                }
            }
        }
        IonValue::List(items) | IonValue::Sexp(items) => {
            for item in items {
                collect_referenced_story_and_resource_ids_with_xform(
                    item,
                    symtab,
                    parent_xform,
                    out,
                );
            }
        }
        _ => {}
    }
}

fn extract_percent_unit_value(val: &IonValue, symtab: &SymbolTable) -> Option<f32> {
    let fields = val.as_struct_fields()?;
    let mut num: Option<f32> = None;
    let mut is_pct = false;
    for (fid, fval) in fields {
        let fname = symtab.resolve(*fid);
        if fname == "value" || fname == "$307" {
            num = fval.as_f64().map(|v| v as f32);
        } else if fname == "unit" || fname == "$306" {
            if let Some(u) = fval.as_resolved_string(symtab) {
                if u == "$314" || u == "%" || u.eq_ignore_ascii_case("percent") {
                    is_pct = true;
                }
            }
        }
    }
    if is_pct {
        num
    } else {
        None
    }
}

fn extract_section_pdf_rect_pct(val: &IonValue, symtab: &SymbolTable) -> Option<[f32; 4]> {
    let fields = val.as_struct_fields()?;
    let mut left: Option<f32> = None;
    let mut top: Option<f32> = None;
    let mut width: Option<f32> = None;
    let mut height: Option<f32> = None;
    for (fid, fval) in fields {
        let fname = symtab.resolve(*fid).to_ascii_lowercase();
        if fname == "left" || fname == "$59" {
            left = extract_percent_unit_value(fval, symtab);
        } else if fname == "top" || fname == "$58" {
            top = extract_percent_unit_value(fval, symtab);
        } else if fname == "width" || fname == "$56" {
            width = extract_percent_unit_value(fval, symtab);
        } else if fname == "height" || fname == "$57" {
            height = extract_percent_unit_value(fval, symtab);
        }
    }
    match (left, top, width, height) {
        (Some(l), Some(t), Some(w), Some(h)) if w > 5.0 && h > 5.0 => Some([l, t, w, h]),
        _ => None,
    }
}

fn extract_dimensions_from_ion(
    val: &IonValue,
    symtab: &SymbolTable,
    width: &mut f32,
    height: &mut f32,
    allow_generic_box_dims: bool,
) {
    if let Some(fields) = val.as_struct_fields() {
        let mut canvas_w: Option<f32> = None;
        let mut canvas_h: Option<f32> = None;
        let mut local_w: Option<f32> = None;
        let mut local_h: Option<f32> = None;
        let mut is_child_shape_or_stroke = false;

        for (fid, fval) in fields {
            let fname = symtab.resolve(*fid).to_ascii_lowercase();
            if fname == "type" || fname == "$159" || fname == "nmdl.type" {
                if let Some(t) = fval.as_str(symtab) {
                    let tl = t.to_ascii_lowercase();
                    if tl == "$272"
                        || tl == "shape_container"
                        || tl == "rectangle"
                        || tl == "ellipse"
                        || tl == "line"
                        || tl == "polygon"
                        || tl == "polyline"
                        || tl == "nmdl.stroke"
                    {
                        is_child_shape_or_stroke = true;
                    }
                }
            } else if fname == "shape_list"
                || fname == "$250"
                || fname == "shape_dimensions"
                || fname == "nmdl.stroke_points"
                || fname == "nmdl.stroke_bounds"
                || fname == "path_points"
                || fname == "$249"
            {
                is_child_shape_or_stroke = true;
            }
        }

        for (fid, fval) in fields {
            let fname = symtab.resolve(*fid).to_ascii_lowercase();
            if fname == "nmdl.canvas_width" || fname == "canvas_width" || fname == "page_width" {
                canvas_w = extract_numeric_dimension(fval, symtab);
            } else if fname == "nmdl.canvas_height"
                || fname == "canvas_height"
                || fname == "page_height"
            {
                canvas_h = extract_numeric_dimension(fval, symtab);
            } else if (fname == "width" || fname == "max_width" || fname == "$56")
                && allow_generic_box_dims
                && !is_child_shape_or_stroke
            {
                local_w = extract_numeric_dimension(fval, symtab);
            } else if (fname == "height" || fname == "max_height" || fname == "$57")
                && allow_generic_box_dims
                && !is_child_shape_or_stroke
            {
                local_h = extract_numeric_dimension(fval, symtab);
            } else if fname != "content_list"
                && fname != "$146"
                && fname != "shape_list"
                && fname != "$250"
                && fname != "shape_dimensions"
            {
                extract_dimensions_from_ion(fval, symtab, width, height, allow_generic_box_dims);
            }
        }
        if let (Some(w), Some(h)) = (canvas_w, canvas_h) {
            if w > 1000.0 && h > 1000.0 {
                *width = w;
                *height = h;
                return;
            }
        }
        if allow_generic_box_dims && !is_child_shape_or_stroke {
            if let (Some(w), Some(h)) = (local_w, local_h) {
                if w > 1000.0 && h > 1000.0 {
                    *width = w;
                    *height = h;
                }
            }
        }
    } else if let Some(seq) = val.as_seq() {
        for item in seq {
            extract_dimensions_from_ion(item, symtab, width, height, allow_generic_box_dims);
        }
    }
}

fn extract_numeric_dimension(val: &IonValue, symtab: &SymbolTable) -> Option<f32> {
    if let Some(f) = val.as_f64() {
        return Some(f as f32);
    }
    // KFX unit-valued dimension `{ value: 16682, unit: px }`
    if let Some(fields) = val.as_struct_fields() {
        for (fid, fval) in fields {
            let fname = symtab.resolve(*fid);
            if fname == "value" || fname == "$307" {
                if let Some(f) = fval.as_f64() {
                    return Some(f as f32);
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn extract_strokes_from_ion(
    val: &IonValue,
    symtab: &SymbolTable,
    raw_media_map: &HashMap<String, Vec<u8>>,
    resource_location_map: &HashMap<String, String>,
    used_blobs: &mut HashSet<String>,
    out_strokes: &mut Vec<Stroke>,
    diagnostics: &mut NotebookDiagnostics,
) {
    extract_strokes_from_ion_with_xform(
        val,
        symtab,
        raw_media_map,
        resource_location_map,
        used_blobs,
        out_strokes,
        diagnostics,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
fn extract_strokes_from_ion_with_xform(
    val: &IonValue,
    symtab: &SymbolTable,
    raw_media_map: &HashMap<String, Vec<u8>>,
    resource_location_map: &HashMap<String, String>,
    used_blobs: &mut HashSet<String>,
    out_strokes: &mut Vec<Stroke>,
    diagnostics: &mut NotebookDiagnostics,
    parent_xform: Option<[f32; 6]>,
) {
    match val.unwrap_annotated() {
        IonValue::Struct(fields) => {
            if let Some(nmdl_stroke) = try_parse_nmdl_stroke_struct(fields, symtab, parent_xform) {
                if !nmdl_stroke.points.is_empty() {
                    out_strokes.push(nmdl_stroke);
                }
                return;
            }
            if try_parse_shape_container(fields, symtab, out_strokes, parent_xform) {
                return;
            }
            if let Some(stroke) = try_parse_ion_stroke_struct(
                fields,
                symtab,
                raw_media_map,
                resource_location_map,
                used_blobs,
                out_strokes,
                diagnostics,
            ) {
                if !stroke.points.is_empty() {
                    out_strokes.push(stroke);
                }
                return;
            }
            let cur_xform =
                compose_opt_affine(parent_xform, extract_affine_transform(fields, symtab));
            for (_, fval) in fields {
                extract_strokes_from_ion_with_xform(
                    fval,
                    symtab,
                    raw_media_map,
                    resource_location_map,
                    used_blobs,
                    out_strokes,
                    diagnostics,
                    cur_xform,
                );
            }
        }
        IonValue::List(items) | IonValue::Sexp(items) => {
            for item in items {
                extract_strokes_from_ion_with_xform(
                    item,
                    symtab,
                    raw_media_map,
                    resource_location_map,
                    used_blobs,
                    out_strokes,
                    diagnostics,
                    parent_xform,
                );
            }
        }
        _ => {}
    }
}

/// Decodes Kindle Scribe `nmdl.stroke` structs (`nmdl.stroke_points` + `nmdl.stroke_bounds` + `transform`).
fn try_parse_nmdl_stroke_struct(
    fields: &[(u64, IonValue)],
    symtab: &SymbolTable,
    parent_xform: Option<[f32; 6]>,
) -> Option<Stroke> {
    let mut is_nmdl_stroke = false;
    let mut brush_type: Option<i64> = None;
    let mut color_int: Option<i64> = None;
    let mut thickness: Option<f32> = None;
    let mut bounds: Option<[f32; 4]> = None;
    let mut local_xform: Option<[f32; 6]> = None;
    let mut stroke_points_fields: Option<&[(u64, IonValue)]> = None;

    for (fid, fval) in fields {
        let fname = symtab.resolve(*fid).to_ascii_lowercase();
        if fname == "nmdl.type" {
            if fval.as_str(symtab) == Some("nmdl.stroke") {
                is_nmdl_stroke = true;
            }
        } else if fname == "nmdl.brush_type" {
            brush_type = fval.as_i64();
        } else if fname == "nmdl.color" {
            color_int = fval.as_i64();
        } else if fname == "nmdl.thickness" {
            thickness = fval.as_f64().map(|v| v as f32);
        } else if fname == "nmdl.stroke_bounds" {
            if let Some(seq) = fval.as_seq() {
                if seq.len() >= 2 {
                    let x0 = seq[0].as_f64().unwrap_or(0.0) as f32;
                    let y0 = seq[1].as_f64().unwrap_or(0.0) as f32;
                    let x1 = seq.get(2).and_then(|v| v.as_f64()).unwrap_or(x0 as f64) as f32;
                    let y1 = seq.get(3).and_then(|v| v.as_f64()).unwrap_or(y0 as f64) as f32;
                    bounds = Some([x0, y0, x1, y1]);
                }
            }
        } else if fname == "transform" || fname == "$98" {
            if let Some(seq) = fval.as_seq() {
                let nums: Vec<f32> = seq
                    .iter()
                    .filter_map(|v| v.as_f64().map(|n| n as f32))
                    .collect();
                if nums.len() == 6 {
                    local_xform = Some([nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]]);
                }
            }
        } else if fname == "nmdl.stroke_points" {
            stroke_points_fields = fval.as_struct_fields();
        }
    }

    let sp_fields = stroke_points_fields?;
    if !is_nmdl_stroke && bounds.is_none() {
        return None;
    }

    let mut num_points: Option<usize> = None;
    let mut pos_x_blob: Option<&[u8]> = None;
    let mut pos_y_blob: Option<&[u8]> = None;
    let mut pressure_blob: Option<&[u8]> = None;
    let mut thickness_adj_blob: Option<&[u8]> = None;

    for (fid, fval) in sp_fields {
        let fname = symtab.resolve(*fid).to_ascii_lowercase();
        if fname == "nmdl.num_points" {
            num_points = fval.as_i64().and_then(|n| usize::try_from(n).ok());
        } else if fname == "nmdl.position_x" {
            pos_x_blob = fval.as_blob();
        } else if fname == "nmdl.position_y" {
            pos_y_blob = fval.as_blob();
        } else if fname == "nmdl.pressure" {
            pressure_blob = fval.as_blob();
        } else if fname == "nmdl.thickness_adjust_factor" {
            thickness_adj_blob = fval.as_blob();
        }
    }

    let xs = decode_nmdl_stroke_values(pos_x_blob?, num_points)?;
    let ys = decode_nmdl_stroke_values(pos_y_blob?, num_points)?;
    let count = xs.len().min(ys.len());
    if count == 0 {
        return None;
    }

    let pressures = pressure_blob.and_then(|b| decode_nmdl_stroke_values(b, num_points));
    let thick_adj = thickness_adj_blob.and_then(|b| decode_nmdl_stroke_values(b, num_points));

    // Map Kindle Scribe `nmdl.brush_type` codes:
    // 0 = pen (legacy), 1 = highlighter, 5 = pencil, 6 = fountain pen, 7 = marker / fineliner pen
    let tool = match brush_type.unwrap_or(0) {
        1 => PenTool::Highlighter,
        5 => PenTool::Pencil,
        6 => PenTool::FountainPen,
        7 => {
            // Brush type 7 is used for both Marker and Pen in newer firmware;
            // wide strokes (>120 canvas units = >3.4pt) render with marker feel, thinner as ballpoint.
            if thickness.unwrap_or(0.0) > 120.0 {
                PenTool::Marker
            } else {
                PenTool::Ballpoint
            }
        }
        _ => PenTool::Ballpoint,
    };

    let color = match color_int {
        Some(c) if c != 0 => StrokeColor::from_argb_or_rgb(c, tool),
        // Kindle Scribe E-Ink marker/highlighter defaults to neutral grey (rendered at 20% opacity)
        _ => StrokeColor::BLACK,
    };

    let combined_xform = compose_opt_affine(parent_xform, local_xform);
    let xform_scale = combined_xform.map(affine_scale_factor).unwrap_or(1.0);

    let width = match thickness {
        Some(w) if w > 5.0 => w * xform_scale,
        Some(w) if w > 0.0 => w * 35.0 * xform_scale,
        _ => tool.preset_canvas_width(2) * xform_scale,
    };

    let [bx, by, _, _] = bounds.unwrap_or([0.0, 0.0, 0.0, 0.0]);
    let mut points = Vec::with_capacity(count);
    for i in 0..count {
        let raw_x = bx + xs[i] as f32;
        let raw_y = by + ys[i] as f32;
        let (x, y) = if let Some(m) = combined_xform {
            apply_affine_point(m, raw_x, raw_y)
        } else {
            (raw_x, raw_y)
        };
        let p_norm = if let Some(ref pr) = pressures {
            let v = pr.get(i).copied().unwrap_or(2048) as f32;
            if v > 0.0 {
                (v / 4096.0).clamp(0.15, 1.0)
            } else {
                0.75
            }
        } else if let Some(ref ta) = thick_adj {
            let v = ta.get(i).copied().unwrap_or(100) as f32;
            (v / 100.0).clamp(0.25, 1.0)
        } else {
            0.75
        };
        points.push(StrokePoint {
            x,
            y,
            pressure: p_norm,
        });
    }

    // Preserve exact per-point width modulation from `nmdl.thickness_adjust_factor` (percentage of `nmdl.thickness`)
    // whenever the brush varies thickness (e.g. Fountain Pen `brush_type = 6` ranges ~33%..211%).
    let width_factors = if let Some(ref ta) = thick_adj {
        let has_variation = ta.iter().any(|&v| v > 0 && (v - 100).abs() > 4);
        if has_variation && count >= 2 {
            let mut wf = Vec::with_capacity(count);
            for i in 0..count {
                let mut raw = ta.get(i).copied().unwrap_or(100);
                // Scribe writes `0` at point 0 of calligraphic strokes; interpolate from point 1
                if i == 0 && raw <= 0 {
                    raw = ta.get(1).copied().filter(|&x| x > 0).unwrap_or(50);
                } else if raw <= 0 {
                    raw = 35;
                }
                wf.push((raw as f32 / 100.0).clamp(0.20, 3.0));
            }
            wf
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    Some(Stroke {
        tool,
        color,
        width,
        opacity: if tool == PenTool::Highlighter {
            Some(0.2)
        } else {
            None
        },
        width_factors,
        points,
    })
}

/// Decodes Kindle Scribe `nmdl.stroke_points` binary arrays (`0x01 0x01` + `u32` count +
/// packed 4-bit nibble instructions + variable-length unsigned deltas + double-delta integration).
pub fn decode_nmdl_stroke_values(blob: &[u8], expected_count: Option<usize>) -> Option<Vec<i64>> {
    if blob.len() < 6 || blob[0] != 0x01 || blob[1] != 0x01 {
        return None;
    }
    let num_vals = u32::from_le_bytes([blob[2], blob[3], blob[4], blob[5]]) as usize;
    if let Some(exp) = expected_count {
        if exp != num_vals {
            return None;
        }
    }
    if num_vals == 0 {
        return Some(Vec::new());
    }

    let instr_bytes = (num_vals + 1) / 2;
    let instr_start = 6;
    let data_start = instr_start + instr_bytes;
    if blob.len() < data_start {
        return None;
    }

    let mut pos = data_start;
    let mut values = Vec::with_capacity(num_vals);
    let mut change: i64 = 0;
    let mut value: i64 = 0;

    for i in 0..num_vals {
        let b = blob[instr_start + i / 2];
        let instr = if i % 2 == 0 { b >> 4 } else { b & 0x0F };
        let n = (instr & 3) as i64;
        let mut inc: i64 = if (instr & 4) != 0 {
            n
        } else {
            match n {
                0 => 0,
                1 => {
                    if pos >= blob.len() {
                        return None;
                    }
                    let v = blob[pos] as i64;
                    pos += 1;
                    v
                }
                2 => {
                    if pos + 2 > blob.len() {
                        return None;
                    }
                    let v = u16::from_le_bytes([blob[pos], blob[pos + 1]]) as i64;
                    pos += 2;
                    v
                }
                3 => {
                    if pos + 3 > blob.len() {
                        return None;
                    }
                    let v = (blob[pos] as i64)
                        + ((u16::from_le_bytes([blob[pos + 1], blob[pos + 2]]) as i64) << 8);
                    pos += 3;
                    v
                }
                _ => 0,
            }
        };
        if (instr & 8) != 0 {
            inc = -inc;
        }
        if i == 0 {
            change = 0;
            value = inc;
        } else {
            change += inc;
            value += change;
        }
        values.push(value);
    }

    Some(values)
}

struct DecodedShapePolyline {
    color: StrokeColor,
    width: f32,
    opacity: Option<f32>,
    points: Vec<(f32, f32)>,
}

fn decode_kfx_path_points(path_nums: &[f32]) -> Vec<Vec<(f32, f32)>> {
    let mut subpaths: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut cur: Vec<(f32, f32)> = Vec::new();
    let mut i = 0usize;
    while i < path_nums.len() {
        let op = path_nums[i].round() as i32;
        i += 1;
        match op {
            // 0 = M (x, y)
            0 => {
                if i + 2 > path_nums.len() {
                    break;
                }
                if cur.len() >= 2 {
                    subpaths.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
                cur.push((path_nums[i], path_nums[i + 1]));
                i += 2;
            }
            // 1 = L (x, y)
            1 => {
                if i + 2 > path_nums.len() {
                    break;
                }
                cur.push((path_nums[i], path_nums[i + 1]));
                i += 2;
            }
            // 2 = Q (cx, cy, x, y)
            2 => {
                if i + 4 > path_nums.len() {
                    break;
                }
                let (x0, y0) = cur.last().copied().unwrap_or((path_nums[i], path_nums[i + 1]));
                let (cx, cy) = (path_nums[i], path_nums[i + 1]);
                let (x1, y1) = (path_nums[i + 2], path_nums[i + 3]);
                for step in 1..=8 {
                    let t = (step as f32) / 8.0;
                    let mt = 1.0 - t;
                    let px = mt * mt * x0 + 2.0 * mt * t * cx + t * t * x1;
                    let py = mt * mt * y0 + 2.0 * mt * t * cy + t * t * y1;
                    cur.push((px, py));
                }
                i += 4;
            }
            // 3 = C (c1x, c1y, c2x, c2y, x, y)
            3 => {
                if i + 6 > path_nums.len() {
                    break;
                }
                let (x0, y0) = cur.last().copied().unwrap_or((path_nums[i], path_nums[i + 1]));
                let (c1x, c1y) = (path_nums[i], path_nums[i + 1]);
                let (c2x, c2y) = (path_nums[i + 2], path_nums[i + 3]);
                let (x1, y1) = (path_nums[i + 4], path_nums[i + 5]);
                for step in 1..=12 {
                    let t = (step as f32) / 12.0;
                    let mt = 1.0 - t;
                    let px = mt * mt * mt * x0
                        + 3.0 * mt * mt * t * c1x
                        + 3.0 * mt * t * t * c2x
                        + t * t * t * x1;
                    let py = mt * mt * mt * y0
                        + 3.0 * mt * mt * t * c1y
                        + 3.0 * mt * t * t * c2y
                        + t * t * t * y1;
                    cur.push((px, py));
                }
                i += 6;
            }
            // 4 = Z (close path)
            4 => {
                if cur.len() >= 3 {
                    let first = cur[0];
                    if let Some(&last) = cur.last() {
                        if (last.0 - first.0).abs() > 0.01 || (last.1 - first.1).abs() > 0.01 {
                            cur.push(first);
                        }
                    }
                }
                if cur.len() >= 2 {
                    subpaths.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            }
            _ => {
                // Unknown opcode: if remaining count is divisible by 3, step safely
                if i + 2 <= path_nums.len() {
                    i += 2;
                } else {
                    break;
                }
            }
        }
    }
    if cur.len() >= 2 {
        subpaths.push(cur);
    }
    subpaths
}

fn decode_shape_dimensions(
    shape_type: &str,
    dims: &[(u64, IonValue)],
    container_w: Option<f32>,
    container_h: Option<f32>,
    symtab: &SymbolTable,
) -> Vec<Vec<(f32, f32)>> {
    let mut x = 0.0f32;
    let mut y = 0.0f32;
    let mut w = container_w.unwrap_or(0.0);
    let mut h = container_h.unwrap_or(0.0);
    let mut cx: Option<f32> = None;
    let mut cy: Option<f32> = None;
    let mut rx: Option<f32> = None;
    let mut ry: Option<f32> = None;
    let mut start_x: Option<f32> = None;
    let mut start_y: Option<f32> = None;
    let mut end_x: Option<f32> = None;
    let mut end_y: Option<f32> = None;
    let mut vertices: Vec<(f32, f32)> = Vec::new();

    for (fid, fval) in dims {
        let fname = symtab.resolve(*fid).to_ascii_lowercase();
        if fname == "x" {
            if let Some(v) = extract_numeric_dimension(fval, symtab) {
                x = v;
            }
        } else if fname == "y" {
            if let Some(v) = extract_numeric_dimension(fval, symtab) {
                y = v;
            }
        } else if fname == "width" || fname == "$56" || fname == "box_width" || fname == "$66" {
            if let Some(v) = extract_numeric_dimension(fval, symtab) {
                w = v;
            }
        } else if fname == "height" || fname == "$57" || fname == "box_height" || fname == "$67" {
            if let Some(v) = extract_numeric_dimension(fval, symtab) {
                h = v;
            }
        } else if fname == "cx" {
            cx = extract_numeric_dimension(fval, symtab);
        } else if fname == "cy" {
            cy = extract_numeric_dimension(fval, symtab);
        } else if fname == "radius_x" {
            rx = extract_numeric_dimension(fval, symtab);
        } else if fname == "radius_y" {
            ry = extract_numeric_dimension(fval, symtab);
        } else if fname == "start_x" {
            start_x = extract_numeric_dimension(fval, symtab);
        } else if fname == "start_y" {
            start_y = extract_numeric_dimension(fval, symtab);
        } else if fname == "end_x" {
            end_x = extract_numeric_dimension(fval, symtab);
        } else if fname == "end_y" {
            end_y = extract_numeric_dimension(fval, symtab);
        } else if fname == "vertex_list" {
            if let Some(seq) = fval.as_seq() {
                if !seq.is_empty() && seq[0].as_seq().is_some() {
                    for item in seq {
                        if let Some(pair) = item.as_seq() {
                            if pair.len() >= 2 {
                                if let (Some(px), Some(py)) = (pair[0].as_f64(), pair[1].as_f64()) {
                                    vertices.push((px as f32, py as f32));
                                }
                            }
                        }
                    }
                } else if seq.len() >= 4 && seq.len() % 2 == 0 {
                    for pair in seq.chunks_exact(2) {
                        if let (Some(px), Some(py)) = (pair[0].as_f64(), pair[1].as_f64()) {
                            vertices.push((px as f32, py as f32));
                        }
                    }
                }
            }
        }
    }

    let st = shape_type.to_ascii_lowercase();
    if st == "rectangle" || st == "rect" {
        if w > 0.0 || h > 0.0 {
            return vec![vec![
                (x, y),
                (x + w, y),
                (x + w, y + h),
                (x, y + h),
                (x, y),
            ]];
        }
    } else if st == "ellipse" || st == "circle" {
        let ecx = cx.unwrap_or(x + w * 0.5);
        let ecy = cy.unwrap_or(y + h * 0.5);
        let erx = rx.unwrap_or(w * 0.5);
        let ery = ry.unwrap_or(h * 0.5);
        if erx > 0.0 || ery > 0.0 {
            let segs = 48usize;
            let mut pts = Vec::with_capacity(segs + 1);
            for k in 0..=segs {
                let theta = (k as f32) * std::f32::consts::TAU / (segs as f32);
                pts.push((ecx + erx * theta.cos(), ecy + ery * theta.sin()));
            }
            return vec![pts];
        }
    } else if st == "line" {
        if let (Some(x0), Some(y0), Some(x1), Some(y1)) = (start_x, start_y, end_x, end_y) {
            return vec![vec![(x0, y0), (x1, y1)]];
        }
    } else if st == "polygon" || st == "polyline" {
        if vertices.len() >= 2 {
            if st == "polygon" {
                let first = vertices[0];
                if let Some(&last) = vertices.last() {
                    if (last.0 - first.0).abs() > 0.01 || (last.1 - first.1).abs() > 0.01 {
                        vertices.push(first);
                    }
                }
            }
            return vec![vertices];
        }
    } else if !vertices.is_empty() {
        return vec![vertices];
    } else if let (Some(x0), Some(y0), Some(x1), Some(y1)) = (start_x, start_y, end_x, end_y) {
        return vec![vec![(x0, y0), (x1, y1)]];
    }

    Vec::new()
}

fn decode_shape_container_polylines(
    fields: &[(u64, IonValue)],
    symtab: &SymbolTable,
) -> Option<Vec<DecodedShapePolyline>> {
    let mut left = 0.0f32;
    let mut top = 0.0f32;
    let mut box_w: Option<f32> = None;
    let mut box_h: Option<f32> = None;
    let mut transform: Option<[f32; 6]> = None;
    let mut shape_list: Option<&[IonValue]> = None;

    for (fid, fval) in fields {
        let fname = symtab.resolve(*fid).to_ascii_lowercase();
        if fname == "left" || fname == "$59" {
            if let Some(v) = extract_numeric_dimension(fval, symtab) {
                left = v;
            }
        } else if fname == "top" || fname == "$58" {
            if let Some(v) = extract_numeric_dimension(fval, symtab) {
                top = v;
            }
        } else if fname == "width" || fname == "$56" || fname == "box_width" || fname == "$66" {
            if let Some(v) = extract_numeric_dimension(fval, symtab) {
                box_w = Some(v);
            }
        } else if fname == "height" || fname == "$57" || fname == "box_height" || fname == "$67" {
            if let Some(v) = extract_numeric_dimension(fval, symtab) {
                box_h = Some(v);
            }
        } else if fname == "transform" || fname == "$98" {
            if let Some(seq) = fval.as_seq() {
                let nums: Vec<f32> = seq.iter().filter_map(|v| v.as_f64().map(|n| n as f32)).collect();
                if nums.len() == 6 {
                    transform = Some([nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]]);
                }
            }
        } else if fname == "shape_list" || fname == "$250" {
            shape_list = fval.as_seq();
        }
    }

    let shapes = shape_list?;
    let mut out = Vec::new();

    let apply_xform = |x: f32, y: f32| -> (f32, f32) {
        let (tx, ty) = if let Some(m) = transform {
            (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
        } else {
            (x, y)
        };
        (left + tx, top + ty)
    };

    for shape_val in shapes {
        let Some(sfields) = shape_val.as_struct_fields() else {
            continue;
        };
        let mut shape_type = String::new();
        let mut color_int: Option<i64> = None;
        let mut stroke_width: f32 = 35.0;
        let mut opacity: Option<f32> = None;
        let mut path_nums: Vec<f32> = Vec::new();
        let mut dims_fields: Option<&[(u64, IonValue)]> = None;

        for (fid, fval) in sfields {
            let fname = symtab.resolve(*fid).to_ascii_lowercase();
            if fname == "type" || fname == "$159" {
                if let Some(s) = fval.as_str(symtab) {
                    shape_type = s.to_string();
                }
            } else if fname == "stroke_color" || fname == "$75" || fname == "color" {
                color_int = fval.as_i64();
            } else if fname == "stroke_width" || fname == "$76" {
                if let Some(w) = fval.as_f64() {
                    stroke_width = (w as f32).max(1.0);
                }
            } else if fname == "shape_opacity" || fname == "opacity" || fname == "$72" {
                if let Some(a) = fval.as_f64() {
                    if a < 0.99 {
                        opacity = Some((a as f32).clamp(0.05, 1.0));
                    }
                }
            } else if fname == "path_points" || fname == "shape" || fname == "$249" {
                if let Some(seq) = fval.as_seq() {
                    for item in seq {
                        if let Some(n) = item.as_f64() {
                            path_nums.push(n as f32);
                        }
                    }
                }
            } else if fname == "shape_dimensions" {
                dims_fields = fval.as_struct_fields();
            }
        }

        let color = color_int
            .map(|c| StrokeColor::from_argb_or_rgb(c, PenTool::Ballpoint))
            .unwrap_or(StrokeColor::BLACK);

        let raw_subpaths = if !path_nums.is_empty() {
            decode_kfx_path_points(&path_nums)
        } else if let Some(df) = dims_fields {
            decode_shape_dimensions(&shape_type, df, box_w, box_h, symtab)
        } else {
            decode_shape_dimensions(&shape_type, sfields, box_w, box_h, symtab)
        };

        for sp in raw_subpaths {
            if sp.len() >= 2 {
                let pts = sp.into_iter().map(|(x, y)| apply_xform(x, y)).collect();
                out.push(DecodedShapePolyline {
                    color,
                    width: stroke_width,
                    opacity,
                    points: pts,
                });
            }
        }
    }

    Some(out)
}

/// Decodes KFX `$250` (`shape_list`) vector paths (`$249` `path_points` and `shape_dimensions`
/// rectangles/ellipses/lines/polygons) inside a container offset by `$59` (`left`) and `$58` (`top`).
fn try_parse_shape_container(
    fields: &[(u64, IonValue)],
    symtab: &SymbolTable,
    out_strokes: &mut Vec<Stroke>,
    parent_xform: Option<[f32; 6]>,
) -> bool {
    let Some(polylines) = decode_shape_container_polylines(fields, symtab) else {
        return false;
    };

    let scale_w = parent_xform.map(affine_scale_factor).unwrap_or(1.0);
    for pl in polylines {
        out_strokes.push(Stroke {
            tool: PenTool::Ballpoint,
            color: pl.color,
            width: (pl.width * scale_w).max(8.0),
            opacity: pl.opacity,
            width_factors: Vec::new(),
            points: pl
                .points
                .into_iter()
                .map(|(x, y)| {
                    let (px, py) = if let Some(m) = parent_xform {
                        apply_affine_point(m, x, y)
                    } else {
                        (x, y)
                    };
                    StrokePoint {
                        x: px,
                        y: py,
                        pressure: 0.75,
                    }
                })
                .collect(),
        });
    }

    true
}

fn extract_template_geometry_from_ion(
    val: &IonValue,
    symtab: &SymbolTable,
    tpl_w: &mut f32,
    tpl_h: &mut f32,
    out_geom: &mut TemplateGeometry,
) {
    match val.unwrap_annotated() {
        IonValue::Struct(fields) => {
            if let Some(polylines) = decode_shape_container_polylines(fields, symtab) {
                for (fid, fval) in fields {
                    let fname = symtab.resolve(*fid).to_ascii_lowercase();
                    if fname == "width" || fname == "$56" {
                        if let Some(w) = extract_numeric_dimension(fval, symtab) {
                            if w > 100.0 {
                                *tpl_w = w;
                            }
                        }
                    } else if fname == "height" || fname == "$57" {
                        if let Some(h) = extract_numeric_dimension(fval, symtab) {
                            if h > 100.0 {
                                *tpl_h = h;
                            }
                        }
                    }
                }
                for pl in polylines {
                    // Treat tiny single-segment dots (< 6 px in 1860x2480 space) as dots if <= 2 pts,
                    // otherwise emit line segments.
                    if pl.points.len() == 2 {
                        let dx = pl.points[1].0 - pl.points[0].0;
                        let dy = pl.points[1].1 - pl.points[0].1;
                        if dx * dx + dy * dy <= 16.0 {
                            out_geom.dots.push(TemplateDot {
                                x: (pl.points[0].0 + pl.points[1].0) * 0.5,
                                y: (pl.points[0].1 + pl.points[1].1) * 0.5,
                                radius: pl.width.max(2.0) * 0.65,
                                color: pl.color,
                            });
                            continue;
                        }
                    }
                    for seg in pl.points.windows(2) {
                        out_geom.lines.push(TemplateLine {
                            x1: seg[0].0,
                            y1: seg[0].1,
                            x2: seg[1].0,
                            y2: seg[1].1,
                            width: pl.width.max(1.0),
                            color: pl.color,
                        });
                    }
                }
                return;
            }
            for (_, fval) in fields {
                extract_template_geometry_from_ion(fval, symtab, tpl_w, tpl_h, out_geom);
            }
        }
        IonValue::List(items) | IonValue::Sexp(items) => {
            for item in items {
                extract_template_geometry_from_ion(item, symtab, tpl_w, tpl_h, out_geom);
            }
        }
        _ => {}
    }
}

fn scale_template_geometry(
    raw: &TemplateGeometry,
    tpl_w: f32,
    tpl_h: f32,
    page_w: f32,
    page_h: f32,
) -> TemplateGeometry {
    let sx = if tpl_w > 1.0 { page_w / tpl_w } else { 1.0 };
    let sy = if tpl_h > 1.0 { page_h / tpl_h } else { 1.0 };
    TemplateGeometry {
        lines: raw
            .lines
            .iter()
            .map(|l| TemplateLine {
                x1: l.x1 * sx,
                y1: l.y1 * sy,
                x2: l.x2 * sx,
                y2: l.y2 * sy,
                width: (l.width * sx).max(10.0),
                color: l.color,
            })
            .collect(),
        rects: raw
            .rects
            .iter()
            .map(|r| crate::model::TemplateRect {
                x: r.x * sx,
                y: r.y * sy,
                w: r.w * sx,
                h: r.h * sy,
                stroke_width: (r.stroke_width * sx).max(10.0),
                color: r.color,
            })
            .collect(),
        dots: raw
            .dots
            .iter()
            .map(|d| TemplateDot {
                x: d.x * sx,
                y: d.y * sy,
                radius: (d.radius * sx).max(14.0),
                color: d.color,
            })
            .collect(),
    }
}

fn try_parse_ion_stroke_struct(
    fields: &[(u64, IonValue)],
    symtab: &SymbolTable,
    raw_media_map: &HashMap<String, Vec<u8>>,
    resource_location_map: &HashMap<String, String>,
    used_blobs: &mut HashSet<String>,
    out_strokes: &mut Vec<Stroke>,
    diagnostics: &mut NotebookDiagnostics,
) -> Option<Stroke> {
    let mut tool: Option<PenTool> = None;
    let mut raw_color_int: Option<i64> = None;
    let mut raw_color_str: Option<String> = None;
    let mut raw_width: Option<f32> = None;
    let mut raw_opacity: Option<f32> = None;
    let mut points_val: Option<&IonValue> = None;
    let mut xs_val: Option<&[IonValue]> = None;
    let mut ys_val: Option<&[IonValue]> = None;
    let mut ps_val: Option<&[IonValue]> = None;
    let mut blob_val: Option<&[u8]> = None;
    let mut media_ref: Option<String> = None;

    for (fid, fval) in fields {
        let fname = symtab.resolve(*fid).to_ascii_lowercase();
        if fname == "pen_type"
            || fname == "brush"
            || fname == "brush_type"
            || fname == "tool"
            || fname == "pen"
            || fname == "stroke_type"
            || fname == "ink_tool"
        {
            if let Some(s) = fval.as_str(symtab) {
                tool = PenTool::from_name_or_id(s);
            } else if let Some(code) = fval.as_i64() {
                tool = Some(PenTool::from_numeric_code(code));
            }
        } else if fname == "color" || fname == "stroke_color" || fname == "ink_color" {
            if let Some(s) = fval.as_str(symtab) {
                raw_color_str = Some(s.to_string());
            } else if let Some(c) = fval.as_i64() {
                raw_color_int = Some(c);
            }
        } else if fname == "width"
            || fname == "stroke_width"
            || fname == "thickness"
            || fname == "pen_width"
            || fname == "brush_size"
            || fname == "size"
        {
            if let Some(w) = fval.as_f64() {
                raw_width = Some(w as f32);
            }
        } else if fname == "opacity" || fname == "alpha" {
            if let Some(a) = fval.as_f64() {
                let norm = if a > 1.0 { (a / 255.0) as f32 } else { a as f32 };
                raw_opacity = Some(norm.clamp(0.05, 1.0));
            }
        } else if fname == "points"
            || fname == "point_list"
            || fname == "coords"
            || fname == "coordinates"
            || fname == "path"
            || fname == "vertices"
        {
            if let Some(b) = fval.as_blob() {
                blob_val = Some(b);
            } else {
                points_val = Some(fval);
            }
        } else if fname == "x" || fname == "xs" || fname == "x_coords" {
            xs_val = fval.as_seq();
        } else if fname == "y" || fname == "ys" || fname == "y_coords" {
            ys_val = fval.as_seq();
        } else if fname == "pressure" || fname == "pressures" || fname == "p" {
            ps_val = fval.as_seq();
        } else if fname == "stroke_data"
            || fname == "ink_data"
            || fname == "point_data"
            || fname == "raw_points"
            || fname == "data"
        {
            if let Some(b) = fval.as_blob() {
                blob_val = Some(b);
            } else if let Some(s) = fval.as_resolved_string(symtab) {
                media_ref = Some(s);
            }
        }
    }

    let resolved_tool = tool.unwrap_or(PenTool::Ballpoint);
    let resolved_color = if let Some(ref cs) = raw_color_str {
        StrokeColor::from_name_or_hex(cs, resolved_tool).unwrap_or(StrokeColor::BLACK)
    } else if let Some(ci) = raw_color_int {
        StrokeColor::from_argb_or_rgb(ci, resolved_tool)
    } else {
        StrokeColor::BLACK
    };

    let resolved_width = match raw_width {
        Some(w) if w > 0.0 && w <= 5.0 && w.fract() == 0.0 => {
            resolved_tool.preset_canvas_width((w as usize).saturating_sub(1))
        }
        Some(w) if w > 5.0 => w,
        Some(w) if w > 0.0 => w * 35.0,
        _ => resolved_tool.preset_canvas_width(2),
    };

    // Case 1: Inline binary stroke blob inside a stroke struct
    if let Some(blob) = blob_val {
        let before = out_strokes.len();
        let mut tmp_symtab = symtab.clone();
        decode_binary_strokes(
            blob,
            resolved_tool,
            resolved_color,
            Some(resolved_width),
            &mut tmp_symtab,
            out_strokes,
            diagnostics,
        );
        if out_strokes.len() > before {
            if let Some(op) = raw_opacity {
                for s in &mut out_strokes[before..] {
                    s.opacity = Some(op);
                }
            }
            return Some(Stroke {
                tool: resolved_tool,
                color: resolved_color,
                width: resolved_width,
                opacity: raw_opacity,
                width_factors: Vec::new(),
                points: Vec::new(),
            });
        }
    }

    // Case 2: External media ref
    if let Some(rname) = media_ref {
        let loc = resource_location_map.get(&rname).unwrap_or(&rname);
        if let Some(blob) = raw_media_map.get(loc) {
            used_blobs.insert(loc.clone());
            let mut tmp_symtab = symtab.clone();
            decode_binary_strokes(
                blob,
                resolved_tool,
                resolved_color,
                Some(resolved_width),
                &mut tmp_symtab,
                out_strokes,
                diagnostics,
            );
            return Some(Stroke {
                tool: resolved_tool,
                color: resolved_color,
                width: resolved_width,
                opacity: raw_opacity,
                width_factors: Vec::new(),
                points: Vec::new(),
            });
        }
    }

    // Case 3: Parallel `x` and `y` arrays
    if let (Some(xs), Some(ys)) = (xs_val, ys_val) {
        let n = xs.len().min(ys.len());
        if n >= 1 {
            let mut pts = Vec::with_capacity(n);
            for i in 0..n {
                if let (Some(x), Some(y)) = (xs[i].as_f64(), ys[i].as_f64()) {
                    let p = ps_val
                        .and_then(|ps| ps.get(i))
                        .and_then(|v| v.as_f64())
                        .map(|v| normalize_pressure(v as f32))
                        .unwrap_or(0.65);
                    pts.push(StrokePoint {
                        x: x as f32,
                        y: y as f32,
                        pressure: p,
                    });
                }
            }
            if !pts.is_empty() {
                return Some(Stroke {
                    tool: resolved_tool,
                    color: resolved_color,
                    width: resolved_width,
                    opacity: raw_opacity,
                    width_factors: Vec::new(),
                    points: pts,
                });
            }
        }
    }

    // Case 4: `points` list or SVG path string
    if let Some(pv) = points_val {
        let pts = parse_ion_points_value(pv, symtab);
        if !pts.is_empty() {
            return Some(Stroke {
                tool: resolved_tool,
                color: resolved_color,
                width: resolved_width,
                opacity: raw_opacity,
                width_factors: Vec::new(),
                points: pts,
            });
        }
    }

    None
}

fn parse_ion_points_value(pv: &IonValue, symtab: &SymbolTable) -> Vec<StrokePoint> {
    if let Some(s) = pv.as_str(symtab) {
        return parse_svg_path_points(s);
    }
    let Some(seq) = pv.as_seq() else {
        return Vec::new();
    };
    if seq.is_empty() {
        return Vec::new();
    }

    // Sub-case A: List of Structs `[{x: ..., y: ..., p: ...}, ...]`
    if seq[0].as_struct_fields().is_some() {
        let mut pts = Vec::with_capacity(seq.len());
        for item in seq {
            if let Some(fields) = item.as_struct_fields() {
                let mut x = None;
                let mut y = None;
                let mut p = 0.65f32;
                for (fid, fval) in fields {
                    let fnm = symtab.resolve(*fid).to_ascii_lowercase();
                    if fnm == "x" {
                        x = fval.as_f64().map(|v| v as f32);
                    } else if fnm == "y" {
                        y = fval.as_f64().map(|v| v as f32);
                    } else if fnm == "p" || fnm == "pressure" || fnm == "force" {
                        if let Some(pf) = fval.as_f64() {
                            p = normalize_pressure(pf as f32);
                        }
                    }
                }
                if let (Some(px), Some(py)) = (x, y) {
                    pts.push(StrokePoint {
                        x: px,
                        y: py,
                        pressure: p,
                    });
                }
            }
        }
        return pts;
    }

    // Sub-case B: List of `[x, y, pressure?]` tuples
    if seq[0].as_seq().is_some() {
        let mut pts = Vec::with_capacity(seq.len());
        for item in seq {
            if let Some(tup) = item.as_seq() {
                if tup.len() >= 2 {
                    if let (Some(x), Some(y)) = (tup[0].as_f64(), tup[1].as_f64()) {
                        let p = tup
                            .get(2)
                            .and_then(|v| v.as_f64())
                            .map(|v| normalize_pressure(v as f32))
                            .unwrap_or(0.65);
                        pts.push(StrokePoint {
                            x: x as f32,
                            y: y as f32,
                            pressure: p,
                        });
                    }
                }
            }
        }
        return pts;
    }

    // Sub-case C: Flat numeric array `[x0, y0, x1, y1, ...]`
    if seq.len() >= 4 && seq.len() % 2 == 0 && seq[0].as_f64().is_some() {
        let mut pts = Vec::with_capacity(seq.len() / 2);
        for pair in seq.chunks_exact(2) {
            if let (Some(x), Some(y)) = (pair[0].as_f64(), pair[1].as_f64()) {
                pts.push(StrokePoint {
                    x: x as f32,
                    y: y as f32,
                    pressure: 0.65,
                });
            }
        }
        return pts;
    }

    Vec::new()
}

/// Decodes binary stroke payloads stored in `IonValue::Blob` or `bcRawMedia` (`$417`):
/// 1) Zlib / Gzip compressed streams
/// 2) Nested Binary Ion streams (`E0 01 00 EA`)
/// 3) `SCRB` / multi-stroke binary containers (`magic[4] + version + count + strokes`)
/// 4) Header + exact-stride binary point buffers (`f32` / `i32` / `u16` tuples in 2520 PPI space)
/// 5) ZigZag-VarInt delta-encoded ink paths
/// 6) SVG `<path>` text payloads
pub fn decode_binary_strokes(
    data: &[u8],
    default_tool: PenTool,
    default_color: StrokeColor,
    default_width: Option<f32>,
    symtab: &mut SymbolTable,
    out_strokes: &mut Vec<Stroke>,
    diagnostics: &mut NotebookDiagnostics,
) {
    if data.len() < 4 {
        return;
    }

    // 1. Decompress zlib / gzip if compressed
    if let Some(decompressed) = try_decompress_blob(data) {
        decode_binary_strokes(
            &decompressed,
            default_tool,
            default_color,
            default_width,
            symtab,
            out_strokes,
            diagnostics,
        );
        return;
    }

    // 2. Nested Binary Ion stream
    if find_ion_bvm_offset(data).is_some() {
        if let Ok(vals) = parse_ion_stream(data, symtab) {
            let empty_media = HashMap::new();
            let empty_locs = HashMap::new();
            let mut seen = HashSet::new();
            for v in &vals {
                extract_strokes_from_ion(
                    v,
                    symtab,
                    &empty_media,
                    &empty_locs,
                    &mut seen,
                    out_strokes,
                    diagnostics,
                );
            }
            return;
        }
    }

    // 3. Explicit Scribe binary multi-stroke container (`SCRB`, `STRK`, `INK\0`, `INK1`, `NBKS`)
    if &data[..4] == SCRIBE_STROKE_MAGIC
        || &data[..4] == b"STRK"
        || &data[..4] == b"INK\0"
        || &data[..4] == b"INK1"
        || &data[..4] == b"NBKS"
    {
        if try_decode_tagged_scribe_container(data, out_strokes) {
            return;
        }
    }

    // 4. SVG / XML / JSON text payload
    if data.starts_with(b"<svg") || data.starts_with(b"<?xml") || data.windows(6).any(|w| w == b"<path ") {
        if let Ok(text) = std::str::from_utf8(data) {
            extract_svg_strokes(text, default_tool, default_color, default_width, out_strokes);
            if !out_strokes.is_empty() {
                return;
            }
        }
    }

    // 5. Exact-stride binary point array (`header + n_points * stride == data.len()`)
    if let Some(pts) = try_decode_exact_stride_points(data) {
        if !pts.is_empty() {
            out_strokes.push(Stroke {
                tool: default_tool,
                color: default_color,
                width: default_width.unwrap_or_else(|| default_tool.preset_canvas_width(2)),
                opacity: None,
                width_factors: Vec::new(),
                points: pts,
            });
            return;
        }
    }

    // 6. Protobuf / Wacom WILL packed ZigZag sint32 delta stream (`0x12 len ...`)
    if let Some(pts) = try_decode_protobuf_delta_points(data) {
        if pts.len() >= 2 {
            out_strokes.push(Stroke {
                tool: default_tool,
                color: default_color,
                width: default_width.unwrap_or_else(|| default_tool.preset_canvas_width(2)),
                opacity: None,
                width_factors: Vec::new(),
                points: pts,
            });
        }
    }
}

fn try_decompress_blob(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 4 {
        return None;
    }
    // Gzip (`1F 8B`)
    if data[0] == 0x1F && data[1] == 0x8B {
        let mut out = Vec::new();
        if GzDecoder::new(data).take(32 * 1024 * 1024).read_to_end(&mut out).is_ok() && !out.is_empty() {
            return Some(out);
        }
    }
    // Zlib (`78 01`, `78 5E`, `78 9C`, `78 DA`)
    if data[0] == 0x78 && matches!(data[1], 0x01 | 0x5E | 0x9C | 0xDA) {
        let mut out = Vec::new();
        if ZlibDecoder::new(data).take(32 * 1024 * 1024).read_to_end(&mut out).is_ok() && !out.is_empty() {
            return Some(out);
        }
        out.clear();
        if DeflateDecoder::new(data).take(32 * 1024 * 1024).read_to_end(&mut out).is_ok() && !out.is_empty() {
            return Some(out);
        }
    }
    None
}

/// Encodes a page's strokes into a compact `SCRB` v1 binary stroke layer blob (2520 PPI `f32 x, y, pressure`).
pub fn encode_scribe_stroke_blob(strokes: &[Stroke]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(SCRIBE_STROKE_MAGIC);
    out.extend_from_slice(&1u32.to_le_bytes()); // version 1
    out.extend_from_slice(&(strokes.len() as u32).to_le_bytes());
    for s in strokes {
        let tool_code: u8 = match s.tool {
            PenTool::Ballpoint => 0,
            PenTool::FountainPen => 1,
            PenTool::Marker => 2,
            PenTool::Highlighter => 3,
            PenTool::Pencil => 5,
        };
        out.push(tool_code);
        out.push(s.color.r);
        out.push(s.color.g);
        out.push(s.color.b);
        out.extend_from_slice(&s.width.to_le_bytes());
        out.extend_from_slice(&(s.points.len() as u32).to_le_bytes());
        for pt in &s.points {
            out.extend_from_slice(&pt.x.to_le_bytes());
            out.extend_from_slice(&pt.y.to_le_bytes());
            out.extend_from_slice(&pt.pressure.to_le_bytes());
        }
    }
    out
}

fn try_decode_tagged_scribe_container(data: &[u8], out_strokes: &mut Vec<Stroke>) -> bool {
    if data.len() < 12 {
        return false;
    }
    let version = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let n_strokes = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
    if version == 0 || version > 16 || n_strokes > 100_000 {
        return false;
    }
    let mut pos = 12usize;
    let mut parsed = Vec::with_capacity(n_strokes.min(1024));
    for _ in 0..n_strokes {
        if pos + 12 > data.len() {
            return false;
        }
        let tool = PenTool::from_numeric_code(data[pos] as i64);
        let color = StrokeColor {
            r: data[pos + 1],
            g: data[pos + 2],
            b: data[pos + 3],
        };
        let width = f32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]);
        let n_pts =
            u32::from_le_bytes([data[pos + 8], data[pos + 9], data[pos + 10], data[pos + 11]])
                as usize;
        pos += 12;
        if n_pts > 500_000 || pos + n_pts * 12 > data.len() {
            return false;
        }
        let mut pts = Vec::with_capacity(n_pts);
        for _ in 0..n_pts {
            let x = f32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
            let y =
                f32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]);
            let p =
                f32::from_le_bytes([data[pos + 8], data[pos + 9], data[pos + 10], data[pos + 11]]);
            pos += 12;
            if !x.is_finite() || !y.is_finite() {
                return false;
            }
            pts.push(StrokePoint {
                x,
                y,
                pressure: normalize_pressure(p),
            });
        }
        parsed.push(Stroke {
            tool,
            color,
            width: if width.is_finite() && width > 1.0 {
                width
            } else {
                tool.preset_canvas_width(2)
            },
            opacity: None,
            width_factors: Vec::new(),
            points: pts,
        });
    }
    if pos == data.len() {
        out_strokes.extend(parsed);
        true
    } else {
        false
    }
}

fn try_decode_exact_stride_points(data: &[u8]) -> Option<Vec<StrokePoint>> {
    // Check common header sizes (4, 8, 12, 16, 20, 24 bytes) where the last 4 bytes of the header hold `n_points: u32` LE
    for &hdr_len in &[4usize, 8, 12, 16, 20, 24] {
        if data.len() <= hdr_len + 4 {
            continue;
        }
        let count_off = hdr_len - 4;
        let n_pts = u32::from_le_bytes([
            data[count_off],
            data[count_off + 1],
            data[count_off + 2],
            data[count_off + 3],
        ]) as usize;
        if !(2..=200_000).contains(&n_pts) {
            continue;
        }
        let rem = data.len() - hdr_len;
        if rem % n_pts != 0 {
            continue;
        }
        let stride = rem / n_pts;
        let body = &data[hdr_len..];
        if let Some(pts) = decode_point_slice_with_stride(body, n_pts, stride) {
            return Some(pts);
        }
    }

    // Headerless packed `f32 (x, y, pressure)` or `u16 (x, y, pressure)` if smooth and in-bounds
    if data.len() >= 24 && data.len() % 12 == 0 {
        let n = data.len() / 12;
        if let Some(pts) = decode_point_slice_with_stride(data, n, 12) {
            if is_continuous_stroke(&pts) {
                return Some(pts);
            }
        }
    }
    None
}

fn decode_point_slice_with_stride(
    body: &[u8],
    n_pts: usize,
    stride: usize,
) -> Option<Vec<StrokePoint>> {
    // Try `f32` tuples first for strides 8, 12, 16, 20, 24
    if matches!(stride, 8 | 12 | 16 | 20 | 24) {
        let mut pts = Vec::with_capacity(n_pts);
        let mut valid_f32 = true;
        for chunk in body.chunks_exact(stride) {
            let x = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let y = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            if !x.is_finite()
                || !y.is_finite()
                || !(-1000.0..=40000.0).contains(&x)
                || !(-1000.0..=40000.0).contains(&y)
                || (x.abs() > 0.0 && x.abs() < 1e-4)
            {
                valid_f32 = false;
                break;
            }
            let p = if stride >= 12 {
                let raw_p = f32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]);
                if raw_p.is_finite() {
                    normalize_pressure(raw_p)
                } else {
                    0.65
                }
            } else {
                0.65
            };
            pts.push(StrokePoint { x, y, pressure: p });
        }
        if valid_f32 && is_continuous_stroke(&pts) {
            return Some(pts);
        }

        // Try `i32` coordinates (2520 PPI integers)
        pts.clear();
        let mut valid_i32 = true;
        for chunk in body.chunks_exact(stride) {
            let x = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let y = i32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            if !(-1000..=40000).contains(&x) || !(-1000..=40000).contains(&y) {
                valid_i32 = false;
                break;
            }
            let p = if stride >= 12 {
                let raw_p = i32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]);
                normalize_pressure(raw_p as f32)
            } else {
                0.65
            };
            pts.push(StrokePoint {
                x: x as f32,
                y: y as f32,
                pressure: p,
            });
        }
        if valid_i32 && is_continuous_stroke(&pts) {
            return Some(pts);
        }
    }

    // Try `u16` coordinates (`0..65535` fits 2520 PPI Scribe `16682x22243` directly!)
    if matches!(stride, 4 | 6 | 8 | 10 | 12) {
        let mut pts = Vec::with_capacity(n_pts);
        let mut valid_u16 = true;
        for chunk in body.chunks_exact(stride) {
            let x = u16::from_le_bytes([chunk[0], chunk[1]]) as f32;
            let y = u16::from_le_bytes([chunk[2], chunk[3]]) as f32;
            if x > 36000.0 || y > 36000.0 {
                valid_u16 = false;
                break;
            }
            let p = if stride >= 6 {
                let raw_p = u16::from_le_bytes([chunk[4], chunk[5]]) as f32;
                normalize_pressure(raw_p)
            } else {
                0.65
            };
            pts.push(StrokePoint { x, y, pressure: p });
        }
        if valid_u16 && is_continuous_stroke(&pts) {
            return Some(pts);
        }
    }

    None
}

fn is_continuous_stroke(pts: &[StrokePoint]) -> bool {
    if pts.len() < 2 {
        return false;
    }
    let mut non_zero = false;
    for pair in pts.windows(2) {
        let dx = (pair[1].x - pair[0].x).abs();
        let dy = (pair[1].y - pair[0].y).abs();
        if dx > 0.01 || dy > 0.01 {
            non_zero = true;
        }
        // Adjacent stylus samples within one stroke should not jump across the entire page repeatedly
        if dx > 18000.0 || dy > 24000.0 {
            return false;
        }
    }
    non_zero
}

fn try_decode_protobuf_delta_points(data: &[u8]) -> Option<Vec<StrokePoint>> {
    // Supports packed ZigZag sint32 coordinate arrays (field 1/2/3 length-delimited wire type 2)
    let mut pos = 0usize;
    let mut xs: Vec<i64> = Vec::new();
    let mut ys: Vec<i64> = Vec::new();
    while pos < data.len() {
        let tag = read_leb128_u64(data, &mut pos)?;
        let field_no = tag >> 3;
        let wire_type = tag & 0x07;
        match wire_type {
            0 => {
                let _ = read_leb128_u64(data, &mut pos)?;
            }
            2 => {
                let len = read_leb128_u64(data, &mut pos)? as usize;
                if pos + len > data.len() {
                    return None;
                }
                let end = pos + len;
                if xs.is_empty() && matches!(field_no, 1..=6) {
                    let mut sub = pos;
                    let mut vals = Vec::new();
                    while sub < end {
                        let zz = read_leb128_u64(data, &mut sub)?;
                        vals.push(zigzag_decode(zz));
                    }
                    xs = vals;
                } else if ys.is_empty() && matches!(field_no, 1..=7) {
                    let mut sub = pos;
                    let mut vals = Vec::new();
                    while sub < end {
                        let zz = read_leb128_u64(data, &mut sub)?;
                        vals.push(zigzag_decode(zz));
                    }
                    ys = vals;
                }
                pos = end;
            }
            5 => {
                if pos + 4 > data.len() {
                    return None;
                }
                pos += 4;
            }
            1 => {
                if pos + 8 > data.len() {
                    return None;
                }
                pos += 8;
            }
            _ => return None,
        }
    }

    if xs.len() >= 2 && xs.len() == ys.len() {
        let mut cur_x = 0i64;
        let mut cur_y = 0i64;
        let mut pts = Vec::with_capacity(xs.len());
        for (&dx, &dy) in xs.iter().zip(ys.iter()) {
            cur_x += dx;
            cur_y += dy;
            pts.push(StrokePoint {
                x: cur_x as f32,
                y: cur_y as f32,
                pressure: 0.65,
            });
        }
        if is_continuous_stroke(&pts) {
            return Some(pts);
        }
    }
    None
}

fn read_leb128_u64(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while *pos < data.len() {
        let b = data[*pos];
        *pos += 1;
        val |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
}

fn zigzag_decode(n: u64) -> i64 {
    ((n >> 1) as i64) ^ (-((n & 1) as i64))
}

fn extract_svg_strokes(
    svg: &str,
    default_tool: PenTool,
    default_color: StrokeColor,
    default_width: Option<f32>,
    out_strokes: &mut Vec<Stroke>,
) {
    let mut rest = svg;
    while let Some(idx) = rest.find(" d=\"") {
        let after = &rest[idx + 4..];
        if let Some(end_q) = after.find('"') {
            let d_attr = &after[..end_q];
            let pts = parse_svg_path_points(d_attr);
            if !pts.is_empty() {
                out_strokes.push(Stroke {
                    tool: default_tool,
                    color: default_color,
                    width: default_width.unwrap_or_else(|| default_tool.preset_canvas_width(2)),
                    opacity: None,
                    width_factors: Vec::new(),
                    points: pts,
                });
            }
            rest = &after[end_q + 1..];
        } else {
            break;
        }
    }
}

fn parse_svg_path_points(d: &str) -> Vec<StrokePoint> {
    let mut nums = Vec::new();
    let mut cur = String::new();
    for ch in d.chars() {
        if ch.is_ascii_digit() || ch == '.' || ch == '-' {
            if ch == '-' && !cur.is_empty() {
                if let Ok(v) = cur.parse::<f32>() {
                    nums.push(v);
                }
                cur.clear();
            }
            cur.push(ch);
        } else if !cur.is_empty() {
            if let Ok(v) = cur.parse::<f32>() {
                nums.push(v);
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        if let Ok(v) = cur.parse::<f32>() {
            nums.push(v);
        }
    }
    let mut pts = Vec::with_capacity(nums.len() / 2);
    for pair in nums.chunks_exact(2) {
        pts.push(StrokePoint {
            x: pair[0],
            y: pair[1],
            pressure: 0.65,
        });
    }
    pts
}

fn normalize_pressure(raw: f32) -> f32 {
    if raw <= 0.0 {
        0.5
    } else if raw <= 1.0 {
        raw.clamp(0.1, 1.0)
    } else if raw <= 4096.0 {
        (raw / 4096.0).clamp(0.1, 1.0)
    } else {
        (raw / 65535.0).clamp(0.1, 1.0)
    }
}

/// Normalizes page dimensions and stroke coordinates into 2520 PPI canvas space when given in
/// normalized `[0..1]` or 300 PPI screen pixel coordinates (`1860x2480` / `1986x2648`).
fn normalize_page_coordinates(width: &mut f32, height: &mut f32, strokes: &mut [Stroke]) {
    if *width <= 0.0 || *height <= 0.0 {
        *width = DEFAULT_PAGE_WIDTH;
        *height = DEFAULT_PAGE_HEIGHT;
    }

    // If dimensions are reported in 300 PPI pixels (e.g. 1860x2480 or 1986x2648), scale to 2520 PPI (x8.4)
    if *width < 4000.0 && *height < 5500.0 && *width > 300.0 {
        let scale = 2520.0 / 300.0;
        let max_coord = strokes
            .iter()
            .flat_map(|s| s.points.iter())
            .fold(0.0f32, |acc, p| acc.max(p.x).max(p.y));
        if max_coord <= *height * 1.15 {
            *width *= scale;
            *height *= scale;
            for s in strokes.iter_mut() {
                if s.width < 30.0 {
                    s.width *= scale;
                }
                for p in &mut s.points {
                    p.x *= scale;
                    p.y *= scale;
                }
            }
            return;
        } else {
            *width *= scale;
            *height *= scale;
        }
    }

    // Check if strokes are normalized in `[0.0 .. 1.0]`
    let max_coord = strokes
        .iter()
        .flat_map(|s| s.points.iter())
        .fold(0.0f32, |acc, p| acc.max(p.x.abs()).max(p.y.abs()));
    if max_coord > 0.0 && max_coord <= 1.05 {
        for s in strokes.iter_mut() {
            for p in &mut s.points {
                p.x *= *width;
                p.y *= *height;
            }
        }
    }
}

fn derive_notebook_id(nbk_file: &Path) -> String {
    let fname = nbk_file
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("notebook");
    if fname.eq_ignore_ascii_case("nbk") {
        if let Some(parent_name) = nbk_file
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
        {
            return parent_name.to_string();
        }
    }
    nbk_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("notebook")
        .to_string()
}

pub fn clean_notebook_folder_title(raw_id: &str) -> String {
    let stripped = raw_id
        .split("!!")
        .next()
        .unwrap_or(raw_id)
        .trim_end_matches(".nbk")
        .trim();
    // Format raw UUIDs into a friendly readable label while preserving named folders
    let looks_like_uuid = stripped.len() >= 32
        && stripped
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == '-');
    if looks_like_uuid {
        let short = &stripped[..8.min(stripped.len())];
        format!("Kindle Notebook ({short})")
    } else if stripped.is_empty() {
        "Untitled Kindle Notebook".to_string()
    } else {
        stripped.replace('_', " ")
    }
}

fn read_sibling_metadata_hints(nbk_file: &Path) -> (Option<String>, Option<PaperTemplate>) {
    let fname = nbk_file
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let Some(parent) = nbk_file.parent() else {
        return (None, None);
    };
    let mut found_title = None;
    let mut found_tpl = None;

    // Check `<file>.json` sidecar for standalone files (e.g. `VerwanteSnelheden.json`)
    let sidecar_json = nbk_file.with_extension("json");
    if sidecar_json.is_file() {
        if let Ok(txt) = fs::read_to_string(&sidecar_json) {
            found_title = extract_json_string_field(&txt, "title")
                .or_else(|| extract_json_string_field(&txt, "name"));
            found_tpl = extract_json_string_field(&txt, "template")
                .and_then(|s| PaperTemplate::from_metadata_str(&s));
        }
    }

    if fname.eq_ignore_ascii_case("nbk") {
        if let Ok(entries) = fs::read_dir(parent) {
            for entry in entries.flatten() {
                let p = entry.path();
                let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let nl = name.to_ascii_lowercase();
                if (nl.ends_with(".json") || nl.contains("meta")) && p.is_file() {
                    if let Ok(txt) = fs::read_to_string(&p) {
                        if found_title.is_none() {
                            found_title = extract_json_string_field(&txt, "title")
                                .or_else(|| extract_json_string_field(&txt, "name"));
                        }
                        if found_tpl.is_none() {
                            found_tpl = extract_json_string_field(&txt, "template")
                                .and_then(|s| PaperTemplate::from_metadata_str(&s));
                        }
                    }
                }
            }
        }
    }
    (found_title, found_tpl)
}

fn lookup_sibling_db_title(
    nbk_file: &Path,
    notebook_id: &str,
    book_id: Option<&str>,
) -> Option<String> {
    let mut candidate_keys: Vec<String> = Vec::new();
    let base_id = notebook_id.split("!!").next().unwrap_or(notebook_id);
    if !base_id.is_empty() {
        candidate_keys.push(base_id.to_string());
    }
    if notebook_id != base_id && !notebook_id.is_empty() {
        candidate_keys.push(notebook_id.to_string());
    }
    if let Some(bid) = book_id {
        if !bid.is_empty() {
            candidate_keys.push(bid.to_string());
        }
    }
    if candidate_keys.is_empty() {
        return None;
    }

    let mut search_dirs: Vec<&Path> = Vec::new();
    if let Some(p1) = nbk_file.parent() {
        search_dirs.push(p1);
        if let Some(p2) = p1.parent() {
            search_dirs.push(p2);
            if let Some(p3) = p2.parent() {
                search_dirs.push(p3);
            }
        }
    }

    #[cfg(feature = "sqlite-bundled")]
    for dir in search_dirs {
        let scribe_db = dir.join("scribe.db");
        if scribe_db.is_file() {
            if let Ok(conn) =
                Connection::open_with_flags(&scribe_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            {
                for key in &candidate_keys {
                    if let Ok(mut stmt) = conn.prepare(
                        "SELECT COALESCE(NULLIF(TRIM(display_name), ''), NULLIF(TRIM(original_name), '')) \
                         FROM items WHERE id = ?1 OR rel_path LIKE ?2 LIMIT 1",
                    ) {
                        let like_pat = format!("%{key}%");
                        if let Ok(Some(name)) = stmt
                            .query_row(rusqlite::params![key, like_pat], |r| r.get::<_, Option<String>>(0))
                        {
                            if is_plausible_title(&name) && name != *key {
                                return Some(name.trim().to_string());
                            }
                        }
                    }
                }
            }
        }

        let cc_db = dir.join("cc.db");
        if cc_db.is_file() {
            if let Ok(conn) = Connection::open_with_flags(&cc_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            {
                for key in &candidate_keys {
                    if let Ok(mut stmt) = conn.prepare(
                        "SELECT p_titles FROM Entries WHERE p_uuid = ?1 OR p_cdeKey = ?1 OR p_location LIKE ?2 LIMIT 1",
                    ) {
                        let like_pat = format!("%{key}%");
                        if let Ok(Some(raw_title)) = stmt
                            .query_row(rusqlite::params![key, like_pat], |r| r.get::<_, Option<String>>(0))
                        {
                            let cleaned = raw_title
                                .trim_matches(|c: char| c == '[' || c == ']' || c == '"' || c.is_whitespace());
                            if is_plausible_title(cleaned) {
                                return Some(cleaned.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(feature = "sqlite-bundled"))]
    let _ = (&search_dirs, &candidate_keys);
    None
}

pub fn app_config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        for var in ["APPDATA", "LOCALAPPDATA", "USERPROFILE"] {
            if let Ok(base) = std::env::var(var) {
                if !base.trim().is_empty() {
                    return Some(PathBuf::from(base).join("kindle-scribe-nbk-exporter"));
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                return Some(
                    PathBuf::from(home)
                        .join("Library")
                        .join("Application Support")
                        .join("kindle-scribe-nbk-exporter"),
                );
            }
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return Some(PathBuf::from(xdg).join("kindle-scribe-nbk-exporter"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return Some(
                PathBuf::from(home)
                    .join(".config")
                    .join("kindle-scribe-nbk-exporter"),
            );
        }
    }
    None
}

fn notebook_names_store_path() -> Option<PathBuf> {
    app_config_dir().map(|d| d.join("notebook_names.json"))
}

pub fn load_saved_notebook_names() -> BTreeMap<String, String> {
    let Some(path) = notebook_names_store_path() else {
        return BTreeMap::new();
    };
    let Ok(txt) = fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    parse_flat_json_string_map(&txt)
}

pub fn lookup_saved_notebook_name(id: &str, book_id: Option<&str>) -> Option<String> {
    let map = load_saved_notebook_names();
    if let Some(bid) = book_id {
        if let Some(name) = map.get(bid) {
            if !name.trim().is_empty() {
                return Some(name.clone());
            }
        }
    }
    if let Some(name) = map.get(id) {
        if !name.trim().is_empty() {
            return Some(name.clone());
        }
    }
    let base_id = id.split("!!").next().unwrap_or(id);
    if let Some(name) = map.get(base_id) {
        if !name.trim().is_empty() {
            return Some(name.clone());
        }
    }
    None
}

pub fn save_notebook_name(doc: &NotebookDocument, new_title: &str) -> Result<(), String> {
    let trimmed = new_title.trim();
    if trimmed.is_empty() {
        return Err("Notebook name cannot be empty.".to_string());
    }
    let Some(path) = notebook_names_store_path() else {
        return Err("Cannot determine config directory to save notebook name.".to_string());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating config directory: {e}"))?;
    }
    let mut map = load_saved_notebook_names();
    if let Some(bid) = &doc.book_id {
        if !bid.trim().is_empty() {
            map.insert(bid.clone(), trimmed.to_string());
        }
    }
    if !doc.id.trim().is_empty() {
        map.insert(doc.id.clone(), trimmed.to_string());
        let base_id = doc.id.split("!!").next().unwrap_or(&doc.id);
        if !base_id.trim().is_empty() {
            map.insert(base_id.to_string(), trimmed.to_string());
        }
    }
    let serialized = serialize_flat_json_string_map(&map);
    fs::write(&path, serialized)
        .map_err(|e| format!("Failed saving {}: {e}", path.display()))
}

fn json_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn serialize_flat_json_string_map(map: &BTreeMap<String, String>) -> String {
    let mut out = String::from("{\n");
    let len = map.len();
    for (idx, (k, v)) in map.iter().enumerate() {
        out.push_str("  ");
        out.push_str(&json_escape_str(k));
        out.push_str(": ");
        out.push_str(&json_escape_str(v));
        if idx + 1 < len {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("}\n");
    out
}

fn parse_flat_json_string_map(txt: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut chars = txt.chars().peekable();
    let read_json_str = |it: &mut std::iter::Peekable<std::str::Chars<'_>>| -> Option<String> {
        while let Some(&c) = it.peek() {
            if c == '"' {
                it.next();
                let mut s = String::new();
                while let Some(ch) = it.next() {
                    if ch == '"' {
                        return Some(s);
                    } else if ch == '\\' {
                        if let Some(esc) = it.next() {
                            match esc {
                                'n' => s.push('\n'),
                                'r' => s.push('\r'),
                                't' => s.push('\t'),
                                '"' => s.push('"'),
                                '\\' => s.push('\\'),
                                other => s.push(other),
                            }
                        }
                    } else {
                        s.push(ch);
                    }
                }
                return None;
            } else {
                it.next();
            }
        }
        None
    };

    while let Some(key) = read_json_str(&mut chars) {
        while let Some(&c) = chars.peek() {
            if c == ':' || c.is_whitespace() {
                chars.next();
                if c == ':' {
                    break;
                }
            } else {
                break;
            }
        }
        if let Some(val) = read_json_str(&mut chars) {
            if !key.trim().is_empty() && !val.trim().is_empty() {
                out.insert(key, val);
            }
        }
    }
    out
}

fn extract_json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let after = &json[pos + needle.len()..];
    let colon = after.find(':')?;
    let rest = after[colon + 1..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let val = rest[..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

#[cfg(unix)]
fn local_utc_offset_secs() -> i64 {
    static OFFSET: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *OFFSET.get_or_init(|| {
        let Ok(out) = std::process::Command::new("date").arg("+%z").output() else {
            return 0;
        };
        if !out.status.success() {
            return 0;
        }
        let s = String::from_utf8_lossy(&out.stdout);
        let t = s.trim();
        if t.len() < 5 {
            return 0;
        }
        let sign: i64 = if t.starts_with('-') { -1 } else { 1 };
        let hh: i64 = t[1..3].parse().unwrap_or(0);
        let mm: i64 = t[3..5].parse().unwrap_or(0);
        sign * (hh * 3600 + mm * 60)
    })
}

#[cfg(not(unix))]
fn local_utc_offset_secs() -> i64 {
    #[cfg(windows)]
    {
        static OFFSET: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
        return *OFFSET.get_or_init(|| {
            use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
            let mut tzi = TIME_ZONE_INFORMATION::default();
            let mode = unsafe { GetTimeZoneInformation(&mut tzi) };
            // mode == 2 => TIME_ZONE_ID_DAYLIGHT; 1 => TIME_ZONE_ID_STANDARD
            let bias_mins = match mode {
                2 => tzi.Bias + tzi.DaylightBias,
                1 => tzi.Bias + tzi.StandardBias,
                _ => tzi.Bias,
            };
            -(bias_mins as i64) * 60
        });
    }
    #[cfg(not(windows))]
    {
        0
    }
}

pub fn format_modified_unix_secs(unix_secs: u64) -> String {
    if unix_secs == 0 {
        return "Kindle Scribe".to_string();
    }
    let sys_t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(unix_secs);
    format_modified_time(Some(sys_t))
}

pub fn format_modified_time(t: Option<SystemTime>) -> String {
    let Some(sys_t) = t else {
        return "Kindle Scribe".to_string();
    };
    let Ok(dur) = sys_t.duration_since(SystemTime::UNIX_EPOCH) else {
        return "Kindle Scribe".to_string();
    };
    let local_secs = (dur.as_secs() as i64) + local_utc_offset_secs();
    let days = local_secs.div_euclid(86_400);
    let rem = local_secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

fn stable_path_hash(path: &Path) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in path.to_string_lossy().as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Writes a genuine KDF SQLite + Binary Ion `.nbk` file (complete with `$ion_symbol_table`, `book_metadata`,
/// `document_data`, `section`s, `storyline`s, and `bcRawMedia` binary strokes) to `dest_nbk_path`.
#[cfg(feature = "sqlite-bundled")]
pub fn write_kdf_nbk_file(dest_nbk_path: &Path, doc: &NotebookDocument) -> Result<(), String> {
    if let Some(parent) = dest_nbk_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating parent directory: {e}"))?;
    }
    if dest_nbk_path.exists() {
        let _ = fs::remove_file(dest_nbk_path);
    }

    let conn = Connection::open(dest_nbk_path)
        .map_err(|e| format!("Failed creating SQLite nbk: {e}"))?;
    conn.execute_batch(
        "CREATE TABLE fragments (id TEXT, payload_type TEXT, payload_value BLOB);
         CREATE TABLE capabilities (key TEXT, version INTEGER);
         INSERT INTO capabilities VALUES ('kfxgen.notebook', 1);",
    )
    .map_err(|e| format!("Failed initializing KDF tables: {e}"))?;

    // Local symbols start at 861 (`10 + 851` for `YJ_symbols` max_id 851):
    // 861 = "notebook_template", 862 = "stroke_data"
    let symtab_struct = IonValue::Annotated(
        vec![3], // $ion_symbol_table
        Box::new(IonValue::Struct(vec![
            (
                6, // imports
                IonValue::List(vec![IonValue::Struct(vec![
                    (4, IonValue::String("YJ_symbols".to_string())),
                    (5, IonValue::Int(10)),
                    (8, IonValue::Int(851)),
                ])]),
            ),
            (
                7, // symbols
                IonValue::List(vec![
                    IonValue::String("notebook_template".to_string()),
                    IonValue::String("stroke_data".to_string()),
                ]),
            ),
        ])),
    );
    conn.execute(
        "INSERT INTO fragments (id, payload_type, payload_value) VALUES (?1, ?2, ?3)",
        rusqlite::params![
            "$ion_symbol_table",
            "$ion_symbol_table",
            encode_ion_stream(&[symtab_struct])
        ],
    )
    .map_err(|e| format!("Failed inserting symbol table: {e}"))?;

    // `book_metadata` ($490) with title & template
    let tpl_key = match doc.template {
        PaperTemplate::RuledNarrow => "narrow_ruled",
        PaperTemplate::RuledMedium => "lined",
        PaperTemplate::RuledWide => "wide_ruled",
        PaperTemplate::SquareGrid => "square_grid",
        PaperTemplate::DotGrid => "dotted",
        PaperTemplate::Checklist => "checklist",
        PaperTemplate::Cornell => "cornell",
        PaperTemplate::DailyPlanner => "daily_planner",
        PaperTemplate::MusicStaff => "music_staff",
        PaperTemplate::Blank => "blank",
    };
    let book_meta = IonValue::Struct(vec![
        (
            491, // categorised_metadata
            IonValue::List(vec![IonValue::Struct(vec![
                (495, IonValue::String("kindle_title_metadata".to_string())),
                (
                    258,
                    IonValue::List(vec![
                        IonValue::Struct(vec![
                            (492, IonValue::String("title".to_string())),
                            (307, IonValue::String(doc.title.clone())),
                        ]),
                        IonValue::Struct(vec![
                            (492, IonValue::String("template".to_string())),
                            (307, IonValue::String(tpl_key.to_string())),
                        ]),
                    ]),
                ),
            ])]),
        ),
        (861, IonValue::String(tpl_key.to_string())),
    ]);
    conn.execute(
        "INSERT INTO fragments (id, payload_type, payload_value) VALUES (?1, ?2, ?3)",
        rusqlite::params!["book_metadata", "$490", encode_ion_stream(&[book_meta])],
    )
    .map_err(|e| format!("Failed inserting book_metadata: {e}"))?;

    let mut section_names = Vec::new();
    for (idx, page) in doc.pages.iter().enumerate() {
        let sec_id = format!("page_sec_{}", idx + 1);
        let story_id = format!("page_story_{}", idx + 1);
        let media_id = format!("media_strokes_{}", idx + 1);
        section_names.push(IonValue::String(sec_id.clone()));

        let section_val = IonValue::Struct(vec![
            (174, IonValue::String(sec_id.clone())),
            (56, IonValue::Float(page.width as f64)),
            (57, IonValue::Float(page.height as f64)),
            (
                141, // page_templates
                IonValue::List(vec![IonValue::Struct(vec![(
                    176, // story_name
                    IonValue::String(story_id.clone()),
                )])]),
            ),
        ]);
        conn.execute(
            "INSERT INTO fragments (id, payload_type, payload_value) VALUES (?1, ?2, ?3)",
            rusqlite::params![sec_id, "$260", encode_ion_stream(&[section_val])],
        )
        .map_err(|e| format!("Failed inserting section: {e}"))?;

        let storyline_val = IonValue::Struct(vec![
            (176, IonValue::String(story_id.clone())),
            (
                146, // content_list
                IonValue::List(vec![IonValue::Struct(vec![(
                    175, // resource_name
                    IonValue::String(media_id.clone()),
                )])]),
            ),
        ]);
        conn.execute(
            "INSERT INTO fragments (id, payload_type, payload_value) VALUES (?1, ?2, ?3)",
            rusqlite::params![story_id, "$259", encode_ion_stream(&[storyline_val])],
        )
        .map_err(|e| format!("Failed inserting storyline: {e}"))?;

        let blob = encode_scribe_stroke_blob(&page.strokes);
        conn.execute(
            "INSERT INTO fragments (id, payload_type, payload_value) VALUES (?1, ?2, ?3)",
            rusqlite::params![media_id, "$417", blob],
        )
        .map_err(|e| format!("Failed inserting bcRawMedia: {e}"))?;
    }

    let doc_data = IonValue::Struct(vec![(
        169, // reading_orders
        IonValue::List(vec![IonValue::Struct(vec![(
            170, // sections
            IonValue::List(section_names),
        )])]),
    )]);
    conn.execute(
        "INSERT INTO fragments (id, payload_type, payload_value) VALUES (?1, ?2, ?3)",
        rusqlite::params!["document_data", "$538", encode_ion_stream(&[doc_data])],
    )
    .map_err(|e| format!("Failed inserting document_data: {e}"))?;

    Ok(())
}
