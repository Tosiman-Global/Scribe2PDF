#![cfg(target_os = "macos")]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::model::NotebookDocument;
use crate::mtp::{
    discover_stubs_from_local_path, make_remote_stub_public, sanitize_filename,
    strip_kindle_doc_folder_suffix, DiscoveredStub, DocumentsLinkContext, FastDiscoveryOutcome,
    PdfAttachmentIndex, PdfMatchEntry, RemotePdfFetch, StubLoadTarget,
};
use crate::nbk::{extract_pdoc_id_from_name, read_nbk_notebook};

fn find_macos_tool(name: &str) -> Option<PathBuf> {
    if let Ok(cur_exe) = std::env::current_exe() {
        if let Some(dir) = cur_exe.parent() {
            let bundled = dir.join(name);
            if bundled.is_file() {
                return Some(bundled);
            }
        }
    }
    for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"] {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Ok(out) = Command::new("which").arg(name).output() {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
    }
    None
}

fn find_macos_mounted_kindle_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let volumes = Path::new("/Volumes");
    if let Ok(entries) = fs::read_dir(volumes) {
        for entry in entries.flatten() {
            let vol = entry.path();
            if !vol.is_dir() {
                continue;
            }
            for candidate in [
                vol.join(".notebooks"),
                vol.join("Internal Storage").join(".notebooks"),
                vol.join("system").join(".notebooks"),
            ] {
                if candidate.is_dir() {
                    dirs.push(candidate);
                }
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        for extra in [
            h.join("Kindle").join(".notebooks"),
            h.join("Kindle Scribe").join(".notebooks"),
            PathBuf::from("/tmp/kindle_mtp/.notebooks"),
            PathBuf::from("/tmp/kindle_mtp/Internal Storage/.notebooks"),
        ] {
            if extra.is_dir() {
                dirs.push(extra);
            }
        }
    }
    dirs
}

#[derive(Debug, Clone)]
struct LibmtpFolder {
    id: u64,
    parent_id: u64,
    name: String,
}

#[derive(Debug, Clone)]
struct LibmtpFile {
    id: u64,
    parent_id: u64,
    name: String,
    size_bytes: u64,
}

/// Parses `mtp-folders` output where indentation reflects nesting depth and each line starts
/// with `<folder_id>\t<name>` (or `<folder_id> <name>`).
fn parse_mtp_folders(stdout: &str) -> Vec<LibmtpFolder> {
    let mut out = Vec::new();
    let mut stack: Vec<(usize, u64)> = Vec::new();

    for raw_line in stdout.lines() {
        let line = raw_line.trim_end();
        if line.trim().is_empty() {
            continue;
        }
        let indent = line.chars().take_while(|c| *c == ' ' || *c == '\t').count();
        let trimmed = line.trim_start();

        let mut split_idx = None;
        for (i, ch) in trimmed.char_indices() {
            if !ch.is_ascii_digit() {
                if i > 0 {
                    split_idx = Some(i);
                }
                break;
            }
        }
        let Some(idx) = split_idx else {
            continue;
        };
        let Ok(id) = trimmed[..idx].parse::<u64>() else {
            continue;
        };
        let name = trimmed[idx..].trim_start_matches(['\t', ' ']).trim().to_string();
        if name.is_empty() {
            continue;
        }

        while let Some(&(prev_indent, _)) = stack.last() {
            if prev_indent >= indent {
                stack.pop();
            } else {
                break;
            }
        }
        let parent_id = stack.last().map(|&(_, pid)| pid).unwrap_or(0);
        out.push(LibmtpFolder {
            id,
            parent_id,
            name,
        });
        stack.push((indent, id));
    }
    out
}

/// Parses `mtp-files` output blocks (`File ID: ...`, `Filename: ...`, `File size ...`, `Parent ID: ...`).
fn parse_mtp_files(stdout: &str) -> Vec<LibmtpFile> {
    let mut out = Vec::new();
    let mut cur_id: Option<u64> = None;
    let mut cur_parent: u64 = 0;
    let mut cur_name: Option<String> = None;
    let mut cur_size: u64 = 0;

    let flush = |out: &mut Vec<LibmtpFile>,
                 id: &mut Option<u64>,
                 parent: &mut u64,
                 name: &mut Option<String>,
                 size: &mut u64| {
        if let (Some(fid), Some(fname)) = (*id, name.take()) {
            out.push(LibmtpFile {
                id: fid,
                parent_id: *parent,
                name: fname,
                size_bytes: *size,
            });
        }
        *id = None;
        *parent = 0;
        *size = 0;
    };

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            flush(
                &mut out,
                &mut cur_id,
                &mut cur_parent,
                &mut cur_name,
                &mut cur_size,
            );
            continue;
        }
        if let Some(rest) = line.strip_prefix("File ID:") {
            flush(
                &mut out,
                &mut cur_id,
                &mut cur_parent,
                &mut cur_name,
                &mut cur_size,
            );
            cur_id = rest.trim().parse::<u64>().ok();
        } else if let Some(rest) = line.strip_prefix("Filename:") {
            cur_name = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("Parent ID:") {
            cur_parent = rest.trim().parse::<u64>().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("File size") {
            let num_str: String = rest
                .trim_start_matches([':', ' '])
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            cur_size = num_str.parse::<u64>().unwrap_or(0);
        }
    }
    flush(
        &mut out,
        &mut cur_id,
        &mut cur_parent,
        &mut cur_name,
        &mut cur_size,
    );
    out
}

fn try_aft_mtp_cli_stubs() -> Option<FastDiscoveryOutcome> {
    let bin = find_macos_tool("aft-mtp-cli")?;
    let bin_str = bin.to_string_lossy().into_owned();

    // Try `ls ".notebooks"` or `ls "Internal Storage/.notebooks"`
    let mut active_remote_dir = None;
    let mut ls_stdout = String::new();
    for candidate in [".notebooks", "Internal Storage/.notebooks", "system/.notebooks"] {
        if let Ok(out) = Command::new(&bin)
            .args(["ls", candidate])
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).into_owned();
                if !s.trim().is_empty() {
                    active_remote_dir = Some(candidate.to_string());
                    ls_stdout = s;
                    break;
                }
            }
        }
    }

    let remote_dir = active_remote_dir?;
    let cache_root = std::env::temp_dir().join("kindle_scribe_macos_aft_cache");
    let _ = fs::create_dir_all(&cache_root);

    let mut stubs = Vec::new();
    for line in ls_stdout.lines() {
        let name = line.trim().trim_end_matches('/');
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let is_single =
            name.to_ascii_lowercase().ends_with(".nbk") || name.eq_ignore_ascii_case("nbk");
        let remote_path = if is_single {
            format!("{remote_dir}/{name}")
        } else {
            format!("{remote_dir}/{name}/nbk")
        };
        let remote_uri = format!("mtp-mac-aft://{remote_path}");
        let local_slot = cache_root.join(sanitize_filename(name));
        stubs.push(make_remote_stub_public(
            name,
            &remote_uri,
            0,
            0,
            StubLoadTarget::MacOsAftCli {
                aft_bin: bin_str.clone(),
                remote_nbk_path: remote_path,
                local_slot,
                is_single_file: is_single,
                single_file_name: is_single.then(|| name.to_string()),
            },
        ));
    }

    let docs_remote_dir = if let Some(prefix) = remote_dir.strip_suffix(".notebooks") {
        format!("{prefix}documents")
    } else {
        "documents".to_string()
    };

    let count = stubs.len();
    Some(FastDiscoveryOutcome {
        stubs,
        active_source_label: format!("macOS MTP ({remote_dir})"),
        status_message: format!("Connected via macOS MTP (aft-mtp-cli) — {count} notebook(s) indexed"),
        connected_via_mtp: true,
        documents_context: Some(DocumentsLinkContext::MacOsAftCli {
            aft_bin: bin_str,
            docs_remote_dir,
            cache_root,
        }),
        errors: Vec::new(),
    })
}

