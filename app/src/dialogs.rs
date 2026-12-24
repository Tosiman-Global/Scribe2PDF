use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;

/// Prompts the user for where to save the exported `.pdf` file using native XDG Desktop Portal (`rfd`),
/// falling back to `kdialog` or `zenity` if the portal service is unavailable.
pub fn prompt_save_pdf_dialog(suggested_filename: &str, start_dir: Option<&Path>) -> Option<PathBuf> {
    let clean_name = ensure_pdf_extension(suggested_filename);
    let default_dir = start_dir
        .map(|p| p.to_path_buf())
        .or_else(default_documents_or_home_dir);

    // 1. Native XDG Desktop Portal via `rfd`
    let mut dialog = rfd::FileDialog::new()
        .set_title("Export Kindle Scribe Notebook as PDF")
        .set_file_name(&clean_name)
        .add_filter("PDF Document (*.pdf)", &["pdf"]);
    if let Some(ref dir) = default_dir {
        dialog = dialog.set_directory(dir);
    }
    if let Some(chosen) = dialog.save_file() {
        return Some(with_pdf_ext(chosen));
    }

    // 2. Fallback: KDE `kdialog` if `rfd` returned None ONLY when portal isn't running
    // Note: If the user explicitly cancelled `rfd`, we shouldn't pop a second dialog!
    // We only try `kdialog`/`zenity` via `prompt_save_pdf_cli_fallback` when explicitly requested.
    None
}

/// Optional CLI dialog helper (`kdialog` / `zenity`) if XDG desktop portal is absent on Linux.
#[cfg(target_os = "linux")]
pub fn prompt_save_pdf_cli_fallback(suggested_filename: &str) -> Option<PathBuf> {
    let clean_name = ensure_pdf_extension(suggested_filename);
    let initial = default_documents_or_home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(&clean_name);

    if let Ok(out) = Command::new("kdialog")
        .args([
            "--title",
            "Export Kindle Scribe Notebook as PDF",
            "--getsavefilename",
            &initial.to_string_lossy(),
            "application/pdf",
        ])
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(with_pdf_ext(PathBuf::from(p)));
            }
        }
        return None;
    }

    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            "--save",
            "--confirm-overwrite",
            "--title=Export Kindle Scribe Notebook as PDF",
            &format!("--filename={}", initial.to_string_lossy()),
        ])
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(with_pdf_ext(PathBuf::from(p)));
            }
        }
    }

    None
}

#[cfg(not(target_os = "linux"))]
pub fn prompt_save_pdf_cli_fallback(_suggested_filename: &str) -> Option<PathBuf> {
    None
}

pub fn prompt_export_folder_dialog(start_dir: Option<&Path>) -> Option<PathBuf> {
    let default_dir = start_dir
        .map(|p| p.to_path_buf())
        .or_else(default_documents_or_home_dir);

    let mut dialog = rfd::FileDialog::new()
        .set_title("Choose Destination Folder for Bulk PDF Export");
    if let Some(ref dir) = default_dir {
        dialog = dialog.set_directory(dir);
    }
    if let Some(folder) = dialog.pick_folder() {
        return Some(folder);
    }

    #[cfg(target_os = "linux")]
    if std::env::var("DBUS_SESSION_BUS_ADDRESS").is_err() {
        if let Ok(out) = Command::new("kdialog")
            .args([
                "--title",
                "Choose Destination Folder for Bulk PDF Export",
                "--getexistingdirectory",
            ])
            .output()
        {
            if out.status.success() {
                let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !p.is_empty() {
                    return Some(PathBuf::from(p));
                }
            }
        }
        if let Ok(out) = Command::new("zenity")
            .args([
                "--file-selection",
                "--directory",
                "--title=Choose Destination Folder for Bulk PDF Export",
            ])
            .output()
        {
            if out.status.success() {
                let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !p.is_empty() {
                    return Some(PathBuf::from(p));
                }
            }
        }
    }

    None
}

