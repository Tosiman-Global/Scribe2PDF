use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct RenderedPdfPage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Renders a 1-based page of `pdf_path` to RGBA8 pixels (via `pdftoppm -png` + `png` crate)
/// with caching in `/tmp/kindle_scribe_pdf_bg_cache` keyed by path, mtime, page, and target size.
pub fn render_pdf_page_rgba(
    pdf_path: &Path,
    page_1_based: usize,
    scale_to_px: u32,
) -> Result<RenderedPdfPage, String> {
    if !pdf_path.is_file() {
        return Err(format!("PDF file not found: {}", pdf_path.display()));
    }

    let page_num = page_1_based.max(1);
    let mtime_secs = fs::metadata(pdf_path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut hasher = DefaultHasher::new();
    pdf_path.hash(&mut hasher);
    mtime_secs.hash(&mut hasher);
    page_num.hash(&mut hasher);
    scale_to_px.hash(&mut hasher);
    let key = hasher.finish();

    let cache_dir = std::env::temp_dir().join("kindle_scribe_pdf_bg_cache");
    let _ = fs::create_dir_all(&cache_dir);
    let prefix = cache_dir.join(format!("page_{key:016x}"));
    let cached_png = PathBuf::from(format!("{}.png", prefix.display()));

    if !cached_png.is_file() {
        let pdftoppm_bin = find_poppler_tool("pdftoppm");
        debug_log!(
            "PDF_BG",
            "Rasterizing '{}' page {} at {}px via {}",
            pdf_path.display(),
            page_num,
            scale_to_px,
            pdftoppm_bin.display()
        );
        let pdftoppm_res = Command::new(&pdftoppm_bin)
            .args([
                "-png",
                "-singlefile",
                "-f",
                &page_num.to_string(),
                "-l",
                &page_num.to_string(),
                "-scale-to",
                &scale_to_px.to_string(),
            ])
            .arg(pdf_path)
            .arg(&prefix)
            .output();

        let poppler_ok = matches!(&pdftoppm_res, Ok(out) if out.status.success() && cached_png.is_file());
        if !poppler_ok {
            #[cfg(windows)]
            {
                debug_log!(
                    "PDF_BG",
                    "pdftoppm unavailable/failed on Windows, falling back to Windows.Data.Pdf WinRT"
                );
                render_pdf_page_windows_winrt(pdf_path, page_num, scale_to_px, &cached_png)?;
            }
            #[cfg(not(windows))]
            {
                let err_msg = match pdftoppm_res {
                    Ok(out) => format!(
                        "pdftoppm failed on '{}' page {}: {}",
                        pdf_path.display(),
                        page_num,
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                    Err(e) => format!("Failed running pdftoppm: {e}"),
                };
                debug_log!("PDF_BG", "{err_msg}");
                return Err(err_msg);
            }
        }
    }

    let png_bytes =
        fs::read(&cached_png).map_err(|e| format!("Cannot read rendered PNG: {e}"))?;
    decode_png_to_rgba(&png_bytes)
}

#[cfg(windows)]
fn render_pdf_page_windows_winrt(
    pdf_path: &Path,
    page_1_based: usize,
    scale_to_px: u32,
    out_png: &Path,
) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let abs_pdf = fs::canonicalize(pdf_path).unwrap_or_else(|_| pdf_path.to_path_buf());
    let pdf_escaped = abs_pdf.to_string_lossy().replace('\'', "''");
    let out_escaped = out_png.to_string_lossy().replace('\'', "''");
    let page_0 = page_1_based.saturating_sub(1);

    let ps_script = format!(
        "$ErrorActionPreference = 'Stop';\
         Add-Type -AssemblyName System.Runtime.WindowsRuntime;\
         $asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {{ $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' }})[0];\
         $asTaskAction = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {{ $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncAction' }})[0];\
         Function Await($WinRtTask, $ResultType) {{ $netTask = $asTaskGeneric.MakeGenericMethod($ResultType).Invoke($null, @($WinRtTask)); $netTask.Wait(-1) | Out-Null; $netTask.Result }};\
         Function AwaitAction($WinRtTask) {{ $netTask = $asTaskAction.Invoke($null, @($WinRtTask)); $netTask.Wait(-1) | Out-Null }};\
         [Windows.Storage.StorageFile, Windows.Storage, ContentType=WindowsRuntime] | Out-Null;\
         [Windows.Data.Pdf.PdfDocument, Windows.Data.Pdf, ContentType=WindowsRuntime] | Out-Null;\
         [Windows.Data.Pdf.PdfPageRenderOptions, Windows.Data.Pdf, ContentType=WindowsRuntime] | Out-Null;\
         [Windows.Storage.Streams.InMemoryRandomAccessStream, Windows.Storage.Streams, ContentType=WindowsRuntime] | Out-Null;\
         $file = Await ([Windows.Storage.StorageFile]::GetFileFromPathAsync('{pdf_escaped}')) ([Windows.Storage.StorageFile]);\
         $pdf = Await ([Windows.Data.Pdf.PdfDocument]::LoadFromFileAsync($file)) ([Windows.Data.Pdf.PdfDocument]);\
         $idx = [Math]::Min([uint32]{page_0}, [uint32]($pdf.PageCount - 1));\
         $page = $pdf.GetPage($idx);\
         $sz = $page.Size;\
         $opts = New-Object Windows.Data.Pdf.PdfPageRenderOptions;\
         if ($sz.Height -ge $sz.Width) {{ $opts.DestinationHeight = [uint32]{scale_to_px}; $opts.DestinationWidth = [uint32][Math]::Max(1, [Math]::Round($sz.Width * ({scale_to_px} / [double]$sz.Height))); }} else {{ $opts.DestinationWidth = [uint32]{scale_to_px}; $opts.DestinationHeight = [uint32][Math]::Max(1, [Math]::Round($sz.Height * ({scale_to_px} / [double]$sz.Width))); }};\
         $opts.BackgroundColor = [Windows.UI.Colors]::White;\
         $stream = New-Object Windows.Storage.Streams.InMemoryRandomAccessStream;\
         AwaitAction ($page.RenderToStreamAsync($stream, $opts));\
         $stream.Seek(0);\
         $netStream = [System.IO.WindowsRuntimeStreamExtensions]::AsStreamForRead($stream);\
         $fs = [System.IO.File]::Create('{out_escaped}');\
         $netStream.CopyTo($fs);\
         $fs.Dispose(); $netStream.Dispose(); $stream.Dispose(); $page.Dispose();"
    );

    let out = Command::new("powershell")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_script])
        .output()
        .map_err(|e| format!("Failed launching PowerShell Windows.Data.Pdf: {e}"))?;

    if !out.status.success() || !out_png.is_file() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = format!(
            "Windows.Data.Pdf failed on '{}' page {}: {}",
            pdf_path.display(),
            page_1_based,
            stderr.trim()
        );
        debug_log!("PDF_BG", "{msg}");
        return Err(msg);
    }
    Ok(())
}