fn try_libmtp_stubs() -> Option<FastDiscoveryOutcome> {
    let folders_bin = find_macos_tool("mtp-folders")?;
    let files_bin = find_macos_tool("mtp-files")?;
    let getfile_bin = find_macos_tool("mtp-getfile")?;

    let folders_out = Command::new(&folders_bin).output().ok()?;
    if !folders_out.status.success() {
        return None;
    }
    let folders = parse_mtp_folders(&String::from_utf8_lossy(&folders_out.stdout));
    let nb_root = folders
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case(".notebooks"))?;

    let files_out = Command::new(&files_bin).output().ok()?;
    if !files_out.status.success() {
        return None;
    }
    let files = parse_mtp_files(&String::from_utf8_lossy(&files_out.stdout));

    let cache_root = std::env::temp_dir().join("kindle_scribe_macos_libmtp_cache");
    let _ = fs::create_dir_all(&cache_root);
    let getfile_str = getfile_bin.to_string_lossy().into_owned();

    let mut stubs = Vec::new();

    // Direct .nbk files inside .notebooks
    for f in files.iter().filter(|f| {
        f.parent_id == nb_root.id
            && (f.name.to_ascii_lowercase().ends_with(".nbk") || f.name.eq_ignore_ascii_case("nbk"))
    }) {
        let local_slot = cache_root.join(sanitize_filename(&f.name));
        let remote_uri = format!("mtp-mac-libmtp://{}/{}", f.id, f.name);
        stubs.push(make_remote_stub_public(
            &f.name,
            &remote_uri,
            0,
            f.size_bytes,
            StubLoadTarget::MacOsLibMtp {
                getfile_bin: getfile_str.clone(),
                nbk_file_id: f.id,
                journal_file_id: None,
                wal_file_id: None,
                local_slot,
                is_single_file: true,
                single_file_name: Some(f.name.clone()),
            },
        ));
    }

    // Subfolders inside .notebooks containing `nbk`
    for sub in folders.iter().filter(|f| f.parent_id == nb_root.id) {
        let Some(nbk_file) = files
            .iter()
            .find(|f| f.parent_id == sub.id && f.name.eq_ignore_ascii_case("nbk"))
            .or_else(|| {
                files.iter().find(|f| {
                    f.parent_id == sub.id && f.name.to_ascii_lowercase().ends_with(".nbk")
                })
            })
        else {
            continue;
        };
        let journal_id = files
            .iter()
            .find(|f| {
                f.parent_id == sub.id
                    && f.name.eq_ignore_ascii_case(&format!("{}-journal", nbk_file.name))
            })
            .map(|f| f.id);
        let wal_id = files
            .iter()
            .find(|f| {
                f.parent_id == sub.id
                    && f.name.eq_ignore_ascii_case(&format!("{}-wal", nbk_file.name))
            })
            .map(|f| f.id);
        let local_slot = cache_root.join(sanitize_filename(&sub.name));
        let remote_uri = format!("mtp-mac-libmtp://{}/{}", nbk_file.id, nbk_file.name);
        stubs.push(make_remote_stub_public(
            &sub.name,
            &remote_uri,
            0,
            nbk_file.size_bytes,
            StubLoadTarget::MacOsLibMtp {
                getfile_bin: getfile_str.clone(),
                nbk_file_id: nbk_file.id,
                journal_file_id: journal_id,
                wal_file_id: wal_id,
                local_slot,
                is_single_file: false,
                single_file_name: None,
            },
        ));
    }

    let docs_folder_id = folders
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case("documents"))
        .map(|f| f.id);

    let count = stubs.len();
    Some(FastDiscoveryOutcome {
        stubs,
        active_source_label: "macOS libmtp (Kindle Scribe)".to_string(),
        status_message: format!("Connected via macOS libmtp — {count} notebook(s) indexed"),
        connected_via_mtp: true,
        documents_context: docs_folder_id.map(|id| DocumentsLinkContext::MacOsLibMtp {
            folders_bin: folders_bin.to_string_lossy().into_owned(),
            files_bin: files_bin.to_string_lossy().into_owned(),
            getfile_bin: getfile_str,
            docs_folder_id: id,
            cache_root,
        }),
        errors: Vec::new(),
    })
}