pub fn prompt_open_notebooks_folder() -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new()
        .set_title("Select Kindle Scribe .notebooks Folder or Mounted Storage");
    if let Some(dir) = default_documents_or_home_dir() {
        dialog = dialog.set_directory(dir);
    }
    if let Some(folder) = dialog.pick_folder() {
        return Some(folder);
    }

    #[cfg(target_os = "linux")]
    if std::env::var("DBUS_SESSION_BUS_ADDRESS").is_err() {
        if let Ok(out) = Command::new("kdialog")
            .args([
                "--title",
                "Select Kindle Scribe .notebooks Folder",
                "--getexistingdirectory",
            ])
            .output()
        {
            if out.status.success() {
                let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !p.is_empty() {
                    return Some(PathBuf::from(p));
                }
            }
        }
        if let Ok(out) = Command::new("zenity")
            .args([
                "--file-selection",
                "--directory",
                "--title=Select Kindle Scribe .notebooks Folder",
            ])
            .output()
        {
            if out.status.success() {
                let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !p.is_empty() {
                    return Some(PathBuf::from(p));
                }
            }
        }
    }

    None
}

pub fn prompt_open_nbk_files() -> Option<Vec<PathBuf>> {
    let mut dialog =
        rfd::FileDialog::new().set_title("Upload Kindle Scribe Notebook Files");
    if let Some(dir) = default_documents_or_home_dir() {
        dialog = dialog.set_directory(dir);
    }
    if let Some(files) = dialog.pick_files() {
        return Some(files);
    }

    #[cfg(target_os = "linux")]
    if std::env::var("DBUS_SESSION_BUS_ADDRESS").is_err() {
        return prompt_open_nbk_file().map(|file| vec![file]);
    }

    None
}

pub fn prompt_open_nbk_file() -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new()
        .set_title("Upload Standalone Kindle Scribe Notebook (nbk)");
    if let Some(dir) = default_documents_or_home_dir() {
        dialog = dialog.set_directory(dir);
    }
    if let Some(file) = dialog.pick_file() {
        return Some(file);
    }

    #[cfg(target_os = "linux")]
    if std::env::var("DBUS_SESSION_BUS_ADDRESS").is_err() {
        if let Ok(out) = Command::new("kdialog")
            .args([
                "--title",
                "Upload Standalone Kindle Scribe Notebook (nbk / .nbk)",
                "--getopenfilename",
            ])
            .output()
        {
            if out.status.success() {
                let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !p.is_empty() {
                    return Some(PathBuf::from(p));
                }
            }
        }
        if let Ok(out) = Command::new("zenity")
            .args([
                "--file-selection",
                "--title=Upload Standalone Kindle Scribe Notebook (nbk / .nbk)",
            ])
            .output()
        {
            if out.status.success() {
                let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !p.is_empty() {
                    return Some(PathBuf::from(p));
                }
            }
        }
    }

    None
}

pub fn default_documents_or_home_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .or_else(|| {
            let drive = std::env::var_os("HOMEDRIVE")?;
            let path = std::env::var_os("HOMEPATH")?;
            let mut p = PathBuf::from(drive);
            p.push(path);
            Some(p)
        })?;

    let docs = home.join("Documents");
    if docs.is_dir() {
        return Some(docs);
    }
    if home.is_dir() {
        return Some(home);
    }
    None
}

pub fn sanitize_pdf_filename(title: &str) -> String {
    let mut out = String::with_capacity(title.len() + 4);
    for ch in title.chars() {
        if ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '_' | '(' | ')') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim();
    let base = if trimmed.is_empty() {
        "Kindle_Scribe_Notebook"
    } else {
        trimmed
    };
    ensure_pdf_extension(base)
}

pub fn ensure_pdf_extension(name: &str) -> String {
    if name.to_ascii_lowercase().ends_with(".pdf") {
        name.to_string()
    } else {
        format!("{name}.pdf")
    }
}

pub fn with_pdf_ext(mut p: PathBuf) -> PathBuf {
    let has_pdf = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("pdf"))
        .unwrap_or(false);
    if !has_pdf {
        p.set_extension("pdf");
    }
    p
}
