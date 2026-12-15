# Kindle Scribe Notebook PDF Converter (Scribe2PDF)

![Kindle Scribe Notebook Studio Application Preview](Screenshots/Screenshot.png)

A native Rust desktop GUI and CLI tool for converting proprietary Amazon Kindle Scribe (3rd generation) `.nbk` notebook files directly into crisp, vector PDF documents.

---

## 🚀 Precompiled Binaries / Downloads

Precompiled standalone executables are included in this repository and on the [GitHub Releases](https://github.com/Tosiman-Global/Scribe2PDF/releases) page. No Rust compiler, web browser, or Python environment is required to run them.

| Platform | Executable Path | Description |
| :--- | :--- | :--- |
| **Linux (x86_64)** | [`./app/kindle-scribe-nbk-exporter`](./app/kindle-scribe-nbk-exporter) | Standalone Linux desktop binary |
| **Windows (x86_64)** | [`./app/kindle-scribe-nbk-exporter.exe`](./app/kindle-scribe-nbk-exporter.exe) | Standalone Windows `.exe` application |

### Running the Executable

#### Linux
```bash
# Make executable and launch GUI
chmod +x ./app/kindle-scribe-nbk-exporter
./app/kindle-scribe-nbk-exporter
```

#### Windows
Double-click `kindle-scribe-nbk-exporter.exe` inside the `app/` folder or run from Command Prompt:
```cmd
.\app\kindle-scribe-nbk-exporter.exe
```

---

## ✨ Features

- **Visual Paper-Template Greeting Shelf**: Renders notebook thumbnails showing actual handwritten Scribe strokes and warm paper templates.
- **Pure-Rust KDF + Ion Engine**: Integrated SQLite 3 + Binary Amazon Ion 1.0 + KFX `YJ_symbols` parser.
- **Vector PDF 1.7 Export**: Converts 2520 PPI sub-pixel stroke coordinates to 72 DPI PDF points with calligraphic Fountain Pen strokes, 20% opacity highlighters/markers, and 10 paper background templates.
- **PDF Annotation Support (`PDOC`)**: Renders strokes directly over original PDFs for notes taken on PDF documents.
- **Settings & Marker Controls**: In-app settings menu (Material Icon `\u{e8b8}`) with configurable export directory, template opacity slider, and a toggle to remove grey marker/highlighter indications on export.
- **Terminal Debugging Output**: Automatic timestamped debug logging (`[DEBUG +0.001s] [NBK] ...`) when run from a terminal (with `--debug` / `-v` and `--quiet` / `-q` controls).

---

## 💻 Command-Line Interface (CLI)

```bash
# List all notebooks on connected Kindle or local folder
./app/kindle-scribe-nbk-exporter --list "mtp:/Kindle Scribe/Internal Storage/"

# Export a single notebook or folder to PDF
./app/kindle-scribe-nbk-exporter --export input.nbk output.pdf

# Export to PDF without highlighter/marker indications
./app/kindle-scribe-nbk-exporter --export input.nbk output.pdf --no-markers
```

---

## 🛠️ Building From Source

```bash
cd app

# Build native Linux release binary
cargo build --release

# Build both Linux and Windows .exe release binaries
./build-targets.sh
```

---

## 📋 Planned features

HEAD
```text
.
├── README.md
├── HOW_IT_WORKS.md
├── Screenshots/
│   └── Screenshot.png
├── app/
│   ├── Cargo.toml
│   ├── build.rs
│   ├── build-targets.sh
│   ├── kindle-scribe-nbk-exporter      # Precompiled Linux x86_64 binary
│   ├── kindle-scribe-nbk-exporter.exe  # Precompiled Windows x86_64 executable
│   └── src/
│       ├── main.rs
│       ├── ui.rs
│       ├── mtp.rs
│       ├── nbk.rs
│       ├── ion.rs
│       ├── pdf.rs
│       ├── pdf_bg.rs
│       ├── model.rs
│       ├── debug.rs
│       └── template_render.rs
```
=======
- [ ] Ability to change notes (Delete pages, reorder pages, remove documents) straight from the app
- [ ] Auto sync notes to a given directory on the PC
- [ ] OCR detection: Recognize text
- [ ] App optimisation

---

## Important notice

Currently I own only a black and white edition of the Kindle Scribe (3rd gen). I cannot guarantee if colors are going to work when exporting using the colorsoft one

---

## Technical

If you are curious how the programm works you can read [this document](HOW_IT_WORKS)