fn is_kindle_usb_present_on_macos() -> bool {
    if let Ok(out) = Command::new("ioreg").args(["-p", "IOUSB", "-l"]).output() {
        let s = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
        if s.contains("kindle") || s.contains("1949") || s.contains("lab126") {
            return true;
        }
    }
    false
}

pub fn discover_stubs_macos_mtp(raw_uri: &str) -> FastDiscoveryOutcome {
    for dir in find_macos_mounted_kindle_dirs() {
        let res = discover_stubs_from_local_path(&dir, None, true);
        if !res.stubs.is_empty() {
            return res;
        }
    }

    if let Some(outcome) = try_aft_mtp_cli_stubs() {
        if !outcome.stubs.is_empty() {
            return outcome;
        }
    }

    if let Some(outcome) = try_libmtp_stubs() {
        if !outcome.stubs.is_empty() {
            return outcome;
        }
    }

    let status_message = if is_kindle_usb_present_on_macos() {
        "Kindle Scribe detected on USB; install 'brew install libmtp' (or mount via OpenMTP) and close Send to Kindle / Android File Transfer."
            .to_string()
    } else {
        "Scribe is not connected (macOS MTP)".to_string()
    };

    FastDiscoveryOutcome {
        stubs: Vec::new(),
        active_source_label: raw_uri.to_string(),
        status_message,
        connected_via_mtp: false,
        documents_context: None,
        errors: Vec::new(),
    }
}

