#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
pub mod debug;
pub mod dialogs;
pub mod ion;
pub mod model;
pub mod mtp;
#[cfg(target_os = "macos")]
pub mod mtp_macos;
#[cfg(windows)]
pub mod mtp_windows;
pub mod nbk;
pub mod pdf;
pub mod pdf_bg;
pub mod sqlite_raw;
pub mod template_render;
pub mod ui;
pub mod yj_symbols;

use std::path::PathBuf;

use eframe::egui;
#[cfg(target_os = "linux")]
use winit::platform::x11::EventLoopBuilderExtX11;

use crate::model::PaperTemplate;
use crate::mtp::{discover_notebooks, DEFAULT_KINDLE_MTP_URI};
use crate::nbk::read_nbk_notebook;
use crate::pdf::{export_notebook_to_pdf, PdfExportOptions};
use crate::ui::KindleScribeApp;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let args = debug::init_debug_logging(&raw_args);
    debug_log!("MAIN", "Parsed args: {args:?}");

    if let Some(code) = handle_cli_args(&args) {
        debug_log!("MAIN", "CLI mode finished with exit code {code}");
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    let initial_source = args.first().cloned();
    debug_log!(
        "MAIN",
        "Launching GUI mode (initial_source={})",
        initial_source.as_deref().unwrap_or("<default MTP>")
    );

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Kindle Scribe Notebook Studio (.nbk → PDF)")
            .with_inner_size([1240.0, 820.0])
            .with_min_inner_size([860.0, 580.0]),
        ..Default::default()
    };

    #[cfg(target_os = "linux")]
    let native_options = {
        let mut native_options = native_options;
        let wayland_available = std::env::var_os("WAYLAND_DISPLAY")
            .or_else(|| std::env::var_os("WAYLAND_SOCKET"))
            .is_some();
        let xwayland_available = std::env::var("DISPLAY")
            .map(|display| !display.is_empty())
            .unwrap_or(false);
        if wayland_available && xwayland_available {
            // winit 0.30 does not provide external file-drop events on its Wayland backend.
            // Use XWayland when available so egui can receive dropped-file events.
            native_options.event_loop_builder = Some(Box::new(|event_loop_builder| {
                event_loop_builder.with_x11();
            }));
        }
        native_options
    };

    eframe::run_native(
        "Kindle Scribe Notebook Studio",
        native_options,
        Box::new(move |cc| Ok(Box::new(KindleScribeApp::new(cc, initial_source)))),
    )?;

    Ok(())
}