pub fn decode_png_to_rgba(png_bytes: &[u8]) -> Result<RenderedPdfPage, String> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("PNG header error: {e}"))?;
    let mut buf = vec![0; reader.output_buffer_size().unwrap_or(0)];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("PNG decode error: {e}"))?;
    let bytes = &buf[..info.buffer_size()];

    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for chunk in bytes.chunks_exact(3) {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for chunk in bytes.chunks_exact(2) {
                out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for &g in bytes {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        other => {
            return Err(format!("Unsupported PNG color type: {other:?}"));
        }
    };

    Ok(RenderedPdfPage {
        width: info.width,
        height: info.height,
        rgba,
    })
}

fn find_poppler_tool(name: &str) -> PathBuf {
    #[cfg(windows)]
    let exe_name = format!("{name}.exe");
    #[cfg(not(windows))]
    let exe_name = name.to_string();

    if let Ok(cur_exe) = std::env::current_exe() {
        if let Some(dir) = cur_exe.parent() {
            let sibling = dir.join(&exe_name);
            if sibling.is_file() {
                return sibling;
            }
            let poppler_sub = dir.join("poppler").join("bin").join(&exe_name);
            if poppler_sub.is_file() {
                return poppler_sub;
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        for dir in [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            "/opt/local/bin",
        ] {
            let p = Path::new(dir).join(&exe_name);
            if p.is_file() {
                return p;
            }
        }
    }

    #[cfg(windows)]
    {
        for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA", "USERPROFILE"] {
            if let Ok(base) = std::env::var(env_key) {
                let b = Path::new(&base);
                for sub in [
                    "poppler/Library/bin",
                    "poppler/bin",
                    "scoop/apps/poppler/current/bin",
                ] {
                    let p = b.join(sub).join(&exe_name);
                    if p.is_file() {
                        return p;
                    }
                }
            }
        }
    }

    PathBuf::from(exe_name)
}

pub fn probe_pdf_page_count(pdf_path: &Path) -> Option<usize> {
    let pdfinfo_bin = find_poppler_tool("pdfinfo");
    if let Ok(out) = Command::new(&pdfinfo_bin).arg(pdf_path).output() {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                if let Some(rest) = line.strip_prefix("Pages:") {
                    if let Ok(n) = rest.trim().parse::<usize>() {
                        return Some(n);
                    }
                }
            }
        }
    }

    // Pure-Rust fallback if Poppler's pdfinfo is not installed (e.g. default Windows/macOS)
    let bytes = fs::read(pdf_path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut max_count: Option<usize> = None;
    let mut search_from = 0usize;
    while let Some(pos) = text[search_from..].find("/Type") {
        let abs = search_from + pos;
        let window_end = (abs + 220).min(text.len());
        let window = &text[abs..window_end];
        if window.contains("/Pages") {
            if let Some(cpos) = window.find("/Count") {
                let after = window[cpos + 6..].trim_start();
                let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(n) = num_str.parse::<usize>() {
                    if n > 0 {
                        max_count = Some(max_count.map(|m| m.max(n)).unwrap_or(n));
                    }
                }
            }
        }
        search_from = abs + 5;
    }
    max_count
}