pub fn load_macos_aft_stub(
    stub: &DiscoveredStub,
    aft_bin: &str,
    remote_nbk_path: &str,
    local_slot: &Path,
    is_single_file: bool,
    single_file_name: Option<&str>,
) -> Result<NotebookDocument, String> {
    let _ = fs::create_dir_all(local_slot);
    let fname = if is_single_file {
        single_file_name.unwrap_or("nbk")
    } else {
        "nbk"
    };
    let local_nbk = local_slot.join(fname);
    let out = Command::new(aft_bin)
        .args(["get", remote_nbk_path, &local_nbk.to_string_lossy()])
        .output()
        .map_err(|e| format!("aft-mtp-cli get failed: {e}"))?;
    if !out.status.success() || !local_nbk.is_file() {
        return Err(format!("Failed copying macOS MTP file {remote_nbk_path}"));
    }
    for suffix in ["-journal", "-wal"] {
        let remote_side = format!("{remote_nbk_path}{suffix}");
        let local_side = local_slot.join(format!("{fname}{suffix}"));
        let _ = Command::new(aft_bin)
            .args(["get", &remote_side, &local_side.to_string_lossy()])
            .output();
    }
    let read_target = if is_single_file {
        local_nbk.as_path()
    } else {
        local_slot
    };
    let mut doc = read_nbk_notebook(read_target, Some(stub.source_display_path.clone()))?;
    if stub.modified_unix_secs > 0 {
        doc.modified_unix_secs = stub.modified_unix_secs;
        doc.modified_label = stub.modified_label.clone();
    }
    Ok(doc)
}

pub fn load_macos_libmtp_stub(
    stub: &DiscoveredStub,
    getfile_bin: &str,
    nbk_file_id: u64,
    journal_file_id: Option<u64>,
    wal_file_id: Option<u64>,
    local_slot: &Path,
    is_single_file: bool,
    single_file_name: Option<&str>,
) -> Result<NotebookDocument, String> {
    let _ = fs::create_dir_all(local_slot);
    let fname = if is_single_file {
        single_file_name.unwrap_or("nbk")
    } else {
        "nbk"
    };
    let local_nbk = local_slot.join(fname);
    let _ = fs::remove_file(&local_nbk);
    let out = Command::new(getfile_bin)
        .arg(nbk_file_id.to_string())
        .arg(&local_nbk)
        .output()
        .map_err(|e| format!("mtp-getfile failed: {e}"))?;
    if !out.status.success() || !local_nbk.is_file() {
        return Err(format!("Failed fetching libmtp file id {nbk_file_id}"));
    }
    if let Some(jid) = journal_file_id {
        let local_j = local_slot.join(format!("{fname}-journal"));
        let _ = Command::new(getfile_bin)
            .arg(jid.to_string())
            .arg(&local_j)
            .output();
    }
    if let Some(wid) = wal_file_id {
        let local_w = local_slot.join(format!("{fname}-wal"));
        let _ = Command::new(getfile_bin)
            .arg(wid.to_string())
            .arg(&local_w)
            .output();
    }
    let read_target = if is_single_file {
        local_nbk.as_path()
    } else {
        local_slot
    };
    let mut doc = read_nbk_notebook(read_target, Some(stub.source_display_path.clone()))?;
    if stub.modified_unix_secs > 0 {
        doc.modified_unix_secs = stub.modified_unix_secs;
        doc.modified_label = stub.modified_label.clone();
    }
    Ok(doc)
}