fn handle_cli_args(args: &[String]) -> Option<i32> {
    if args.is_empty() {
        return None;
    }
    match args[0].as_str() {
        "--help" | "-h" => {
            println!(
                "Kindle Scribe Notebook Studio (3rd-Gen .nbk Reader & Vector PDF Exporter)\n\
                 \n\
                 USAGE:\n\
                   kindle-scribe-nbk-exporter [SOURCE_URI_OR_PATH]\n\
                   kindle-scribe-nbk-exporter --list [SOURCE_URI_OR_PATH]\n\
                   kindle-scribe-nbk-exporter --export <INPUT_NBK_OR_DIR> <OUTPUT.pdf> [--template <NAME>] [--no-markers]\n\
                 \n\
                 OPTIONS:\n\
                   --debug, -v, --verbose   Force terminal debug logging (auto-enabled in terminal)\n\
                   --quiet, -q              Disable terminal debug logging\n\
                 \n\
                 DEFAULT MTP SOURCE:\n\
                   {DEFAULT_KINDLE_MTP_URI} (scans hidden .notebooks directory)"
            );
            Some(0)
        }
        "--list" => {
            let src = args
                .get(1)
                .map(|s| s.as_str())
                .unwrap_or(DEFAULT_KINDLE_MTP_URI);
            let res = discover_notebooks(src);
            println!("{}", res.status_message);
            for (i, nb) in res.notebooks.iter().enumerate() {
                println!(
                    "  {}. {} [{}] ({} page(s), {} strokes) — {}",
                    i + 1,
                    nb.title,
                    nb.template.label(),
                    nb.pages.len(),
                    nb.total_strokes(),
                    nb.source_display_path
                );
            }
            Some(0)
        }
        "--export" => {
            if args.len() < 3 {
                eprintln!(
                    "Usage: --export <INPUT_NBK_OR_DIR> <OUTPUT.pdf> [--template <NAME>] [--no-markers]"
                );
                return Some(2);
            }
            let input = PathBuf::from(&args[1]);
            let output = PathBuf::from(&args[2]);
            let mut tpl_override = None;
            let mut exclude_markers = false;
            let mut i = 3usize;
            while i < args.len() {
                if args[i] == "--template" && i + 1 < args.len() {
                    tpl_override = PaperTemplate::from_metadata_str(&args[i + 1]);
                    i += 2;
                } else if args[i] == "--no-markers" || args[i] == "--remove-markers" {
                    exclude_markers = true;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            match read_nbk_notebook(&input, None) {
                Ok(doc) => match export_notebook_to_pdf(
                    &doc,
                    &output,
                    PdfExportOptions {
                        template_override: tpl_override,
                        include_template: true,
                        template_opacity: 1.0,
                        exclude_markers,
                    },
                ) {
                    Ok(bytes) => {
                        println!(
                            "Exported '{}' ({} pages, {} bytes) -> {}",
                            doc.title,
                            doc.pages.len(),
                            bytes,
                            output.display()
                        );
                        Some(0)
                    }
                    Err(e) => {
                        eprintln!("PDF export error: {e}");
                        Some(1)
                    }
                },
                Err(e) => {
                    eprintln!("Failed reading notebook '{}': {e}", input.display());
                    Some(1)
                }
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;

    use crate::ion::{encode_ion_stream, parse_ion_stream, IonValue};
    use crate::model::{
        NotebookDiagnostics, NotebookDocument, NotebookPage, PaperTemplate, PenTool, Stroke,
        StrokeColor, StrokePoint, DEFAULT_PAGE_HEIGHT, DEFAULT_PAGE_WIDTH,
    };
    use crate::mtp::discover_notebooks;
    use crate::nbk::{decode_binary_strokes, encode_scribe_stroke_blob};
    #[cfg(feature = "sqlite-bundled")]
    use crate::nbk::write_kdf_nbk_file;
    #[cfg(feature = "sqlite-bundled")]
    use crate::pdf::export_notebook_to_pdf;
    use crate::pdf::{
        render_notebook_pdf_bytes, render_notebook_pdf_bytes_for_pages, PdfExportOptions,
    };
    use crate::yj_symbols::SymbolTable;

    #[test]
    fn test_ion_binary_symbol_table_and_roundtrip() {
        let symtab_val = IonValue::Annotated(
            vec![3],
            Box::new(IonValue::Struct(vec![
                (
                    6,
                    IonValue::List(vec![IonValue::Struct(vec![
                        (4, IonValue::String("YJ_symbols".to_string())),
                        (8, IonValue::Int(851)),
                    ])]),
                ),
                (
                    7,
                    IonValue::List(vec![
                        IonValue::String("scribe_template".to_string()),
                        IonValue::String("ink_points".to_string()),
                    ]),
                ),
            ])),
        );
        let record = IonValue::Struct(vec![
            (861, IonValue::String("cornell".to_string())),
            (862, IonValue::List(vec![IonValue::Int(-42), IonValue::Float(2520.5)])),
        ]);

        let encoded = encode_ion_stream(&[symtab_val, record]);
        let mut symtab = SymbolTable::new_kfx_default();
        let parsed = parse_ion_stream(&encoded, &mut symtab).expect("Ion stream should parse");
        assert_eq!(parsed.len(), 2);
        assert_eq!(symtab.get(861), Some("scribe_template"));
        assert_eq!(symtab.get(862), Some("ink_points"));
    }

    #[cfg(feature = "sqlite-bundled")]
    #[test]
    fn test_kdf_sqlite_nbk_roundtrip_and_hidden_notebooks_discovery() {
        let tmp = std::env::temp_dir().join("kindle_scribe_unit_test_mount");
        let _ = fs::remove_dir_all(&tmp);
        let hidden_dir = tmp
            .join("Internal Storage")
            .join(".notebooks")
            .join("8f4e2a10-33b1-4c99-9a00-112233445566!!PDOC!!notebook");
        fs::create_dir_all(&hidden_dir).unwrap();

        let original = NotebookDocument {
            id: "8f4e2a10-33b1-4c99-9a00-112233445566".to_string(),
            book_id: None,
            title: "3rd Gen Scribe Physics Notes".to_string(),
            folder_name: "8f4e2a10-33b1-4c99-9a00-112233445566".to_string(),
            is_pdf_annotation: true,
            pdoc_id: Some("8f4e2a10-33b1-4c99-9a00-112233445566".to_string()),
            attached_pdf_path: None,
            attached_pdf_name: None,
            attached_pdf_remote_uri: None,
            source_display_path: String::new(),
            local_nbk_path: None,
            template: PaperTemplate::Cornell,
            pages: vec![
                NotebookPage {
                    page_number: 1,
                    width: DEFAULT_PAGE_WIDTH,
                    height: DEFAULT_PAGE_HEIGHT,
                    template: Some(PaperTemplate::Cornell),
                    embedded_template: None,
                    pdf_overlay_rect_pct: None,
                    strokes: vec![
                        Stroke {
                            tool: PenTool::Highlighter,
                            color: StrokeColor::YELLOW,
                            width: 360.0,
                            opacity: None,
                            width_factors: Vec::new(),
                            points: vec![
                                StrokePoint { x: 1800.0, y: 1500.0, pressure: 0.7 },
                                StrokePoint { x: 9200.0, y: 1500.0, pressure: 0.7 },
                            ],
                        },
                        Stroke {
                            tool: PenTool::FountainPen,
                            color: StrokeColor::BLACK,
                            width: 84.0,
                            opacity: None,
                            width_factors: Vec::new(),
                            points: vec![
                                StrokePoint { x: 2000.0, y: 1550.0, pressure: 0.35 },
                                StrokePoint { x: 4500.0, y: 1480.0, pressure: 0.90 },
                                StrokePoint { x: 7100.0, y: 1540.0, pressure: 0.50 },
                            ],
                        },
                    ],
                },
                NotebookPage {
                    page_number: 2,
                    width: DEFAULT_PAGE_WIDTH,
                    height: DEFAULT_PAGE_HEIGHT,
                    template: Some(PaperTemplate::SquareGrid),
                    embedded_template: None,
                    pdf_overlay_rect_pct: None,
                    strokes: vec![Stroke {
                        tool: PenTool::Marker,
                        color: StrokeColor::BLUE,
                        width: 110.0,
                        opacity: None,
                        width_factors: Vec::new(),
                        points: vec![
                            StrokePoint { x: 3000.0, y: 4000.0, pressure: 0.8 },
                            StrokePoint { x: 6000.0, y: 7000.0, pressure: 0.8 },
                        ],
                    }],
                },
            ],
            modified_label: "2026-12-03".to_string(),
            modified_unix_secs: 0,
            file_size_bytes: 0,
            diagnostics: NotebookDiagnostics::default(),
        };

        let nbk_file = hidden_dir.join("nbk");
        write_kdf_nbk_file(&nbk_file, &original).expect("write_kdf_nbk_file failed");

        // Verify hidden `.notebooks` scanner finds it from the parent `Internal Storage` root
        let storage_root = tmp.join("Internal Storage");
        let found = discover_notebooks(&storage_root.display().to_string());
        assert_eq!(found.notebooks.len(), 1);
        let loaded = &found.notebooks[0];
        assert_eq!(loaded.title, "3rd Gen Scribe Physics Notes");
        assert_eq!(loaded.template, PaperTemplate::Cornell);
        assert_eq!(loaded.pages.len(), 2);
        assert_eq!(loaded.total_strokes(), 3);
        assert_eq!(loaded.pages[0].strokes[0].tool, PenTool::Highlighter);
        assert!((loaded.pages[0].strokes[0].effective_opacity() - 0.20).abs() < 1e-4);

        // Verify Vector PDF 1.7 export
        let pdf_out = tmp.join("exported_notes.pdf");
        let bytes_written =
            export_notebook_to_pdf(loaded, &pdf_out, PdfExportOptions::default())
                .expect("PDF export should succeed");
        assert!(bytes_written > 400);

        let pdf_bytes = render_notebook_pdf_bytes(loaded, PdfExportOptions::default()).unwrap();
        let pdf_header = String::from_utf8_lossy(&pdf_bytes);
        assert!(pdf_header.starts_with("%PDF-1.7"));
        assert!(pdf_header.contains("/Count 2"));
        assert!(pdf_header.contains("/MediaBox [ 0 0 476.63 635.51 ]"));
        assert!(pdf_header.contains("/CA 0.20 /ca 0.20 /BM /Multiply"));
        assert!(pdf_header.trim_end().ends_with("%%EOF"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_compressed_and_stride_binary_stroke_decoders() {
        let stroke = Stroke {
            tool: PenTool::Ballpoint,
            color: StrokeColor::RED,
            width: 72.0,
            opacity: None,
            width_factors: Vec::new(),
            points: vec![
                StrokePoint { x: 1200.0, y: 2400.0, pressure: 0.5 },
                StrokePoint { x: 1350.0, y: 2490.0, pressure: 0.7 },
                StrokePoint { x: 1520.0, y: 2530.0, pressure: 0.8 },
            ],
        };
        let raw = encode_scribe_stroke_blob(&[stroke]);
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw).unwrap();
        let compressed = enc.finish().unwrap();

        let mut symtab = SymbolTable::new_kfx_default();
        let mut decoded = Vec::new();
        let mut diag = NotebookDiagnostics::default();
        decode_binary_strokes(
            &compressed,
            PenTool::Ballpoint,
            StrokeColor::BLACK,
            None,
            &mut symtab,
            &mut decoded,
            &mut diag,
        );
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].points.len(), 3);
        assert_eq!(decoded[0].color, StrokeColor::RED);
    }

    #[cfg(feature = "sqlite-bundled")]
    #[test]
    fn test_all_templates_pdf_and_random_folder_discovery() {
        let tmp = std::env::temp_dir().join("kindle_scribe_random_folder_test");
        let _ = fs::remove_dir_all(&tmp);
        let random_nb_dir = tmp.join(".notebooks").join("Randomnabe");
        fs::create_dir_all(&random_nb_dir).unwrap();

        let doc = NotebookDocument {
            id: "Randomnabe".to_string(),
            book_id: None,
            title: "Randomnabe".to_string(),
            folder_name: "Randomnabe".to_string(),
            is_pdf_annotation: false,
            pdoc_id: None,
            attached_pdf_path: None,
            attached_pdf_name: None,
            attached_pdf_remote_uri: None,
            source_display_path: String::new(),
            local_nbk_path: None,
            template: PaperTemplate::RuledMedium,
            pages: vec![NotebookPage {
                page_number: 1,
                width: DEFAULT_PAGE_WIDTH,
                height: DEFAULT_PAGE_HEIGHT,
                template: Some(PaperTemplate::RuledMedium),
                embedded_template: None,
                pdf_overlay_rect_pct: None,
                strokes: vec![Stroke {
                    tool: PenTool::Ballpoint,
                    color: StrokeColor::BLACK,
                    width: 68.0,
                    opacity: None,
                    width_factors: Vec::new(),
                    points: vec![
                        StrokePoint { x: 2200.0, y: 3100.0, pressure: 0.7 },
                        StrokePoint { x: 6400.0, y: 3100.0, pressure: 0.8 },
                    ],
                }],
            }],
            modified_label: "2026-12-03".to_string(),
            modified_unix_secs: 0,
            file_size_bytes: 0,
            diagnostics: NotebookDiagnostics::default(),
        };

        let nbk_file = random_nb_dir.join("nbk");
        write_kdf_nbk_file(&nbk_file, &doc).expect("write_kdf_nbk_file failed");

        let found = discover_notebooks(&tmp.display().to_string());
        assert_eq!(found.notebooks.len(), 1);
        assert_eq!(found.notebooks[0].title, "Randomnabe");

        for &tpl in PaperTemplate::ALL {
            let pdf = render_notebook_pdf_bytes(
                &found.notebooks[0],
                PdfExportOptions {
                    template_override: Some(tpl),
                    include_template: true,
                    template_opacity: 1.0,
                    exclude_markers: false,
                },
            )
            .expect("All 10 Kindle Scribe templates should render valid PDF");
            assert!(pdf.starts_with(b"%PDF-1.7"));
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(feature = "sqlite-bundled")]
    #[test]
    fn test_malformed_schema_sqlite_and_raw_btree_fallback() {
        let tmp = std::env::temp_dir().join("kindle_scribe_malformed_schema_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let nbk_file = tmp.join("nbk");

        let doc = NotebookDocument {
            id: "RandomFolder".to_string(),
            book_id: None,
            title: "Malformed Schema Recovery Test".to_string(),
            folder_name: "MalformedFolder".to_string(),
            is_pdf_annotation: false,
            pdoc_id: None,
            attached_pdf_path: None,
            attached_pdf_name: None,
            attached_pdf_remote_uri: None,
            source_display_path: String::new(),
            local_nbk_path: None,
            template: PaperTemplate::SquareGrid,
            pages: vec![NotebookPage {
                page_number: 1,
                width: DEFAULT_PAGE_WIDTH,
                height: DEFAULT_PAGE_HEIGHT,
                template: Some(PaperTemplate::SquareGrid),
                embedded_template: None,
                pdf_overlay_rect_pct: None,
                strokes: vec![Stroke {
                    tool: PenTool::FountainPen,
                    color: StrokeColor::BLUE,
                    width: 90.0,
                    opacity: None,
                    width_factors: Vec::new(),
                    points: vec![
                        StrokePoint { x: 1500.0, y: 2000.0, pressure: 0.6 },
                        StrokePoint { x: 8000.0, y: 9000.0, pressure: 0.9 },
                    ],
                }],
            }],
            modified_label: "2026-12-03".to_string(),
            modified_unix_secs: 0,
            file_size_bytes: 0,
            diagnostics: NotebookDiagnostics::default(),
        };
        write_kdf_nbk_file(&nbk_file, &doc).expect("write_kdf_nbk_file failed");

        // Inject a malformed row (`name=NULL`) into `sqlite_master` that triggers
        // SQLite's exact `malformed database schema (?)` error on normal open.
        {
            let conn = rusqlite::Connection::open(&nbk_file).unwrap();
            conn.execute_batch(
                "PRAGMA writable_schema = ON;
                 INSERT INTO sqlite_master VALUES ('table', NULL, 'x', 2, 'CREATE TABLE x(a)');",
            )
            .unwrap();
        }

        // Verify raw SQLite B-tree reader extracts fragments directly without SQLite C schema parser
        let raw_bytes = fs::read(&nbk_file).unwrap();
        let raw_ext = crate::sqlite_raw::read_sqlite_btree_raw(&raw_bytes)
            .expect("raw sqlite btree reader should succeed");
        assert!(!raw_ext.fragments.is_empty());

        // Verify read_nbk_notebook recovers the notebook cleanly despite malformed sqlite_master
        let parsed = crate::nbk::read_nbk_notebook(&nbk_file, None)
            .expect("read_nbk_notebook should recover malformed schema nbk");
        assert_eq!(parsed.title, "Malformed Schema Recovery Test");
        assert_eq!(parsed.pages.len(), 1);
        assert_eq!(parsed.total_strokes(), 1);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(feature = "sqlite-bundled")]
    #[test]
    fn test_fingerprint_unwrap_and_nmdl_double_delta_strokes() {
        // 1. Test `decode_nmdl_stroke_values` (`0x01 0x01` + u32 count + packed nibbles + double-delta)
        // Encode 3 points: i0=10 -> value=10; i1=+2 -> change=2, value=12; i2=0 -> change=2, value=14
        // Packed nibbles (high nibble first): [0x16, 0x00]
        let blob = vec![
            0x01, 0x01, 0x03, 0x00, 0x00, 0x00, // header + num_vals=3
            0x16, 0x00, // 3 nibbles: 1, 6, 0 (+ padding 0)
            10,   // u8 for i=0
        ];
        let vals = crate::nbk::decode_nmdl_stroke_values(&blob, Some(3)).unwrap();
        assert_eq!(vals, vec![10, 12, 14]);

        // 2. Test `SQLiteFingerprintWrapper` unwrapping (`FA 50 0A 5F` at offset 1024)
        let tmp = std::env::temp_dir().join("kindle_scribe_fingerprint_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let nbk_file = tmp.join("nbk");
        let doc = NotebookDocument {
            id: "FpFolder".to_string(),
            book_id: None,
            title: "Fingerprinted Scribe Note".to_string(),
            folder_name: "FpFolder".to_string(),
            is_pdf_annotation: false,
            pdoc_id: None,
            attached_pdf_path: None,
            attached_pdf_name: None,
            attached_pdf_remote_uri: None,
            source_display_path: String::new(),
            local_nbk_path: None,
            template: PaperTemplate::RuledMedium,
            pages: vec![NotebookPage {
                page_number: 1,
                width: DEFAULT_PAGE_WIDTH,
                height: DEFAULT_PAGE_HEIGHT,
                template: Some(PaperTemplate::RuledMedium),
                embedded_template: None,
                pdf_overlay_rect_pct: None,
                strokes: vec![Stroke {
                    tool: PenTool::Ballpoint,
                    color: StrokeColor::BLACK,
                    width: 55.125,
                    opacity: None,
                    width_factors: Vec::new(),
                    points: vec![
                        StrokePoint { x: 1000.0, y: 1200.0, pressure: 0.75 },
                        StrokePoint { x: 4000.0, y: 1250.0, pressure: 0.75 },
                    ],
                }],
            }],
            modified_label: "2026-12-03".to_string(),
            modified_unix_secs: 0,
            file_size_bytes: 0,
            diagnostics: NotebookDiagnostics::default(),
        };
        write_kdf_nbk_file(&nbk_file, &doc).expect("write_kdf_nbk_file failed");

        // Wrap SQLite bytes with a 1024-byte KDF fingerprint record at offset 1024
        let mut raw = fs::read(&nbk_file).unwrap();
        let mut fp = vec![0xAAu8; 1024];
        fp[0..4].copy_from_slice(b"\xFA\x50\x0A\x5F");
        raw.splice(1024..1024, fp);
        fs::write(&nbk_file, &raw).unwrap();

        let parsed = crate::nbk::read_nbk_notebook(&nbk_file, None)
            .expect("read_nbk_notebook should unwrap KDF fingerprints cleanly");
        assert_eq!(parsed.title, "Fingerprinted Scribe Note");
        assert_eq!(parsed.pages.len(), 1);
        assert_eq!(parsed.total_strokes(), 1);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_notebook_sort_by_last_edited_strokes_and_pages() {
        use crate::model::{sort_notebook_indices, NotebookSortBy};

        let make_doc = |title: &str, mtime: u64, pages: usize, strokes_on_first: usize| {
            let stroke = Stroke {
                tool: PenTool::Ballpoint,
                color: StrokeColor::BLACK,
                width: 60.0,
                opacity: None,
                width_factors: Vec::new(),
                points: vec![
                    StrokePoint { x: 100.0, y: 100.0, pressure: 0.7 },
                    StrokePoint { x: 200.0, y: 200.0, pressure: 0.7 },
                ],
            };
            let mut page_vec = Vec::new();
            for p in 0..pages {
                page_vec.push(NotebookPage {
                    page_number: p + 1,
                    width: DEFAULT_PAGE_WIDTH,
                    height: DEFAULT_PAGE_HEIGHT,
                    template: None,
                    embedded_template: None,
                    pdf_overlay_rect_pct: None,
                    strokes: if p == 0 {
                        vec![stroke.clone(); strokes_on_first]
                    } else {
                        Vec::new()
                    },
                });
            }
            NotebookDocument {
                id: title.to_string(),
                book_id: None,
                title: title.to_string(),
                folder_name: title.to_string(),
                is_pdf_annotation: false,
                pdoc_id: None,
                attached_pdf_path: None,
                attached_pdf_name: None,
                attached_pdf_remote_uri: None,
                    source_display_path: String::new(),
                local_nbk_path: None,
                template: PaperTemplate::Blank,
                pages: page_vec,
                modified_label: "2026-12-04".to_string(),
                modified_unix_secs: mtime,
                file_size_bytes: 0,
                diagnostics: NotebookDiagnostics::default(),
            }
        };

        let docs = vec![
            make_doc("Oldest Many Pages", 100, 10, 5),
            make_doc("Newest Few Strokes", 300, 2, 1),
            make_doc("Middle Most Strokes", 200, 4, 50),
        ];

        let mut idx = vec![0, 1, 2];
        sort_notebook_indices(&docs, &mut idx, NotebookSortBy::LastEdited, true);
        assert_eq!(idx, vec![1, 2, 0]);

        sort_notebook_indices(&docs, &mut idx, NotebookSortBy::Strokes, true);
        assert_eq!(idx, vec![2, 0, 1]);

        sort_notebook_indices(&docs, &mut idx, NotebookSortBy::Pages, true);
        assert_eq!(idx, vec![0, 2, 1]);

        sort_notebook_indices(&docs, &mut idx, NotebookSortBy::Pages, false);
        assert_eq!(idx, vec![1, 2, 0]);
    }

    #[test]
    fn test_full_page_templates_span_edges() {
        use crate::template_render::generate_template_primitives;

        let grid = generate_template_primitives(
            PaperTemplate::SquareGrid,
            DEFAULT_PAGE_WIDTH,
            DEFAULT_PAGE_HEIGHT,
        );
        assert!(!grid.lines.is_empty());
        assert!(grid.lines.iter().any(|l| l.x1 == 0.0 && (l.x2 - DEFAULT_PAGE_WIDTH).abs() < 1.0));
        assert!(grid.lines.iter().any(|l| l.y1 == 0.0 && (l.y2 - DEFAULT_PAGE_HEIGHT).abs() < 1.0));

        let ruled = generate_template_primitives(
            PaperTemplate::RuledMedium,
            DEFAULT_PAGE_WIDTH,
            DEFAULT_PAGE_HEIGHT,
        );
        assert!(!ruled.lines.is_empty());
        assert!(ruled.lines.iter().all(|l| l.x1 == 0.0 && (l.x2 - DEFAULT_PAGE_WIDTH).abs() < 1.0));
    }

    #[test]
    fn test_real_reference_vfo_pdf_overlay_rect_pct() {
        use std::path::Path;
        let nbk_path = Path::new("../reference/nbk");
        let pdf_path = Path::new("../reference/VFO_R1_2026.pdf");
        if !nbk_path.exists() || !pdf_path.exists() {
            return;
        }
        let mut doc = crate::nbk::read_nbk_notebook(nbk_path, None).unwrap();
        assert_eq!(doc.pages.len(), 4);
        assert!(doc.pages[1].pdf_overlay_rect_pct.is_some());
        let [lp, tp, wp, hp] = doc.pages[1].pdf_overlay_rect_pct.unwrap();
        assert!((lp - (-3.0353)).abs() < 0.01);
        assert!(tp.abs() < 0.01);
        assert!((wp - 99.3411).abs() < 0.01);
        assert!((hp - 93.6556).abs() < 0.01);

        doc.is_pdf_annotation = true;
        doc.attached_pdf_path = Some(pdf_path.to_path_buf());
        doc.pages[3].page_number = 1;
        let out_bytes =
            crate::pdf::render_notebook_pdf_bytes(&doc, PdfExportOptions::default()).unwrap();
        assert!(out_bytes.starts_with(b"%PDF-"));

        let single_reassigned = crate::pdf::render_notebook_pdf_bytes_for_pages(
            &doc,
            PdfExportOptions::default(),
            Some(&[3]),
        )
        .unwrap();
        assert!(single_reassigned.starts_with(b"%PDF-"));
        assert!(String::from_utf8_lossy(&single_reassigned).contains("/ScribeGS0"));
    }

    #[test]
    fn test_real_incorrectnote_lasso_fountain_pen_and_grey_marker() {
        use std::path::Path;
        let sample = Path::new("../reference/incorrectnote");
        if !sample.exists() {
            return;
        }
        let doc = crate::nbk::read_nbk_notebook(sample, None)
            .expect("reference/incorrectnote should decode cleanly");
        assert_eq!(doc.pages.len(), 5);

        // 1. Page 1: Lasso-moved `5,5 mol` must be translated to x > 7800 (column 2), not stacked on `0 mol`
        let p1 = &doc.pages[0];
        let has_moved_col2 = p1.strokes.iter().any(|s| {
            s.points
                .iter()
                .all(|pt| pt.x > 7500.0 && pt.x < 11000.0 && pt.y > 1800.0 && pt.y < 2700.0)
        });
        assert!(has_moved_col2, "lasso-moved strokes in col 2 should be translated");

        // 2. Page 2 & 3: Grey marker (`Highlighter`) must default to neutral grey (not yellow)
        let p2_markers: Vec<&Stroke> = doc.pages[1]
            .strokes
            .iter()
            .filter(|s| s.tool == PenTool::Highlighter)
            .collect();
        assert_eq!(p2_markers.len(), 3);
        for m in &p2_markers {
            assert_eq!(m.color, StrokeColor::BLACK, "default Scribe marker should be greyscale");
        }

        // 3. Page 3: Scaled & pasted `K_E = ...` copy (`0.8125x`) must be moved to bottom-right (x > 6500, y > 17000)
        let p3 = &doc.pages[2];
        let has_scaled_pasted = p3.strokes.iter().any(|s| {
            (s.width - 55.125 * 0.812485).abs() < 1.0
                && s.points.iter().any(|pt| pt.x > 6800.0 && pt.y > 17500.0)
        });
        assert!(
            has_scaled_pasted,
            "lasso copy-pasted and scaled strokes should be transformed and width-scaled"
        );

        // 4. Page 5: Fountain Pen (`brush_type == 6`) must preserve `width_factors` modulation (> 1.8x peak)
        let p5 = &doc.pages[4];
        let fp_strokes: Vec<&Stroke> = p5
            .strokes
            .iter()
            .filter(|s| s.tool == PenTool::FountainPen)
            .collect();
        assert!(!fp_strokes.is_empty());
        assert!(
            fp_strokes
                .iter()
                .any(|s| !s.width_factors.is_empty()
                    && s.width_factors.iter().copied().fold(0.0f32, f32::max) > 1.8),
            "Fountain Pen strokes must preserve calligraphic thickness_adjust_factor > 1.8x"
        );

        // 5. PDF export with `exclude_markers: true` must omit `/GS1` highlighter paths
        let pdf_with_markers =
            render_notebook_pdf_bytes(&doc, PdfExportOptions::default()).unwrap();
        let pdf_no_markers = render_notebook_pdf_bytes(
            &doc,
            PdfExportOptions {
                exclude_markers: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(pdf_no_markers.len() < pdf_with_markers.len());
    }

    #[test]
    fn test_real_wronglyrecognized_shapes_dimensions_and_template() {
        use std::path::Path;
        let sample = Path::new("../nbkexamples/wronglyrecognized");
        if !sample.exists() {
            return;
        }
        let doc = crate::nbk::read_nbk_notebook(sample, None)
            .expect("wronglyrecognized should decode cleanly");
        assert_eq!(doc.pages.len(), 1);
        let page = &doc.pages[0];
        // Must stay portrait 15624 x 20832 (must NOT be overwritten by 2142x1554 child rectangle!)
        assert!((page.width - 15624.0).abs() < 1.0, "width={}", page.width);
        assert!((page.height - 20832.0).abs() < 1.0, "height={}", page.height);
        assert_eq!(doc.template, PaperTemplate::SquareGrid);

        // Embedded template geometry from `graph_1860x2480` spans full page edges
        let tpl = page.embedded_template.as_ref().expect("embedded template");
        assert!(tpl.lines.len() >= 50);
        assert!(tpl.lines.iter().any(|l| l.x1.abs() < 1.0 && (l.x2 - 15624.0).abs() < 1.0));
        assert!(tpl.lines.iter().any(|l| l.y1.abs() < 1.0 && (l.y2 - 20832.0).abs() < 1.0));

        // 107 handwritten strokes + 2 rectangle `$250` shapes = 109 strokes
        assert_eq!(page.strokes.len(), 109);

        // Verify both rectangles have left=$59, top=$58 (not swapped!)
        let rects: Vec<&Stroke> = page
            .strokes
            .iter()
            .filter(|s| s.points.len() == 5)
            .collect();
        assert_eq!(rects.len(), 2);

        let has_rect1 = rects.iter().any(|r| {
            let min_x = r.points.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
            let min_y = r.points.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
            (min_x - 2007.6).abs() < 5.0 && (min_y - 11424.0).abs() < 5.0
        });
        let has_rect2 = rects.iter().any(|r| {
            let min_x = r.points.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
            let min_y = r.points.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
            (min_x - 8887.2).abs() < 5.0 && (min_y - 8391.6).abs() < 5.0
        });
        assert!(has_rect1, "Rect1 at (2007.6, 11424.0) missing or misplaced");
        assert!(has_rect2, "Rect2 at (8887.2, 8391.6) missing or misplaced");
    }

    #[test]
    fn test_real_note_nbk_lines_and_template() {
        use std::path::Path;
        let sample = Path::new("../note.nbk");
        if !sample.exists() {
            return;
        }
        let doc = crate::nbk::read_nbk_notebook(sample, None)
            .expect("note.nbk should decode cleanly");
        assert_eq!(doc.pages.len(), 3);
        assert_eq!(doc.template, PaperTemplate::RuledMedium);
        assert_eq!(doc.total_strokes(), 351);
        for page in &doc.pages {
            assert!((page.width - 15624.0).abs() < 1.0);
            assert!((page.height - 20832.0).abs() < 1.0);
            let tpl = page.embedded_template.as_ref().expect("embedded template");
            assert!(tpl.lines.iter().all(|l| l.x1 == 0.0 && (l.x2 - 15624.0).abs() < 1.0));
        }
    }

    #[test]
    fn test_extensionless_nbk_discovery_and_book_id() {
        use std::path::Path;
        let examples_dir = Path::new("../nbkexamples");
        if !examples_dir.exists() {
            return;
        }
        let outcome = discover_notebooks(&examples_dir.display().to_string());
        let titles: Vec<&str> = outcome.notebooks.iter().map(|n| n.title.as_str()).collect();
        assert!(
            outcome
                .notebooks
                .iter()
                .any(|n| n.id == "thisnotebooknameisVerwanteSnelheden"),
            "folder scan should discover extensionless KDF nbk file, got: {titles:?}"
        );
        assert!(
            outcome
                .notebooks
                .iter()
                .any(|n| n.id == "wronglyrecognized"),
            "folder scan should discover wronglyrecognized, got: {titles:?}"
        );

        let verwante = outcome
            .notebooks
            .iter()
            .find(|n| n.id == "thisnotebooknameisVerwanteSnelheden")
            .unwrap();
        assert_eq!(
            verwante.folder_name,
            "thisnotebooknameisVerwanteSnelheden"
        );
        assert_eq!(
            verwante.title, verwante.modified_label,
            "unnamed notebooks should display their timestamp as primary title"
        );
        assert!(
            verwante.title.contains(':'),
            "timestamp title should include hours and minutes (YYYY-MM-DD HH:MM), got: {}",
            verwante.title
        );
        assert_eq!(
            verwante.book_id.as_deref(),
            Some("bI4EIKCJSouLG7LU5I6hAQ0")
        );
        assert!(!verwante.pages.is_empty());
        assert!(verwante.total_strokes() > 0);
    }

    #[test]
    fn test_template_opacity_and_selected_pages_pdf_export() {
        use std::path::Path;
        let sample = Path::new("../note.nbk");
        if !sample.exists() {
            return;
        }
        let doc = crate::nbk::read_nbk_notebook(sample, None)
            .expect("note.nbk should decode cleanly");
        assert_eq!(doc.pages.len(), 3);

        let pdf_bytes = render_notebook_pdf_bytes_for_pages(
            &doc,
            PdfExportOptions {
                template_override: None,
                include_template: true,
                template_opacity: 0.35,
                exclude_markers: false,
            },
            Some(&[0, 2]),
        )
        .expect("selected pages PDF export should succeed");

        let pdf_text = String::from_utf8_lossy(&pdf_bytes);
        assert!(pdf_text.contains("/Count 2"));
        assert!(pdf_text.contains("/GS4 << /Type /ExtGState /CA 0.35 /ca 0.35 /BM /Normal >>"));

        // Decompress the first `/FlateDecode` content stream and verify `q /GS4 gs` is emitted
        let stream_marker = b"stream\n";
        let end_marker = b"\nendstream";
        let start = pdf_bytes
            .windows(stream_marker.len())
            .position(|w| w == stream_marker)
            .unwrap()
            + stream_marker.len();
        let end = pdf_bytes[start..]
            .windows(end_marker.len())
            .position(|w| w == end_marker)
            .unwrap()
            + start;
        let mut decoder = flate2::read::ZlibDecoder::new(&pdf_bytes[start..end]);
        let mut decoded_stream = String::new();
        std::io::Read::read_to_string(&mut decoder, &mut decoded_stream).unwrap();
        assert!(
            decoded_stream.contains("q /GS4 gs"),
            "decompressed page stream should apply /GS4 template opacity"
        );

        let empty_err = render_notebook_pdf_bytes_for_pages(
            &doc,
            PdfExportOptions::default(),
            Some(&[]),
        );
        assert!(empty_err.is_err());
    }

    #[cfg(feature = "sqlite-bundled")]
    #[test]
    fn test_pdoc_classification_and_documents_pdf_linking() {
        let tmp = std::env::temp_dir().join("kindle_scribe_pdoc_linking_test");
        let _ = fs::remove_dir_all(&tmp);
        let storage = tmp.join("Internal Storage");
        let notebooks_dir = storage.join(".notebooks");
        let docs_dir = storage.join("documents");

        let standalone_dir = notebooks_dir.join("standalone-note-001");
        let pdoc_nb_dir = notebooks_dir.join("rnd778899!!PDOC!!notebook");
        let pdf_sdr_dir = docs_dir.join("Lecture_Notes");
        let pdf_pdoc_1 = pdf_sdr_dir.join("rnd778899!!PDOC");
        let pdf_pdoc_2 = pdf_sdr_dir.join("other000!!PDOC");

        fs::create_dir_all(&standalone_dir).unwrap();
        fs::create_dir_all(&pdoc_nb_dir).unwrap();
        fs::create_dir_all(&pdf_pdoc_1).unwrap();
        fs::create_dir_all(&pdf_pdoc_2).unwrap();

        let original_pdf = docs_dir.join("Lecture_Notes.pdf");
        fs::write(&original_pdf, b"%PDF-1.4\n%%EOF\n").unwrap();

        let standalone_doc = NotebookDocument {
            id: "standalone-note-001".to_string(),
            book_id: None,
            title: "My Standalone Note".to_string(),
            folder_name: "standalone-note-001".to_string(),
            is_pdf_annotation: false,
            pdoc_id: None,
            attached_pdf_path: None,
            attached_pdf_name: None,
            attached_pdf_remote_uri: None,
            source_display_path: String::new(),
            local_nbk_path: None,
            template: PaperTemplate::RuledMedium,
            pages: vec![NotebookPage {
                page_number: 1,
                width: DEFAULT_PAGE_WIDTH,
                height: DEFAULT_PAGE_HEIGHT,
                template: None,
                embedded_template: None,
                pdf_overlay_rect_pct: None,
                strokes: Vec::new(),
            }],
            modified_label: "2026-12-06".to_string(),
            modified_unix_secs: 100,
            file_size_bytes: 0,
            diagnostics: NotebookDiagnostics::default(),
        };

        let mut pdoc_doc = standalone_doc.clone();
        pdoc_doc.id = "rnd778899".to_string();
        pdoc_doc.title = String::new();
        pdoc_doc.folder_name = "rnd778899".to_string();
        pdoc_doc.is_pdf_annotation = true;
        pdoc_doc.pdoc_id = Some("rnd778899".to_string());

        write_kdf_nbk_file(&standalone_dir.join("nbk"), &standalone_doc).unwrap();
        write_kdf_nbk_file(&pdoc_nb_dir.join("nbk"), &pdoc_doc).unwrap();

        let found = discover_notebooks(&storage.display().to_string());
        assert_eq!(found.notebooks.len(), 2);

        let st = found
            .notebooks
            .iter()
            .find(|n| !n.is_pdf_annotation)
            .expect("should find standalone note");
        assert!(!st.is_pdf_annotation);
        assert!(st.attached_pdf_path.is_none());

        let ann = found
            .notebooks
            .iter()
            .find(|n| n.is_pdf_annotation)
            .expect("should find PDOC PDF annotation note");
        assert!(ann.is_pdf_annotation);
        assert_eq!(ann.pdoc_id.as_deref(), Some("rnd778899"));
        assert_eq!(ann.attached_pdf_name.as_deref(), Some("Lecture_Notes.pdf"));
        assert_eq!(ann.attached_pdf_path.as_deref(), Some(original_pdf.as_path()));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_pdf_annotation_overlay_draws_notes_over_original_pdf() {
        let tmp = std::env::temp_dir().join("kindle_scribe_pdf_overlay_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // Build a valid 2-page original PDF
        let mut orig_doc = NotebookDocument {
            id: "orig_pdf_base".to_string(),
            book_id: None,
            title: "Original Base PDF".to_string(),
            folder_name: "orig_pdf_base".to_string(),
            is_pdf_annotation: false,
            pdoc_id: None,
            attached_pdf_path: None,
            attached_pdf_name: None,
            attached_pdf_remote_uri: None,
            source_display_path: String::new(),
            local_nbk_path: None,
            template: PaperTemplate::RuledMedium,
            pages: vec![
                NotebookPage {
                    page_number: 1,
                    width: DEFAULT_PAGE_WIDTH,
                    height: DEFAULT_PAGE_HEIGHT,
                    template: Some(PaperTemplate::RuledMedium),
                    embedded_template: None,
                    pdf_overlay_rect_pct: None,
                    strokes: Vec::new(),
                },
                NotebookPage {
                    page_number: 2,
                    width: DEFAULT_PAGE_WIDTH,
                    height: DEFAULT_PAGE_HEIGHT,
                    template: Some(PaperTemplate::SquareGrid),
                    embedded_template: None,
                    pdf_overlay_rect_pct: None,
                    strokes: Vec::new(),
                },
            ],
            modified_label: "2026-12-06".to_string(),
            modified_unix_secs: 0,
            file_size_bytes: 0,
            diagnostics: NotebookDiagnostics::default(),
        };
        let orig_pdf_path = tmp.join("OriginalDoc.pdf");
        crate::pdf::export_notebook_to_pdf(
            &orig_doc,
            &orig_pdf_path,
            PdfExportOptions::default(),
        )
        .unwrap();

        // Now annotate page 1 & page 2 with highlighter + pen strokes
        orig_doc.is_pdf_annotation = true;
        orig_doc.pdoc_id = Some("xyz123".to_string());
        orig_doc.attached_pdf_path = Some(orig_pdf_path.clone());
        orig_doc.attached_pdf_name = Some("OriginalDoc.pdf".to_string());
        orig_doc.pages[0].strokes.push(Stroke {
            tool: PenTool::Highlighter,
            color: StrokeColor::YELLOW,
            width: 300.0,
            opacity: None,
            width_factors: Vec::new(),
            points: vec![
                StrokePoint { x: 2000.0, y: 2000.0, pressure: 0.7 },
                StrokePoint { x: 8000.0, y: 2000.0, pressure: 0.7 },
            ],
        });
        orig_doc.pages[1].strokes.push(Stroke {
            tool: PenTool::Ballpoint,
            color: StrokeColor::RED,
            width: 80.0,
            opacity: None,
            width_factors: Vec::new(),
            points: vec![
                StrokePoint { x: 2500.0, y: 3000.0, pressure: 0.8 },
                StrokePoint { x: 7500.0, y: 5000.0, pressure: 0.8 },
            ],
        });

        let overlaid_bytes =
            render_notebook_pdf_bytes(&orig_doc, PdfExportOptions::default())
                .expect("PDF overlay export should succeed");
        let overlaid_txt = String::from_utf8_lossy(&overlaid_bytes);
        assert!(overlaid_txt.contains("/ScribeGS1"));
        assert!(overlaid_txt.contains("/Prev "));
        assert!(overlaid_txt.trim_end().ends_with("%%EOF"));

        let overlaid_path = tmp.join("Overlaid.pdf");
        fs::write(&overlaid_path, &overlaid_bytes).unwrap();
        if let Some(pg_count) = crate::pdf_bg::probe_pdf_page_count(&overlaid_path) {
            assert_eq!(pg_count, 2, "overlaid PDF must retain all 2 original pages");
        }

        // Also test exporting only selected page [0]
        let single_bytes = render_notebook_pdf_bytes_for_pages(
            &orig_doc,
            PdfExportOptions::default(),
            Some(&[0]),
        )
        .expect("single-page overlaid PDF export should succeed");
        let single_path = tmp.join("OverlaidSingle.pdf");
        fs::write(&single_path, &single_bytes).unwrap();
        if let Some(pg_count) = crate::pdf_bg::probe_pdf_page_count(&single_path) {
            assert_eq!(pg_count, 1, "selected-page overlaid PDF must have 1 page");
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(feature = "sqlite-bundled")]
    #[test]
    fn test_lazy_stub_discovery_newest_first_and_on_demand_pdoc_linking() {
        use std::collections::HashSet;
        use std::thread::sleep;
        use std::time::Duration;

        let tmp = std::env::temp_dir().join("kindle_scribe_lazy_discovery_test");
        let _ = fs::remove_dir_all(&tmp);
        let notebooks_dir = tmp.join("Internal Storage").join(".notebooks");
        let docs_dir = tmp.join("Internal Storage").join("documents");

        let old_dir = notebooks_dir.join("old-standalone-uuid");
        let new_dir = notebooks_dir.join("new-standalone-uuid");
        let pdoc_dir = notebooks_dir.join("pdoc999!!PDOC!!notebook");
        let pdf_doc_dir = docs_dir.join("MyBook");
        fs::create_dir_all(&old_dir).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        fs::create_dir_all(&pdoc_dir).unwrap();
        fs::create_dir_all(pdf_doc_dir.join("pdoc999!!PDOC")).unwrap();

        let make_doc = |id: &str, tpl: PaperTemplate, is_pdoc: bool| NotebookDocument {
            id: id.to_string(),
            book_id: None,
            title: id.to_string(),
            folder_name: id.to_string(),
            is_pdf_annotation: is_pdoc,
            pdoc_id: is_pdoc.then(|| id.to_string()),
            attached_pdf_path: None,
            attached_pdf_name: None,
            attached_pdf_remote_uri: None,
            source_display_path: String::new(),
            local_nbk_path: None,
            template: tpl,
            pages: vec![NotebookPage::empty_with_template(1, tpl)],
            modified_label: "2026-12-09".to_string(),
            modified_unix_secs: 0,
            file_size_bytes: 0,
            diagnostics: NotebookDiagnostics::default(),
        };

        // Write older note first, wait >1s so mtime seconds differ, then write newer note & PDOC
        write_kdf_nbk_file(
            &old_dir.join("nbk"),
            &make_doc("old-standalone-uuid", PaperTemplate::RuledMedium, false),
        )
        .unwrap();
        // Write an unparsed dummy PDOC nbk file to prove stub indexing does NOT open/parse PDOCs
        fs::write(pdoc_dir.join("nbk"), b"not-parsed-during-stub-discovery").unwrap();
        fs::write(docs_dir.join("MyBook.pdf"), b"%PDF-1.4\n%%EOF\n").unwrap();

        sleep(Duration::from_millis(1100));

        write_kdf_nbk_file(
            &new_dir.join("nbk"),
            &make_doc("new-standalone-uuid", PaperTemplate::DotGrid, false),
        )
        .unwrap();

        // 1. Fast metadata-only stub discovery: must succeed without failing on dummy PDOC nbk,
        //    and must order newest standalone note BEFORE older standalone note.
        let outcome = crate::mtp::discover_notebook_stubs(&tmp.display().to_string());
        let standalone_ids: Vec<&str> = outcome
            .stubs
            .iter()
            .filter(|s| !s.is_pdf_annotation)
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(
            standalone_ids,
            vec!["new-standalone-uuid", "old-standalone-uuid"],
            "newest note taken must appear first"
        );
        let pdoc_stubs: Vec<_> = outcome
            .stubs
            .iter()
            .filter(|s| s.is_pdf_annotation)
            .collect();
        assert_eq!(pdoc_stubs.len(), 1);
        assert_eq!(pdoc_stubs[0].pdoc_id.as_deref(), Some("pdoc999"));

        // Placeholder document starts blank before lazy load (no premature template shown)
        let placeholder = outcome.stubs[0].to_placeholder_document();
        assert!(placeholder.pages.is_empty());
        assert_eq!(placeholder.template, PaperTemplate::Blank);

        // 2. Load only the newest standalone stub on demand -> reveals its real DotGrid template
        let newest_stub = outcome
            .stubs
            .iter()
            .find(|s| s.id == "new-standalone-uuid")
            .unwrap();
        let loaded_newest = crate::mtp::load_stub_notebook(newest_stub)
            .expect("loading newest standalone stub should succeed");
        assert_eq!(loaded_newest.template, PaperTemplate::DotGrid);

        // 3. On-demand PDOC PDF index (triggered only when entering Annotation on PDF's)
        let mut needed = HashSet::new();
        needed.insert("pdoc999".to_string());
        let docs_ctx = outcome.documents_context.expect("documents_context expected");
        let pdf_index = crate::mtp::build_pdf_attachment_index(&docs_ctx, &needed);
        let mut pdoc_doc = make_doc("pdoc999", PaperTemplate::Blank, true);
        crate::mtp::attach_pdf_from_index(&pdf_index, &mut pdoc_doc);
        assert_eq!(pdoc_doc.attached_pdf_name.as_deref(), Some("MyBook.pdf"));
        assert!(pdoc_doc.attached_pdf_path.is_some());

        let _ = fs::remove_dir_all(&tmp);
    }
}
