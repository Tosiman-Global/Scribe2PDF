# Kindle Scribe Notebook PDF Converter

![Kindle Scribe Notebook Studio Application Preview](Screenshots/Screenshot.png)

A compiled native Rust desktop tool converting proprietary Amazon Kindle Scribe (3rd generation) .nbk files from `mtp:/Kindle Scribe/Internal Storage/.notebooks` into crisp vector `.pdf` documents.
Compiled Native Executable

Run the compiled Linux desktop application directly (no web browser or Python environment required):

$$ ./kindle-scribe-nbk-exporter $$

Supported input

    Connected Kindle Scribe via MTP: mtp:/Kindle Scribe/Internal Storage/.notebooks/<UUID>!!PDOC!!notebook/nbk
    Local hidden .notebooks directories or standalone nbk / .nbk SQLite KDF files

Features

- Visual Paper-Template Greeting Shelf: Greets you on launch with miniature rendered paper templates and handwritten strokes from your Kindle Scribe.
- Native Save File Dialog: Prompts where to save the exported .pdf file when clicking Export as PDF….
- Pure-Rust KDF + Ion Engine: Bundled SQLite 3 + Binary Amazon Ion 1.0 + KFX YJ_symbols parser (replaces external Python kfxlib plugin).
- Vector PDF 1.7 Output: Converts 2520 PPI sub-pixel stroke coordinates to 72 DPI PDF points with 20% opacity highlighters and 10 paper templates.
- Ability to export notes that re taken on PDF's

## Usage
GUI Mode (recommended for beginners)

./kindle-scribe-nbk-exporter

Command-Line Interface (CLI)

./target/release/kindle-scribe-nbk-exporter --list "mtp:/Kindle Scribe/Internal Storage/"
./target/release/kindle-scribe-nbk-exporter --export input.nbk output.pdf

NBK File Structure

Each Kindle Scribe notebook directory contains an SQLite 3 KDF database named nbk alongside nbk-journal, storing binary Amazon Ion fragments and 2520 PPI stroke media blobs.
Directory Structure

app/
├── Cargo.toml
├── kindle-scribe-nbk-exporter
└── src/
    ├── main.rs
    ├── ui.rs
    ├── mtp.rs
    ├── nbk.rs
    ├── ion.rs
    ├── yj_symbols.rs
    ├── template_render.rs
    ├── pdf.rs
    └── dialogs.rs