pub fn build_pdf_index_macos_aft(
    aft_bin: &str,
    docs_remote_dir: &str,
    cache_root: &Path,
    needed_ids: &HashSet<String>,
) -> PdfAttachmentIndex {
    let mut index = PdfAttachmentIndex::default();
    if needed_ids.is_empty() {
        return index;
    }
    let root_dir = docs_remote_dir.trim_end_matches('/').to_string();
    let mut pdf_by_parent_and_stem: HashMap<(String, String), (String, String)> = HashMap::new();
    let mut pdf_by_stem: HashMap<String, (String, String)> = HashMap::new();
    let mut pdoc_folders: Vec<(String, String, Vec<String>, Option<(String, String)>)> = Vec::new();
    let mut queue: Vec<(String, String, usize)> = vec![(String::new(), root_dir, 0)];

    while let Some((parent_dir, dir_path, depth)) = queue.pop() {
        if depth > 5 {
            continue;
        }
        let Ok(out) = Command::new(aft_bin).args(["ls", &dir_path]).output() else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let dir_name = dir_path.rsplit('/').next().unwrap_or("").to_string();
        let mut found_pids = Vec::new();
        let mut folder_pdf = None;

        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let entry = line.trim().trim_end_matches('/');
            if entry.is_empty() || entry == "." || entry == ".." {
                continue;
            }
            let entry_path = format!("{dir_path}/{entry}");
            if let Some(pid) = extract_pdoc_id_from_name(entry) {
                let pid_l = pid.to_ascii_lowercase();
                if needed_ids.contains(&pid_l) {
                    found_pids.push(pid_l);
                }
            }
            let lower = entry.to_ascii_lowercase();
            if lower.ends_with(".pdf") {
                let stem = strip_kindle_doc_folder_suffix(entry).to_ascii_lowercase();
                pdf_by_parent_and_stem.insert(
                    (dir_path.clone(), stem.clone()),
                    (entry.to_string(), entry_path.clone()),
                );
                pdf_by_stem
                    .entry(stem)
                    .or_insert_with(|| (entry.to_string(), entry_path.clone()));
                if folder_pdf.is_none() {
                    folder_pdf = Some((entry.to_string(), entry_path));
                }
            } else if depth < 5 && (!lower.contains('.') || lower.ends_with(".sdr")) {
                queue.push((dir_path.clone(), entry_path, depth + 1));
            }
        }
        if !found_pids.is_empty() {
            pdoc_folders.push((parent_dir, dir_name, found_pids, folder_pdf));
        }
    }

    let pdf_cache_dir = cache_root.join("documents");
    let _ = fs::create_dir_all(&pdf_cache_dir);

    for (parent_dir, folder_name, found_pids, folder_pdf) in pdoc_folders {
        let clean_stem = strip_kindle_doc_folder_suffix(&folder_name).to_ascii_lowercase();
        let target_pdf = folder_pdf
            .or_else(|| {
                pdf_by_parent_and_stem
                    .get(&(parent_dir, clean_stem.clone()))
                    .cloned()
            })
            .or_else(|| pdf_by_stem.get(&clean_stem).cloned());
        if let Some((pdf_name, remote_pdf_path)) = target_pdf {
            let local_pdf = pdf_cache_dir.join(sanitize_filename(&pdf_name));
            for pid_l in found_pids {
                index.by_pdoc_id.insert(
                    pid_l,
                    PdfMatchEntry {
                        local_pdf: local_pdf.is_file().then_some(local_pdf.clone()),
                        pdf_name: pdf_name.clone(),
                        remote_uri: Some(format!("mtp-mac-aft://{remote_pdf_path}")),
                        fetch: RemotePdfFetch::MacOsAftCli {
                            aft_bin: aft_bin.to_string(),
                            remote_path: remote_pdf_path.clone(),
                            cache_path: local_pdf.clone(),
                        },
                    },
                );
            }
        }
    }

    index
}

pub fn build_pdf_index_macos_libmtp(
    folders_bin: &str,
    files_bin: &str,
    getfile_bin: &str,
    docs_folder_id: u64,
    cache_root: &Path,
    needed_ids: &HashSet<String>,
) -> PdfAttachmentIndex {
    let mut index = PdfAttachmentIndex::default();
    if needed_ids.is_empty() {
        return index;
    }

    let Ok(folders_out) = Command::new(folders_bin).output() else {
        return index;
    };
    let Ok(files_out) = Command::new(files_bin).output() else {
        return index;
    };
    if !folders_out.status.success() || !files_out.status.success() {
        return index;
    }

    let folders = parse_mtp_folders(&String::from_utf8_lossy(&folders_out.stdout));
    let files = parse_mtp_files(&String::from_utf8_lossy(&files_out.stdout));

    let mut pdf_by_stem: HashMap<String, (String, u64)> = HashMap::new();
    for f in files.iter().filter(|f| {
        f.parent_id == docs_folder_id && f.name.to_ascii_lowercase().ends_with(".pdf")
    }) {
        let stem = strip_kindle_doc_folder_suffix(&f.name).to_ascii_lowercase();
        pdf_by_stem.insert(stem, (f.name.clone(), f.id));
    }

    let pdf_cache_dir = cache_root.join("documents");
    let _ = fs::create_dir_all(&pdf_cache_dir);

    for sub in folders.iter().filter(|f| f.parent_id == docs_folder_id) {
        let mut found_pids = Vec::new();
        for f in folders.iter().filter(|f| f.parent_id == sub.id) {
            if let Some(pid) = extract_pdoc_id_from_name(&f.name) {
                let pid_l = pid.to_ascii_lowercase();
                if needed_ids.contains(&pid_l) {
                    found_pids.push(pid_l);
                }
            }
        }
        for f in files.iter().filter(|f| f.parent_id == sub.id) {
            if let Some(pid) = extract_pdoc_id_from_name(&f.name) {
                let pid_l = pid.to_ascii_lowercase();
                if needed_ids.contains(&pid_l) {
                    found_pids.push(pid_l);
                }
            }
        }
        if found_pids.is_empty() {
            continue;
        }
        let folder_pdf = files
            .iter()
            .find(|f| f.parent_id == sub.id && f.name.to_ascii_lowercase().ends_with(".pdf"))
            .map(|f| (f.name.clone(), f.id));
        let target_pdf = folder_pdf.or_else(|| {
            let clean_stem = strip_kindle_doc_folder_suffix(&sub.name).to_ascii_lowercase();
            pdf_by_stem.get(&clean_stem).cloned()
        });
        if let Some((pdf_name, pdf_file_id)) = target_pdf {
            let local_pdf = pdf_cache_dir.join(sanitize_filename(&pdf_name));
            for pid_l in found_pids {
                index.by_pdoc_id.insert(
                    pid_l,
                    PdfMatchEntry {
                        local_pdf: local_pdf.is_file().then_some(local_pdf.clone()),
                        pdf_name: pdf_name.clone(),
                        remote_uri: Some(format!("mtp-mac-libmtp://{pdf_file_id}/{pdf_name}")),
                        fetch: RemotePdfFetch::MacOsLibMtp {
                            getfile_bin: getfile_bin.to_string(),
                            file_id: pdf_file_id,
                            cache_path: local_pdf.clone(),
                        },
                    },
                );
            }
        }
    }

    index
}

pub fn delete_macos_mtp_uri(source_display_path: &str) -> Result<(), String> {
    if let Some(remote_path) = source_display_path.strip_prefix("mtp-mac-aft://") {
        let bin = find_macos_tool("aft-mtp-cli")
            .ok_or_else(|| "aft-mtp-cli not found on macOS".to_string())?;
        let target = remote_path.strip_suffix("/nbk").unwrap_or(remote_path);
        let out = Command::new(bin)
            .args(["rm", target])
            .output()
            .map_err(|e| format!("aft-mtp-cli rm failed: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    if let Some(rest) = source_display_path.strip_prefix("mtp-mac-libmtp://") {
        let id_str = rest.split('/').next().unwrap_or("");
        let bin = find_macos_tool("mtp-delfile")
            .ok_or_else(|| "mtp-delfile not found on macOS".to_string())?;
        let out = Command::new(bin)
            .args(["-n", id_str])
            .output()
            .map_err(|e| format!("mtp-delfile failed: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Err(format!("Unsupported macOS MTP URI: {source_display_path}"))
}
