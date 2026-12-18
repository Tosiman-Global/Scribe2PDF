use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use crate::nbk::{
    clean_notebook_folder_title, detect_pdoc_from_paths, extract_pdoc_id_from_name,
    format_modified_time, format_modified_unix_secs, lookup_saved_notebook_name,
    read_nbk_notebook, resolve_nbk_file,
};
use crate::model::{NotebookDiagnostics, NotebookDocument, PaperTemplate};

pub const DEFAULT_KINDLE_MTP_URI: &str = "mtp:/Kindle Scribe/Internal Storage/";

#[derive(Debug, Clone)]
pub struct DiscoveryOutcome {
    pub notebooks: Vec<NotebookDocument>,
    pub active_source_label: String,
    pub status_message: String,
    pub connected_via_mtp: bool,
    pub errors: Vec<String>,
}

/// Discovers Kindle Scribe `.nbk` notebooks from an `mtp:/...` URI or local filesystem path,
/// specifically targeting the hidden `.notebooks` directory on Kindle Scribe Internal Storage.
pub fn discover_notebooks(uri_or_path: &str) -> DiscoveryOutcome {
    let trimmed = uri_or_path.trim();
    let target = if trimmed.is_empty() {
        DEFAULT_KINDLE_MTP_URI
    } else {
        trimmed
    };

    if is_mtp_uri(target) {
        discover_from_mtp(target)
    } else {
        let expanded = expand_tilde(target);
        discover_from_local_path(&expanded, None, false)
    }
}

pub fn is_mtp_uri(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.starts_with("mtp:/")
        || lower.starts_with("mtp://")
        || lower.starts_with("mtp-wpd://")
        || lower.starts_with("mtp-mac-aft://")
        || lower.starts_with("mtp-mac-libmtp://")
}

fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(p)
}

fn discover_from_mtp(raw_mtp_uri: &str) -> DiscoveryOutcome {
    #[cfg(windows)]
    {
        let fast = crate::mtp_windows::discover_stubs_windows_mtp(raw_mtp_uri);
        let mut notebooks = Vec::with_capacity(fast.stubs.len());
        let mut errors = fast.errors;
        for stub in &fast.stubs {
            match load_stub_notebook(stub) {
                Ok(nb) => notebooks.push(nb),
                Err(e) => errors.push(e),
            }
        }
        return DiscoveryOutcome {
            notebooks,
            active_source_label: fast.active_source_label,
            status_message: fast.status_message,
            connected_via_mtp: fast.connected_via_mtp,
            errors,
        };
    }

    #[cfg(target_os = "macos")]
    {
        let fast = crate::mtp_macos::discover_stubs_macos_mtp(raw_mtp_uri);
        let mut notebooks = Vec::with_capacity(fast.stubs.len());
        let mut errors = fast.errors;
        for stub in &fast.stubs {
            match load_stub_notebook(stub) {
                Ok(nb) => notebooks.push(nb),
                Err(e) => errors.push(e),
            }
        }
        return DiscoveryOutcome {
            notebooks,
            active_source_label: fast.active_source_label,
            status_message: fast.status_message,
            connected_via_mtp: fast.connected_via_mtp,
            errors,
        };
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        discover_from_mtp_linux(raw_mtp_uri)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn discover_from_mtp_linux(raw_mtp_uri: &str) -> DiscoveryOutcome {
    let mut errors = Vec::new();
    let (storage_kio_uri, notebooks_kio_uri, subpath_parts) = normalize_kindle_kio_uris(raw_mtp_uri);

    // Strategy 1: Check existing local mount points (`/mtpkindle/.notebooks/...`, `/mnt/mtpkindle`, `/run/media/...`)
    // and existing kio-fuse / gvfs mounts under `/run/user/$UID`
    for candidate_dir in find_existing_mtp_mount_dirs(&subpath_parts) {
        let res = discover_from_local_path(&candidate_dir, None, true);
        if !res.notebooks.is_empty() {
            return res;
        }
        errors.extend(res.errors);
    }

    for candidate_dir in find_existing_mtp_fuse_dirs(&subpath_parts) {
        let res = discover_from_local_path(
            &candidate_dir,
            Some(notebooks_kio_uri.clone()),
            true,
        );
        if !res.notebooks.is_empty() {
            return res;
        }
        errors.extend(res.errors);
    }

    // Strategy 2: Ask KDE `org.kde.KIOFuse` over DBus to mount `.notebooks` (and parent storage)
    for kio_target in [&notebooks_kio_uri, &storage_kio_uri] {
        if let Some(mounted_path) = try_kio_fuse_dbus_mount(kio_target) {
            let res = discover_from_local_path(
                &mounted_path,
                Some(notebooks_kio_uri.clone()),
                true,
            );
            if !res.notebooks.is_empty() {
                return res;
            }
            // Also probe explicit `.notebooks` child on FUSE mount (triggers on-demand hidden folder lookup)
            let hidden = mounted_path.join(".notebooks");
            let res_hidden = discover_from_local_path(
                &hidden,
                Some(notebooks_kio_uri.clone()),
                true,
            );
            if !res_hidden.notebooks.is_empty() {
                return res_hidden;
            }
        }
    }

    // Re-scan `/run/user/$UID/kio-fuse-*` after DBus activation attempt
    for candidate_dir in find_existing_mtp_fuse_dirs(&subpath_parts) {
        let res = discover_from_local_path(
            &candidate_dir,
            Some(notebooks_kio_uri.clone()),
            true,
        );
        if !res.notebooks.is_empty() {
            return res;
        }
    }

    // Strategy 3: Use KDE `kioclient6` / `kioclient` / `kioclient5` directly on `.notebooks`
    // and dynamically enumerate `mtp:/` devices if the default name differs
    if let Some((notebooks, active_uri)) =
        try_kioclient_sync_notebooks(&notebooks_kio_uri, &mut errors)
    {
        if !notebooks.is_empty() {
            let count = notebooks.len();
            return DiscoveryOutcome {
                notebooks,
                active_source_label: active_uri.clone(),
                status_message: format!(
                    "Connected via KDE MTP ({active_uri}) — {count} notebook(s) loaded"
                ),
                connected_via_mtp: true,
                errors,
            };
        }
    }

    // Strategy 4: Try GNOME `gio` MTP copy if available (including enumerating `mtp://` hosts)
    if let Some((notebooks, active_uri)) =
        try_gio_sync_notebooks(&notebooks_kio_uri, &mut errors)
    {
        if !notebooks.is_empty() {
            let count = notebooks.len();
            return DiscoveryOutcome {
                notebooks,
                active_source_label: active_uri.clone(),
                status_message: format!(
                    "Connected via GIO MTP ({active_uri}) — {count} notebook(s) loaded"
                ),
                connected_via_mtp: true,
                errors,
            };
        }
    }

    let status_message = if errors.is_empty() {
        "Scribe is not connected".to_string()
    } else {
        format!(
            "Scribe is not connected ({})",
            errors.first().cloned().unwrap_or_default()
        )
    };

    DiscoveryOutcome {
        notebooks: Vec::new(),
        active_source_label: notebooks_kio_uri,
        status_message,
        connected_via_mtp: false,
        errors,
    }
}

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn find_existing_mtp_mount_dirs(subpath_parts: &[String]) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let direct_roots = [
        PathBuf::from("/mtpkindle"),
        PathBuf::from("/mnt/mtpkindle"),
        PathBuf::from("/mnt/kindle"),
        PathBuf::from("/mnt/kindle-scribe"),
    ];
    for base in &direct_roots {
        if base.is_dir() {
            candidates.push(base.join(".notebooks"));
            candidates.push(base.join("Internal Storage").join(".notebooks"));
            candidates.push(base.clone());
        }
    }

    if let Ok(user) = std::env::var("USER") {
        for media_parent in [
            PathBuf::from("/run/media").join(&user),
            PathBuf::from("/media").join(&user),
        ] {
            if let Ok(entries) = fs::read_dir(&media_parent) {
                for e in entries.flatten() {
                    let p = e.path();
                    let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                    if p.is_dir()
                        && (name.contains("kindle")
                            || name.contains("scribe")
                            || name.contains("mtp"))
                    {
                        candidates.push(p.join(".notebooks"));
                        candidates.push(p.join("Internal Storage").join(".notebooks"));
                        candidates.push(p);
                    }
                }
            }
        }
    }

    // Also allow `/<first_part>` if someone enters `mtp:/mtpkindle/...`
    if let Some(first) = subpath_parts.first() {
        let root_match = PathBuf::from("/").join(first);
        if root_match.is_dir() {
            candidates.push(root_match.join(".notebooks"));
            candidates.push(root_match);
        }
    }

    candidates
}

/// Normalizes `mtp:/Kindle Scribe/Internal Storage/` into:
/// - storage KIO URI: `mtp:/Kindle Scribe/Internal Storage`
/// - hidden notebooks KIO URI: `mtp:/Kindle Scribe/Internal Storage/.notebooks`
/// - path components after `mtp:`
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn normalize_kindle_kio_uris(raw: &str) -> (String, String, Vec<String>) {
    let without_scheme = raw
        .trim()
        .strip_prefix("mtp://")
        .or_else(|| raw.trim().strip_prefix("mtp:/"))
        .unwrap_or(raw.trim())
        .trim_matches('/');

    let parts: Vec<String> = without_scheme
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();

    let has_dot_notebooks = parts.iter().any(|p| p == ".notebooks");
    let storage_kio = format!("mtp:/{}", parts.join("/"));
    let notebooks_kio = if has_dot_notebooks {
        storage_kio.clone()
    } else {
        format!("{storage_kio}/.notebooks")
    };
    (storage_kio, notebooks_kio, parts)
}

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn current_uid_run_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(xdg);
        if p.is_dir() {
            return Some(p);
        }
    }
    // Fallback: inspect `/run/user/*`
    if let Ok(entries) = fs::read_dir("/run/user") {
        for e in entries.flatten() {
            if e.path().is_dir() {
                return Some(e.path());
            }
        }
    }
    None
}

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn find_existing_mtp_fuse_dirs(subpath_parts: &[String]) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let Some(run_dir) = current_uid_run_dir() else {
        return candidates;
    };

    if let Ok(entries) = fs::read_dir(&run_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let base = entry.path();

            // KDE `kio-fuse-*`
            if name_str.starts_with("kio-fuse") {
                let mtp_root = base.join("mtp");
                if !subpath_parts.is_empty() {
                    let mut exact = mtp_root.clone();
                    for part in subpath_parts {
                        exact = exact.join(part);
                    }
                    candidates.push(exact.join(".notebooks"));
                    candidates.push(exact);
                }
                if let Ok(devs) = fs::read_dir(&mtp_root) {
                    for dev in devs.flatten() {
                        let dp = dev.path();
                        candidates.push(dp.join("Internal Storage").join(".notebooks"));
                        candidates.push(dp.join(".notebooks"));
                        candidates.push(dp);
                    }
                }
            }

            // GNOME `gvfs` (`mtp:host=...`)
            if name_str == "gvfs" {
                if let Ok(mounts) = fs::read_dir(&base) {
                    for m in mounts.flatten() {
                        let mname = m.file_name().to_string_lossy().to_ascii_lowercase();
                        if mname.starts_with("mtp:") {
                            let mp = m.path();
                            candidates.push(mp.join("Internal Storage").join(".notebooks"));
                            candidates.push(mp.join(".notebooks"));
                            candidates.push(mp);
                        }
                    }
                }
            }
        }
    }

    candidates
}

fn try_kio_fuse_dbus_mount(kio_uri: &str) -> Option<PathBuf> {
    // Try `dbus-send` first
    if let Ok(output) = Command::new("dbus-send")
        .args([
            "--session",
            "--print-reply",
            "--dest=org.kde.KIOFuse",
            "/org/kde/KIOFuse",
            "org.kde.KIOFuse.VFS.mountUrl",
            &format!("string:{kio_uri}"),
        ])
        .output()
    {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(p) = extract_quoted_path(&stdout) {
                return Some(PathBuf::from(p));
            }
        }
    }

    // Fallback: `gdbus`
    if let Ok(output) = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.kde.KIOFuse",
            "--object-path",
            "/org/kde/KIOFuse",
            "--method",
            "org.kde.KIOFuse.VFS.mountUrl",
            kio_uri,
        ])
        .output()
    {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(p) = extract_single_or_double_quoted_path(&stdout) {
                return Some(PathBuf::from(p));
            }
        }
    }

    None
}

fn extract_quoted_path(s: &str) -> Option<String> {
    let start = s.find("string \"/")?;
    let rest = &s[start + 8..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn extract_single_or_double_quoted_path(s: &str) -> Option<String> {
    if let Some(p) = extract_quoted_path(s) {
        return Some(p);
    }
    let start = s.find("'/")?;
    let rest = &s[start + 1..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn try_kioclient_sync_notebooks(
    notebooks_kio_uri: &str,
    errors: &mut Vec<String>,
) -> Option<(Vec<NotebookDocument>, String)> {
    let binaries = ["kioclient6", "kioclient", "kioclient5"];
    let mut candidate_uris = vec![notebooks_kio_uri.to_string()];

    // Find a working kioclient binary
    let mut kio_bin_opt = None;
    let mut initial_ls_out = None;
    for bin in binaries {
        let Ok(output) = Command::new(bin)
            .args(["--noninteractive", "ls", notebooks_kio_uri])
            .output()
        else {
            continue;
        };
        kio_bin_opt = Some(bin);
        if output.status.success() {
            initial_ls_out = Some((
                notebooks_kio_uri.to_string(),
                String::from_utf8_lossy(&output.stdout).into_owned(),
            ));
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if !stderr.is_empty() {
                errors.push(format!("{bin} ls: {stderr}"));
            }
        }
        break;
    }

    let kio_bin = kio_bin_opt?;

    // If literal URI didn't list anything, probe `mtp:/` dynamically for any connected Kindle / Scribe
    let (active_uri, entries_out) = if let Some(found) = initial_ls_out {
        found
    } else {
        if let Ok(devs_out) = Command::new(kio_bin)
            .args(["--noninteractive", "ls", "mtp:/"])
            .output()
        {
            if devs_out.status.success() {
                let devs = String::from_utf8_lossy(&devs_out.stdout);
                for dev in devs.lines() {
                    let dev = dev.trim().trim_end_matches('/');
                    if dev.is_empty() || dev == "." || dev == ".." {
                        continue;
                    }
                    candidate_uris.push(format!("mtp:/{dev}/Internal Storage/.notebooks"));
                    candidate_uris.push(format!("mtp:/{dev}/.notebooks"));
                }
            }
        }

        let mut matched = None;
        for uri in candidate_uris.iter().skip(1) {
            if let Ok(out) = Command::new(kio_bin)
                .args(["--noninteractive", "ls", uri])
                .output()
            {
                if out.status.success() {
                    matched = Some((
                        uri.clone(),
                        String::from_utf8_lossy(&out.stdout).into_owned(),
                    ));
                    break;
                }
            }
        }
        matched?
    };

    let cache_root = std::env::temp_dir().join("kindle_scribe_kio_cache");
    let _ = fs::create_dir_all(&cache_root);

    let mut notebooks = Vec::new();
    for line in entries_out.lines() {
        let entry = line.trim().trim_end_matches('/');
        if entry.is_empty() || entry == "." || entry == ".." {
            continue;
        }

        let safe_folder_name = sanitize_filename(entry);
        let local_slot = cache_root.join(&safe_folder_name);
        let _ = fs::create_dir_all(&local_slot);

        if entry.to_ascii_lowercase().ends_with(".nbk") || entry.eq_ignore_ascii_case("nbk") {
            let remote_file = format!("{}/{}", active_uri.trim_end_matches('/'), entry);
            let local_file = local_slot.join(entry);
            if kio_copy_file(kio_bin, &remote_file, &local_file) {
                match read_nbk_notebook(&local_file, Some(remote_file)) {
                    Ok(doc) => notebooks.push(doc),
                    Err(e) => errors.push(e),
                }
            }
        } else {
            // Standard Kindle Scribe `<UUID>!!PDOC!!notebook/nbk` or `<RandomFolder>/nbk` directory
            let remote_nbk = format!("{}/{}/nbk", active_uri.trim_end_matches('/'), entry);
            let local_nbk = local_slot.join("nbk");
            if kio_copy_file(kio_bin, &remote_nbk, &local_nbk) {
                // Also pull journal/wal if present so uncommitted strokes are included
                for suffix in ["-journal", "-wal"] {
                    let remote_j = format!("{remote_nbk}{suffix}");
                    let local_j = local_slot.join(format!("nbk{suffix}"));
                    let _ = kio_copy_file(kio_bin, &remote_j, &local_j);
                }
                match read_nbk_notebook(&local_slot, Some(remote_nbk)) {
                    Ok(doc) => notebooks.push(doc),
                    Err(e) => errors.push(e),
                }
            }
        }
    }

    if notebooks.iter().any(|n| n.is_pdf_annotation) {
        link_attached_pdfs_via_kioclient(kio_bin, &active_uri, &cache_root, &mut notebooks);
    }

    notebooks.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    Some((notebooks, active_uri))
}

fn kio_copy_file(kio_bin: &str, remote_uri: &str, local_dest: &Path) -> bool {
    let _ = fs::remove_file(local_dest);
    let dest_str = local_dest.to_string_lossy().into_owned();
    if let Ok(out) = Command::new(kio_bin)
        .args(["--noninteractive", "copy", "--overwrite", remote_uri, &dest_str])
        .output()
    {
        if out.status.success() && local_dest.is_file() {
            return true;
        }
    }
    if let Ok(out) = Command::new(kio_bin)
        .args(["--noninteractive", "cp", remote_uri, &dest_str])
        .output()
    {
        if out.status.success() && local_dest.is_file() {
            return true;
        }
    }
    false
}

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn try_gio_sync_notebooks(
    notebooks_kio_uri: &str,
    errors: &mut Vec<String>,
) -> Option<(Vec<NotebookDocument>, String)> {
    let gio_uri = if let Some(rest) = notebooks_kio_uri.strip_prefix("mtp:/") {
        if rest.starts_with('/') {
            format!("mtp:{rest}")
        } else {
            format!("mtp://{rest}")
        }
    } else {
        notebooks_kio_uri.to_string()
    };

    let mut candidate_uris = vec![gio_uri];
    if let Ok(devs_out) = Command::new("gio").args(["list", "mtp://"]).output() {
        if devs_out.status.success() {
            let devs = String::from_utf8_lossy(&devs_out.stdout);
            for dev in devs.lines() {
                let dev = dev.trim().trim_end_matches('/');
                if dev.is_empty() || dev == "." || dev == ".." {
                    continue;
                }
                candidate_uris.push(format!("mtp://{dev}/Internal Storage/.notebooks"));
                candidate_uris.push(format!("mtp://{dev}/.notebooks"));
            }
        }
    }

    let mut found_list = None;
    for uri in &candidate_uris {
        if let Ok(out) = Command::new("gio").args(["list", "-a", "*", uri]).output() {
            if out.status.success() {
                found_list = Some((
                    uri.clone(),
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                ));
                break;
            }
        }
    }

    let (active_uri, stdout) = found_list?;
    let cache_root = std::env::temp_dir().join("kindle_scribe_gio_cache");
    let _ = fs::create_dir_all(&cache_root);

    let mut notebooks = Vec::new();
    for line in stdout.lines() {
        let name = line.split('\t').next().unwrap_or("").trim().trim_end_matches('/');
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let local_slot = cache_root.join(sanitize_filename(name));
        let _ = fs::create_dir_all(&local_slot);
        if name.to_ascii_lowercase().ends_with(".nbk") || name.eq_ignore_ascii_case("nbk") {
            let remote_file = format!("{}/{}", active_uri.trim_end_matches('/'), name);
            let local_file = local_slot.join(name);
            let _ = fs::remove_file(&local_file);
            if let Ok(cp) = Command::new("gio")
                .args(["copy", &remote_file, &local_file.to_string_lossy()])
                .output()
            {
                if cp.status.success() && local_file.is_file() {
                    match read_nbk_notebook(&local_file, Some(remote_file)) {
                        Ok(doc) => notebooks.push(doc),
                        Err(e) => errors.push(e),
                    }
                }
            }
        } else {
            let remote_nbk = format!("{}/{}/nbk", active_uri.trim_end_matches('/'), name);
            let local_nbk = local_slot.join("nbk");
            let _ = fs::remove_file(&local_nbk);
            if let Ok(cp) = Command::new("gio")
                .args(["copy", &remote_nbk, &local_nbk.to_string_lossy()])
                .output()
            {
                if cp.status.success() && local_nbk.is_file() {
                    for suffix in ["-journal", "-wal"] {
                        let remote_j = format!("{remote_nbk}{suffix}");
                        let local_j = local_slot.join(format!("nbk{suffix}"));
                        let _ = Command::new("gio")
                            .args(["copy", &remote_j, &local_j.to_string_lossy()])
                            .output();
                    }
                    match read_nbk_notebook(&local_slot, Some(remote_nbk)) {
                        Ok(doc) => notebooks.push(doc),
                        Err(e) => errors.push(e),
                    }
                }
            }
        }
    }
    if notebooks.iter().any(|n| n.is_pdf_annotation) {
        link_attached_pdfs_via_gio(&active_uri, &cache_root, &mut notebooks);
    }
    notebooks.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    Some((notebooks, active_uri))
}

pub fn discover_from_local_path(
    root: &Path,
    override_source_prefix: Option<String>,
    connected_via_mtp: bool,
) -> DiscoveryOutcome {
    let mut errors = Vec::new();
    let mut notebooks = Vec::new();
    let mut visited_files = HashSet::new();

    if root.is_file() {
        match read_nbk_notebook(root, override_source_prefix.clone()) {
            Ok(doc) => notebooks.push(doc),
            Err(e) => errors.push(e),
        }
        let label = override_source_prefix.unwrap_or_else(|| root.display().to_string());
        let status = if notebooks.is_empty() {
            format!("Could not read notebook at {label}")
        } else {
            format!("Loaded notebook from {label}")
        };
        return DiscoveryOutcome {
            notebooks,
            active_source_label: label,
            status_message: status,
            connected_via_mtp,
            errors,
        };
    }

    // Probe hidden `.notebooks` subfolders explicitly first (crucial for FUSE / MTP mounts!)
    let explicit_roots = [
        root.join(".notebooks"),
        root.join("Internal Storage").join(".notebooks"),
        root.join("system").join(".notebooks"),
        root.to_path_buf(),
    ];

    let mut active_dir = root.to_path_buf();
    for candidate in &explicit_roots {
        if candidate.is_dir() {
            let before = notebooks.len();
            scan_dir_recursive(
                candidate,
                0,
                4,
                override_source_prefix.as_deref(),
                candidate,
                &mut visited_files,
                &mut notebooks,
                &mut errors,
            );
            if notebooks.len() > before {
                active_dir = candidate.clone();
                break;
            }
        }
    }

    if notebooks.iter().any(|n| n.is_pdf_annotation) {
        link_attached_pdfs_for_local(
            root,
            &active_dir,
            override_source_prefix.as_deref(),
            &mut notebooks,
        );
    }

    notebooks.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));

    let label = override_source_prefix.unwrap_or_else(|| active_dir.display().to_string());
    let count = notebooks.len();
    let status = if count > 0 {
        format!("Found {count} notebook(s) in {label}")
    } else {
        format!("0 notebooks found in {label}")
    };

    DiscoveryOutcome {
        notebooks,
        active_source_label: label,
        status_message: status,
        connected_via_mtp,
        errors,
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_dir_recursive(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    source_prefix: Option<&str>,
    scan_root: &Path,
    visited_files: &mut HashSet<PathBuf>,
    notebooks: &mut Vec<NotebookDocument>,
    errors: &mut Vec<String>,
) {
    if depth > max_depth {
        return;
    }

    // Check if `dir` itself is a Kindle `<UUID>!!PDOC!!notebook` directory containing `nbk`
    if let Some(nbk_file) = resolve_nbk_file(dir) {
        let canonical = nbk_file.canonicalize().unwrap_or_else(|_| nbk_file.clone());
        if visited_files.insert(canonical) {
            let disp = build_display_path(source_prefix, scan_root, &nbk_file);
            match read_nbk_notebook(&nbk_file, Some(disp)) {
                Ok(doc) => notebooks.push(doc),
                Err(e) => errors.push(e),
            }
        }
        // Do not recurse into thumbnail/cache subdirectories of an already-identified notebook folder
        if nbk_file.file_name().and_then(|s| s.to_str()) == Some("nbk") && depth > 0 {
            return;
        }
    }

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name == "." || name == ".." {
            continue;
        }
        if path.is_dir() {
            // Skip unrelated heavy Kindle ebook asset folders (`.sdr`, `audible`, `fonts`) while allowing `.notebooks`
            let nl = name.to_ascii_lowercase();
            if nl.ends_with(".sdr") || nl == "audible" || nl == "fonts" || nl == "dictionaries" {
                continue;
            }
            scan_dir_recursive(
                &path,
                depth + 1,
                max_depth,
                source_prefix,
                scan_root,
                visited_files,
                notebooks,
                errors,
            );
        } else if path.is_file() {
            if is_probable_nbk_file(&path, name) {
                let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
                if visited_files.insert(canonical) {
                    let disp = build_display_path(source_prefix, scan_root, &path);
                    match read_nbk_notebook(&path, Some(disp)) {
                        Ok(doc) => notebooks.push(doc),
                        Err(e) => errors.push(e),
                    }
                }
            }
        }
    }
}

fn is_probable_nbk_file(path: &Path, name: &str) -> bool {
    if name.eq_ignore_ascii_case("nbk") {
        return true;
    }
    let nl = name.to_ascii_lowercase();
    if nl.ends_with("-journal") || nl.ends_with("-wal") || nl.ends_with("-shm") || nl.starts_with('.') {
        return false;
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let el = ext.to_ascii_lowercase();
        if el == "nbk" {
            return true;
        }
        // Any other explicit extension (.png, .pdf, .db, .json, .txt, .rs, etc.) is not a standalone nbk file
        return false;
    }
    // Extensionless file: check first 16 bytes for SQLite 3 / KDF / Binary Ion header
    use std::io::Read;
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 16];
    let Ok(n) = f.read(&mut header) else {
        return false;
    };
    (n >= 16 && &header[..16] == b"SQLite format 3\0")
        || (n >= 4 && header[..4] == [0xE0, 0x01, 0x00, 0xEA])
}

fn build_display_path(prefix: Option<&str>, scan_root: &Path, file: &Path) -> String {
    if let Some(pref) = prefix {
        if let Ok(rel) = file.strip_prefix(scan_root) {
            return format!("{}/{}", pref.trim_end_matches('/'), rel.display());
        }
    }
    file.display().to_string()
}

pub(crate) fn sanitize_filename(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '!') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub(crate) fn strip_kindle_doc_folder_suffix(name: &str) -> String {
    let mut cur = name.trim();
    loop {
        let lower = cur.to_ascii_lowercase();
        if lower.ends_with(".sdr") {
            cur = &cur[..cur.len() - 4];
        } else if lower.ends_with(".pdf") {
            cur = &cur[..cur.len() - 4];
        } else {
            break;
        }
    }
    cur.trim().to_string()
}

fn derive_documents_kio_uri(active_uri: &str) -> String {
    let trimmed = active_uri.trim_end_matches('/');
    if let Some(prefix) = trimmed.strip_suffix("/.notebooks") {
        format!("{prefix}/documents")
    } else if trimmed.ends_with("/documents") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/documents")
    }
}

fn apply_attached_pdf_to_notebook(
    nb: &mut NotebookDocument,
    local_pdf: Option<PathBuf>,
    pdf_name: String,
    remote_uri: Option<String>,
) {
    nb.attached_pdf_path = local_pdf;
    nb.attached_pdf_name = Some(pdf_name.clone());
    if remote_uri.is_some() {
        nb.attached_pdf_remote_uri = remote_uri;
    }

    // Update fallback title to the PDF filename stem when no user-saved rename exists
    let has_saved = lookup_saved_notebook_name(&nb.id, nb.book_id.as_deref()).is_some();
    if !has_saved {
        let is_fallback_title = nb.title == nb.modified_label
            || nb.title == clean_notebook_folder_title(&nb.id)
            || nb.title.starts_with("Kindle Notebook (")
            || nb.title.trim().is_empty();
        if is_fallback_title {
            let stem = strip_kindle_doc_folder_suffix(&pdf_name);
            if !stem.is_empty() {
                nb.title = stem;
            }
        }
    }
}

#[derive(Debug, Clone)]
struct LocalPdfFile {
    path: PathBuf,
    file_name: String,
    stem_lower: String,
    parent_dir: PathBuf,
}

fn link_attached_pdfs_for_local(
    root: &Path,
    active_dir: &Path,
    override_source_prefix: Option<&str>,
    notebooks: &mut [NotebookDocument],
) {
    let mut doc_dirs = Vec::new();
    for base in [Some(active_dir), Some(root)] {
        if let Some(b) = base {
            if let Some(parent) = b.parent() {
                doc_dirs.push(parent.join("documents"));
                if let Some(gp) = parent.parent() {
                    doc_dirs.push(gp.join("documents"));
                }
            }
            doc_dirs.push(b.join("documents"));
            doc_dirs.push(b.join("Internal Storage").join("documents"));
        }
    }

    // On KIO-FUSE mounts, ask KIOFuse to mount `documents` on demand if not yet present
    if !doc_dirs.iter().any(|d| d.is_dir()) {
        if let Some(pref) = override_source_prefix {
            if is_mtp_uri(pref) {
                let docs_uri = derive_documents_kio_uri(pref);
                if let Some(mounted_docs) = try_kio_fuse_dbus_mount(&docs_uri) {
                    doc_dirs.insert(0, mounted_docs);
                }
            }
        }
    }

    let mut seen_dirs = HashSet::new();
    let mut pdoc_to_pdf: HashMap<String, (PathBuf, String)> = HashMap::new();

    for docs_dir in doc_dirs {
        if !docs_dir.is_dir() {
            continue;
        }
        let canon = docs_dir.canonicalize().unwrap_or_else(|_| docs_dir.clone());
        if !seen_dirs.insert(canon) {
            continue;
        }

        let mut pdf_files = Vec::new();
        let mut pdoc_entries = Vec::new();
        collect_documents_pdfs_and_pdocs(&docs_dir, 0, 4, &mut pdf_files, &mut pdoc_entries);

        for (pdoc_id_lower, doc_folder) in pdoc_entries {
            if pdoc_to_pdf.contains_key(&pdoc_id_lower) {
                continue;
            }
            if let Some(matched) = find_pdf_for_doc_folder(&docs_dir, &doc_folder, &pdf_files) {
                pdoc_to_pdf.insert(pdoc_id_lower, matched);
            }
        }
    }

    let mut any_linked = false;
    for nb in notebooks.iter_mut() {
        if !nb.is_pdf_annotation {
            continue;
        }
        let matched = nb
            .pdoc_id
            .as_deref()
            .and_then(|pid| pdoc_to_pdf.get(&pid.to_ascii_lowercase()))
            .or_else(|| {
                nb.book_id
                    .as_deref()
                    .and_then(|bid| pdoc_to_pdf.get(&bid.to_ascii_lowercase()))
            })
            .cloned();
        if let Some((pdf_path, pdf_name)) = matched {
            apply_attached_pdf_to_notebook(nb, Some(pdf_path), pdf_name, None);
            any_linked = true;
        }
    }

    // Fallback: if KIO-FUSE mounted `.notebooks` without `documents`, probe via `kioclient`
    if !any_linked {
        if let Some(pref) = override_source_prefix {
            if is_mtp_uri(pref) {
                let cache_root = std::env::temp_dir().join("kindle_scribe_kio_cache");
                for bin in ["kioclient6", "kioclient", "kioclient5"] {
                    if Command::new(bin).arg("--version").output().is_ok() {
                        link_attached_pdfs_via_kioclient(bin, pref, &cache_root, notebooks);
                        break;
                    }
                }
            }
        }
    }
}

fn collect_documents_pdfs_and_pdocs(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    pdf_files: &mut Vec<LocalPdfFile>,
    pdoc_entries: &mut Vec<(String, PathBuf)>,
) {
    if depth > max_depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name == "." || name == ".." {
            continue;
        }
        if let Some(pid) = extract_pdoc_id_from_name(name) {
            // `path` is `{random_id}!!PDOC` inside `{NAMEOFTHEPDF}` (`dir`)
            pdoc_entries.push((pid.to_ascii_lowercase(), dir.to_path_buf()));
        }
        if path.is_file() {
            if path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("pdf"))
                .unwrap_or(false)
            {
                let stem_lower = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                pdf_files.push(LocalPdfFile {
                    path: path.clone(),
                    file_name: name.to_string(),
                    stem_lower,
                    parent_dir: dir.to_path_buf(),
                });
            }
        } else if path.is_dir() {
            collect_documents_pdfs_and_pdocs(
                &path,
                depth + 1,
                max_depth,
                pdf_files,
                pdoc_entries,
            );
        }
    }
}

fn find_pdf_for_doc_folder(
    docs_root: &Path,
    doc_folder: &Path,
    pdf_files: &[LocalPdfFile],
) -> Option<(PathBuf, String)> {
    // 1. Check if a PDF sits directly inside `{NAMEOFTHEPDF}` itself
    if let Some(inside) = pdf_files.iter().find(|p| p.parent_dir == doc_folder) {
        return Some((inside.path.clone(), inside.file_name.clone()));
    }

    // 2. Walk up from `doc_folder` up to `docs_root` (handles `{NAMEOFTHEPDF}/{random_id}!!PDOC` or nested 1 level)
    let mut cur = Some(doc_folder);
    while let Some(folder) = cur {
        if folder == docs_root {
            break;
        }
        let folder_name = folder.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let clean_stem = strip_kindle_doc_folder_suffix(folder_name).to_ascii_lowercase();
        if !clean_stem.is_empty() {
            if let Some(parent) = folder.parent() {
                if let Some(exact) = pdf_files
                    .iter()
                    .find(|p| p.parent_dir == parent && p.stem_lower == clean_stem)
                {
                    return Some((exact.path.clone(), exact.file_name.clone()));
                }
            }
            if let Some(any) = pdf_files.iter().find(|p| p.stem_lower == clean_stem) {
                return Some((any.path.clone(), any.file_name.clone()));
            }
        }
        cur = folder.parent();
    }
    None
}

fn link_attached_pdfs_via_kioclient(
    kio_bin: &str,
    active_uri: &str,
    cache_root: &Path,
    notebooks: &mut [NotebookDocument],
) {
    let docs_uri = derive_documents_kio_uri(active_uri);
    let Ok(out) = Command::new(kio_bin)
        .args(["--noninteractive", "ls", &docs_uri])
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }

    let needed_ids: HashSet<String> = notebooks
        .iter()
        .filter(|n| n.is_pdf_annotation && n.attached_pdf_path.is_none())
        .flat_map(|n| [n.pdoc_id.as_deref(), n.book_id.as_deref()])
        .flatten()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    if needed_ids.is_empty() {
        return;
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut pdf_by_stem: HashMap<String, (String, String)> = HashMap::new();
    let mut candidate_folders: Vec<String> = Vec::new();

    for line in stdout.lines() {
        let entry = line.trim().trim_end_matches('/');
        if entry.is_empty() || entry == "." || entry == ".." {
            continue;
        }
        if entry.to_ascii_lowercase().ends_with(".pdf") {
            let stem = strip_kindle_doc_folder_suffix(entry).to_ascii_lowercase();
            let remote = format!("{}/{}", docs_uri.trim_end_matches('/'), entry);
            pdf_by_stem.insert(stem, (entry.to_string(), remote));
        } else {
            candidate_folders.push(entry.to_string());
        }
    }

    // Prioritize folders matching known PDF stems
    candidate_folders.sort_by_key(|folder| {
        let stem = strip_kindle_doc_folder_suffix(folder).to_ascii_lowercase();
        if pdf_by_stem.contains_key(&stem) {
            0usize
        } else {
            1usize
        }
    });

    let pdf_cache_dir = cache_root.join("documents");
    let _ = fs::create_dir_all(&pdf_cache_dir);
    let mut pdoc_to_pdf: HashMap<String, (Option<PathBuf>, String, String)> = HashMap::new();

    for folder in candidate_folders {
        let folder_uri = format!("{}/{}", docs_uri.trim_end_matches('/'), folder);
        let Ok(sub_out) = Command::new(kio_bin)
            .args(["--noninteractive", "ls", &folder_uri])
            .output()
        else {
            continue;
        };
        if !sub_out.status.success() {
            continue;
        }
        let sub_stdout = String::from_utf8_lossy(&sub_out.stdout);
        let mut found_pids = Vec::new();
        let mut folder_pdf: Option<(String, String)> = None;

        for sub_line in sub_stdout.lines() {
            let sub_entry = sub_line.trim().trim_end_matches('/');
            if sub_entry.is_empty() || sub_entry == "." || sub_entry == ".." {
                continue;
            }
            if let Some(pid) = extract_pdoc_id_from_name(sub_entry) {
                let pid_l = pid.to_ascii_lowercase();
                if needed_ids.contains(&pid_l) {
                    found_pids.push(pid_l);
                }
            }
            if sub_entry.to_ascii_lowercase().ends_with(".pdf") && folder_pdf.is_none() {
                folder_pdf = Some((
                    sub_entry.to_string(),
                    format!("{}/{}", folder_uri, sub_entry),
                ));
            }
        }

        if found_pids.is_empty() {
            continue;
        }

        let target_pdf = folder_pdf.or_else(|| {
            let clean_stem = strip_kindle_doc_folder_suffix(&folder).to_ascii_lowercase();
            pdf_by_stem.get(&clean_stem).cloned()
        });

        if let Some((pdf_name, remote_pdf_uri)) = target_pdf {
            let local_pdf = pdf_cache_dir.join(sanitize_filename(&pdf_name));
            let copied = local_pdf.is_file() || kio_copy_file(kio_bin, &remote_pdf_uri, &local_pdf);
            let local_opt = copied.then_some(local_pdf);
            for pid_l in found_pids {
                pdoc_to_pdf.insert(
                    pid_l,
                    (local_opt.clone(), pdf_name.clone(), remote_pdf_uri.clone()),
                );
            }
        }
    }

    for nb in notebooks.iter_mut() {
        if !nb.is_pdf_annotation || nb.attached_pdf_path.is_some() {
            continue;
        }
        let matched = nb
            .pdoc_id
            .as_deref()
            .and_then(|pid| pdoc_to_pdf.get(&pid.to_ascii_lowercase()))
            .or_else(|| {
                nb.book_id
                    .as_deref()
                    .and_then(|bid| pdoc_to_pdf.get(&bid.to_ascii_lowercase()))
            })
            .cloned();
        if let Some((local_opt, pdf_name, remote_uri)) = matched {
            apply_attached_pdf_to_notebook(nb, local_opt, pdf_name, Some(remote_uri));
        }
    }
}

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn link_attached_pdfs_via_gio(
    active_uri: &str,
    cache_root: &Path,
    notebooks: &mut [NotebookDocument],
) {
    let docs_uri = derive_documents_kio_uri(active_uri);
    let Ok(out) = Command::new("gio").args(["list", &docs_uri]).output() else {
        return;
    };
    if !out.status.success() {
        return;
    }

    let needed_ids: HashSet<String> = notebooks
        .iter()
        .filter(|n| n.is_pdf_annotation && n.attached_pdf_path.is_none())
        .flat_map(|n| [n.pdoc_id.as_deref(), n.book_id.as_deref()])
        .flatten()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    if needed_ids.is_empty() {
        return;
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut pdf_by_stem: HashMap<String, (String, String)> = HashMap::new();
    let mut candidate_folders: Vec<String> = Vec::new();

    for line in stdout.lines() {
        let entry = line.split('\t').next().unwrap_or("").trim().trim_end_matches('/');
        if entry.is_empty() || entry == "." || entry == ".." {
            continue;
        }
        if entry.to_ascii_lowercase().ends_with(".pdf") {
            let stem = strip_kindle_doc_folder_suffix(entry).to_ascii_lowercase();
            let remote = format!("{}/{}", docs_uri.trim_end_matches('/'), entry);
            pdf_by_stem.insert(stem, (entry.to_string(), remote));
        } else {
            candidate_folders.push(entry.to_string());
        }
    }

    let pdf_cache_dir = cache_root.join("documents");
    let _ = fs::create_dir_all(&pdf_cache_dir);
    let mut pdoc_to_pdf: HashMap<String, (Option<PathBuf>, String, String)> = HashMap::new();

    for folder in candidate_folders {
        let folder_uri = format!("{}/{}", docs_uri.trim_end_matches('/'), folder);
        let Ok(sub_out) = Command::new("gio").args(["list", &folder_uri]).output() else {
            continue;
        };
        if !sub_out.status.success() {
            continue;
        }
        let sub_stdout = String::from_utf8_lossy(&sub_out.stdout);
        let mut found_pids = Vec::new();
        let mut folder_pdf: Option<(String, String)> = None;

        for sub_line in sub_stdout.lines() {
            let sub_entry = sub_line
                .split('\t')
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches('/');
            if sub_entry.is_empty() || sub_entry == "." || sub_entry == ".." {
                continue;
            }
            if let Some(pid) = extract_pdoc_id_from_name(sub_entry) {
                let pid_l = pid.to_ascii_lowercase();
                if needed_ids.contains(&pid_l) {
                    found_pids.push(pid_l);
                }
            }
            if sub_entry.to_ascii_lowercase().ends_with(".pdf") && folder_pdf.is_none() {
                folder_pdf = Some((
                    sub_entry.to_string(),
                    format!("{}/{}", folder_uri, sub_entry),
                ));
            }
        }

        if found_pids.is_empty() {
            continue;
        }

        let target_pdf = folder_pdf.or_else(|| {
            let clean_stem = strip_kindle_doc_folder_suffix(&folder).to_ascii_lowercase();
            pdf_by_stem.get(&clean_stem).cloned()
        });

        if let Some((pdf_name, remote_pdf_uri)) = target_pdf {
            let local_pdf = pdf_cache_dir.join(sanitize_filename(&pdf_name));
            if !local_pdf.is_file() {
                let _ = Command::new("gio")
                    .args(["copy", &remote_pdf_uri, &local_pdf.to_string_lossy()])
                    .output();
            }
            let local_opt = local_pdf.is_file().then_some(local_pdf);
            for pid_l in found_pids {
                pdoc_to_pdf.insert(
                    pid_l,
                    (local_opt.clone(), pdf_name.clone(), remote_pdf_uri.clone()),
                );
            }
        }
    }

    for nb in notebooks.iter_mut() {
        if !nb.is_pdf_annotation || nb.attached_pdf_path.is_some() {
            continue;
        }
        let matched = nb
            .pdoc_id
            .as_deref()
            .and_then(|pid| pdoc_to_pdf.get(&pid.to_ascii_lowercase()))
            .or_else(|| {
                nb.book_id
                    .as_deref()
                    .and_then(|bid| pdoc_to_pdf.get(&bid.to_ascii_lowercase()))
            })
            .cloned();
        if let Some((local_opt, pdf_name, remote_uri)) = matched {
            apply_attached_pdf_to_notebook(nb, local_opt, pdf_name, Some(remote_uri));
        }
    }
}

// ============================================================================
// Fast Lazy / Viewport-Driven Discovery & On-Demand PDF Linking
// ============================================================================

#[derive(Debug, Clone)]
pub enum StubLoadTarget {
    LocalPath {
        path: PathBuf,
        display_path: String,
    },
    KioRemote {
        kio_bin: String,
        remote_nbk_uri: String,
        local_slot: PathBuf,
        is_single_file: bool,
        single_file_name: Option<String>,
    },
    GioRemote {
        remote_nbk_uri: String,
        local_slot: PathBuf,
        is_single_file: bool,
        single_file_name: Option<String>,
    },
    #[cfg(windows)]
    WindowsWpd {
        device_id: String,
        folder_object_id: String,
        nbk_object_id: String,
        journal_object_id: Option<String>,
        wal_object_id: Option<String>,
        local_slot: PathBuf,
        is_single_file: bool,
        single_file_name: Option<String>,
    },
    #[cfg(target_os = "macos")]
    MacOsAftCli {
        aft_bin: String,
        remote_nbk_path: String,
        local_slot: PathBuf,
        is_single_file: bool,
        single_file_name: Option<String>,
    },
    #[cfg(target_os = "macos")]
    MacOsLibMtp {
        getfile_bin: String,
        nbk_file_id: u64,
        journal_file_id: Option<u64>,
        wal_file_id: Option<u64>,
        local_slot: PathBuf,
        is_single_file: bool,
        single_file_name: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct DiscoveredStub {
    pub id: String,
    pub title: String,
    pub folder_name: String,
    pub is_pdf_annotation: bool,
    pub pdoc_id: Option<String>,
    pub source_display_path: String,
    pub modified_label: String,
    pub modified_unix_secs: u64,
    pub file_size_bytes: u64,
    pub load_target: StubLoadTarget,
}

impl DiscoveredStub {
    pub fn to_placeholder_document(&self) -> NotebookDocument {
        NotebookDocument {
            id: self.id.clone(),
            book_id: None,
            title: self.title.clone(),
            folder_name: self.folder_name.clone(),
            is_pdf_annotation: self.is_pdf_annotation,
            pdoc_id: self.pdoc_id.clone(),
            attached_pdf_path: None,
            attached_pdf_name: None,
            attached_pdf_remote_uri: None,
            hwr_preview: None,
            source_display_path: self.source_display_path.clone(),
            local_nbk_path: match &self.load_target {
                StubLoadTarget::LocalPath { path, .. } => Some(path.clone()),
                _ => None,
            },
            template: PaperTemplate::Blank,
            pages: Vec::new(),
            modified_label: self.modified_label.clone(),
            modified_unix_secs: self.modified_unix_secs,
            file_size_bytes: self.file_size_bytes,
            diagnostics: NotebookDiagnostics::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum DocumentsLinkContext {
    Local {
        root: PathBuf,
        active_dir: PathBuf,
        override_source_prefix: Option<String>,
    },
    Kio {
        kio_bin: String,
        active_uri: String,
        cache_root: PathBuf,
    },
    Gio {
        active_uri: String,
        cache_root: PathBuf,
    },
    #[cfg(windows)]
    WindowsWpd {
        device_id: String,
        documents_object_id: String,
        cache_root: PathBuf,
    },
    #[cfg(target_os = "macos")]
    MacOsAftCli {
        aft_bin: String,
        docs_remote_dir: String,
        cache_root: PathBuf,
    },
    #[cfg(target_os = "macos")]
    MacOsLibMtp {
        folders_bin: String,
        files_bin: String,
        getfile_bin: String,
        docs_folder_id: u64,
        cache_root: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub enum RemotePdfFetch {
    LocalOnly,
    Kio {
        kio_bin: String,
        cache_path: PathBuf,
    },
    Gio {
        cache_path: PathBuf,
    },
    #[cfg(windows)]
    WindowsWpd {
        device_id: String,
        object_id: String,
        cache_path: PathBuf,
    },
    #[cfg(target_os = "macos")]
    MacOsAftCli {
        aft_bin: String,
        remote_path: String,
        cache_path: PathBuf,
    },
    #[cfg(target_os = "macos")]
    MacOsLibMtp {
        getfile_bin: String,
        file_id: u64,
        cache_path: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub struct PdfMatchEntry {
    pub local_pdf: Option<PathBuf>,
    pub pdf_name: String,
    pub remote_uri: Option<String>,
    pub fetch: RemotePdfFetch,
}

#[derive(Debug, Clone, Default)]
pub struct PdfAttachmentIndex {
    pub by_pdoc_id: HashMap<String, PdfMatchEntry>,
}

#[derive(Debug, Clone)]
pub struct FastDiscoveryOutcome {
    pub stubs: Vec<DiscoveredStub>,
    pub active_source_label: String,
    pub status_message: String,
    pub connected_via_mtp: bool,
    pub documents_context: Option<DocumentsLinkContext>,
    pub errors: Vec<String>,
}

/// Performs fast metadata-only discovery of `.notebooks` entries (without parsing `.nbk`
/// payloads or scanning `documents/` PDFs), sorted newest-first (`modified_unix_secs` descending).
pub fn discover_notebook_stubs(uri_or_path: &str) -> FastDiscoveryOutcome {
    let trimmed = uri_or_path.trim();
    let target = if trimmed.is_empty() {
        DEFAULT_KINDLE_MTP_URI
    } else {
        trimmed
    };
    debug_log!("MTP", "discover_notebook_stubs target='{target}'");

    if is_mtp_uri(target) {
        discover_stubs_from_mtp(target)
    } else {
        let expanded = expand_tilde(target);
        debug_log!("MTP", "Scanning local path '{}'", expanded.display());
        discover_stubs_from_local_path(&expanded, None, false)
    }
}

fn discover_stubs_from_mtp(raw_mtp_uri: &str) -> FastDiscoveryOutcome {
    #[cfg(windows)]
    {
        return crate::mtp_windows::discover_stubs_windows_mtp(raw_mtp_uri);
    }

    #[cfg(target_os = "macos")]
    {
        return crate::mtp_macos::discover_stubs_macos_mtp(raw_mtp_uri);
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        discover_stubs_from_mtp_linux(raw_mtp_uri)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn discover_stubs_from_mtp_linux(raw_mtp_uri: &str) -> FastDiscoveryOutcome {
    let mut errors = Vec::new();
    let (storage_kio_uri, notebooks_kio_uri, subpath_parts) = normalize_kindle_kio_uris(raw_mtp_uri);
    debug_log!(
        "MTP",
        "Linux MTP discovery: storage='{storage_kio_uri}', notebooks='{notebooks_kio_uri}'"
    );

    for candidate_dir in find_existing_mtp_mount_dirs(&subpath_parts) {
        debug_log!("MTP", "Probing existing MTP mount dir '{}'", candidate_dir.display());
        let res = discover_stubs_from_local_path(&candidate_dir, None, true);
        if !res.stubs.is_empty() {
            return res;
        }
        errors.extend(res.errors);
    }

    for candidate_dir in find_existing_mtp_fuse_dirs(&subpath_parts) {
        debug_log!("MTP", "Probing existing kio-fuse/gvfs dir '{}'", candidate_dir.display());
        let res = discover_stubs_from_local_path(
            &candidate_dir,
            Some(notebooks_kio_uri.clone()),
            true,
        );
        if !res.stubs.is_empty() {
            return res;
        }
        errors.extend(res.errors);
    }

    for kio_target in [&notebooks_kio_uri, &storage_kio_uri] {
        debug_log!("MTP", "Trying org.kde.KIOFuse DBus mount for '{kio_target}'");
        if let Some(mounted_path) = try_kio_fuse_dbus_mount(kio_target) {
            debug_log!("MTP", "KIOFuse mounted at '{}'", mounted_path.display());
            let res = discover_stubs_from_local_path(
                &mounted_path,
                Some(notebooks_kio_uri.clone()),
                true,
            );
            if !res.stubs.is_empty() {
                return res;
            }
            let hidden = mounted_path.join(".notebooks");
            let res_hidden = discover_stubs_from_local_path(
                &hidden,
                Some(notebooks_kio_uri.clone()),
                true,
            );
            if !res_hidden.stubs.is_empty() {
                return res_hidden;
            }
        }
    }

    for candidate_dir in find_existing_mtp_fuse_dirs(&subpath_parts) {
        let res = discover_stubs_from_local_path(
            &candidate_dir,
            Some(notebooks_kio_uri.clone()),
            true,
        );
        if !res.stubs.is_empty() {
            return res;
        }
    }

    debug_log!("MTP", "Trying KDE kioclient listing for '{notebooks_kio_uri}'");
    if let Some(outcome) = try_kioclient_list_stubs(&notebooks_kio_uri, &mut errors) {
        if !outcome.stubs.is_empty() {
            return outcome;
        }
    }

    debug_log!("MTP", "Trying GNOME gio listing for '{notebooks_kio_uri}'");
    if let Some(outcome) = try_gio_list_stubs(&notebooks_kio_uri) {
        if !outcome.stubs.is_empty() {
            return outcome;
        }
    }

    debug_log!("MTP", "No MTP Kindle Scribe found (errors={errors:?})");

    let status_message = if errors.is_empty() {
        "Scribe is not connected".to_string()
    } else {
        format!(
            "Scribe is not connected ({})",
            errors.first().cloned().unwrap_or_default()
        )
    };

    FastDiscoveryOutcome {
        stubs: Vec::new(),
        active_source_label: notebooks_kio_uri,
        status_message,
        connected_via_mtp: false,
        documents_context: None,
        errors,
    }
}

pub fn discover_stubs_from_local_path(
    root: &Path,
    override_source_prefix: Option<String>,
    connected_via_mtp: bool,
) -> FastDiscoveryOutcome {
    let mut errors = Vec::new();
    let mut stubs = Vec::new();
    let mut visited_files = HashSet::new();

    if root.is_file() {
        let disp = override_source_prefix
            .clone()
            .unwrap_or_else(|| root.display().to_string());
        if let Some(stub) = build_local_stub_from_nbk_path(root, disp.clone()) {
            stubs.push(stub);
        } else {
            errors.push(format!("Could not inspect notebook at {disp}"));
        }
        let label = override_source_prefix.unwrap_or_else(|| root.display().to_string());
        let status = if stubs.is_empty() {
            format!("Could not read notebook at {label}")
        } else {
            format!("Indexed notebook from {label}")
        };
        return FastDiscoveryOutcome {
            stubs,
            active_source_label: label,
            status_message: status,
            connected_via_mtp,
            documents_context: None,
            errors,
        };
    }

    let explicit_roots = [
        root.join(".notebooks"),
        root.join("Internal Storage").join(".notebooks"),
        root.join("system").join(".notebooks"),
        root.to_path_buf(),
    ];

    let mut active_dir = root.to_path_buf();
    for candidate in &explicit_roots {
        if candidate.is_dir() {
            let before = stubs.len();
            scan_dir_stubs_recursive(
                candidate,
                0,
                4,
                override_source_prefix.as_deref(),
                candidate,
                &mut visited_files,
                &mut stubs,
            );
            if stubs.len() > before {
                active_dir = candidate.clone();
                break;
            }
        }
    }

    // Sort newest first ("last notes taken first")
    stubs.sort_by(|a, b| {
        b.modified_unix_secs
            .cmp(&a.modified_unix_secs)
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });

    let label = override_source_prefix
        .clone()
        .unwrap_or_else(|| active_dir.display().to_string());
    let count = stubs.len();
    let status = if count > 0 {
        format!("Indexed {count} notebook(s) in {label}")
    } else {
        format!("0 notebooks found in {label}")
    };

    FastDiscoveryOutcome {
        stubs,
        active_source_label: label,
        status_message: status,
        connected_via_mtp,
        documents_context: Some(DocumentsLinkContext::Local {
            root: root.to_path_buf(),
            active_dir,
            override_source_prefix,
        }),
        errors,
    }
}

fn scan_dir_stubs_recursive(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    source_prefix: Option<&str>,
    scan_root: &Path,
    visited_files: &mut HashSet<PathBuf>,
    stubs: &mut Vec<DiscoveredStub>,
) {
    if depth > max_depth {
        return;
    }

    if let Some(nbk_file) = resolve_nbk_file(dir) {
        let canonical = nbk_file.canonicalize().unwrap_or_else(|_| nbk_file.clone());
        if visited_files.insert(canonical) {
            let disp = build_display_path(source_prefix, scan_root, &nbk_file);
            if let Some(stub) = build_local_stub_from_nbk_path(&nbk_file, disp) {
                stubs.push(stub);
            }
        }
        if nbk_file.file_name().and_then(|s| s.to_str()) == Some("nbk") && depth > 0 {
            return;
        }
    }

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name == "." || name == ".." {
            continue;
        }
        if path.is_dir() {
            let nl = name.to_ascii_lowercase();
            if nl.ends_with(".sdr") || nl == "audible" || nl == "fonts" || nl == "dictionaries" {
                continue;
            }
            scan_dir_stubs_recursive(
                &path,
                depth + 1,
                max_depth,
                source_prefix,
                scan_root,
                visited_files,
                stubs,
            );
        } else if path.is_file() && is_probable_nbk_file(&path, name) {
            let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
            if visited_files.insert(canonical) {
                let disp = build_display_path(source_prefix, scan_root, &path);
                if let Some(stub) = build_local_stub_from_nbk_path(&path, disp) {
                    stubs.push(stub);
                }
            }
        }
    }
}

fn build_local_stub_from_nbk_path(nbk_file: &Path, display_path: String) -> Option<DiscoveredStub> {
    let fname = nbk_file.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let folder_name = if fname.eq_ignore_ascii_case("nbk") {
        nbk_file
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("notebook")
            .to_string()
    } else {
        nbk_file
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("notebook")
            .to_string()
    };

    let (is_pdf_annotation, pdoc_id) =
        detect_pdoc_from_paths(&folder_name, nbk_file, &display_path);
    let id = pdoc_id.clone().unwrap_or_else(|| folder_name.clone());

    let meta = fs::metadata(nbk_file).ok();
    let mut best_mtime = meta.as_ref().and_then(|m| m.modified().ok());
    let file_size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);

    // Check `-journal` or `-wal` mtime if newer (metadata syscall only, no file open)
    if let Some(parent) = nbk_file.parent() {
        for suffix in ["-journal", "-wal"] {
            let sidecar = parent.join(format!("{fname}{suffix}"));
            if let Ok(sm) = fs::metadata(&sidecar) {
                if let Ok(st) = sm.modified() {
                    if best_mtime.map(|cur| st > cur).unwrap_or(true) {
                        best_mtime = Some(st);
                    }
                }
            }
        }
    }

    let modified_unix_secs = best_mtime
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let modified_label = format_modified_time(best_mtime);

    let title = lookup_saved_notebook_name(&id, None)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            let cleaned = clean_notebook_folder_title(&id);
            if !cleaned.is_empty() && !cleaned.starts_with("Kindle Notebook (") {
                cleaned
            } else if modified_unix_secs > 0 {
                format!("Note • {modified_label}")
            } else {
                cleaned
            }
        });

    Some(DiscoveredStub {
        id,
        title,
        folder_name,
        is_pdf_annotation,
        pdoc_id,
        source_display_path: display_path.clone(),
        modified_label,
        modified_unix_secs,
        file_size_bytes,
        load_target: StubLoadTarget::LocalPath {
            path: nbk_file.to_path_buf(),
            display_path,
        },
    })
}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn make_remote_stub_public(
    entry_name: &str,
    remote_nbk_uri: &str,
    modified_unix_secs: u64,
    file_size_bytes: u64,
    load_target: StubLoadTarget,
) -> DiscoveredStub {
    make_remote_stub(
        entry_name,
        remote_nbk_uri,
        modified_unix_secs,
        file_size_bytes,
        load_target,
    )
}

fn make_remote_stub(
    entry_name: &str,
    remote_nbk_uri: &str,
    modified_unix_secs: u64,
    file_size_bytes: u64,
    load_target: StubLoadTarget,
) -> DiscoveredStub {
    let (is_pdf_annotation, pdoc_id) =
        detect_pdoc_from_paths(entry_name, Path::new(entry_name), remote_nbk_uri);
    let id = pdoc_id
        .clone()
        .unwrap_or_else(|| entry_name.trim_end_matches(".nbk").to_string());
    let modified_label = format_modified_unix_secs(modified_unix_secs);
    let title = lookup_saved_notebook_name(&id, None)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            let cleaned = clean_notebook_folder_title(&id);
            if !cleaned.is_empty() && !cleaned.starts_with("Kindle Notebook (") {
                cleaned
            } else if modified_unix_secs > 0 {
                format!("Note • {modified_label}")
            } else {
                cleaned
            }
        });

    DiscoveredStub {
        id,
        title,
        folder_name: entry_name.to_string(),
        is_pdf_annotation,
        pdoc_id,
        source_display_path: remote_nbk_uri.to_string(),
        modified_label,
        modified_unix_secs,
        file_size_bytes,
        load_target,
    }
}

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn try_kioclient_list_stubs(
    notebooks_kio_uri: &str,
    errors: &mut Vec<String>,
) -> Option<FastDiscoveryOutcome> {
    let binaries = ["kioclient6", "kioclient", "kioclient5"];
    let mut candidate_uris = vec![notebooks_kio_uri.to_string()];

    let mut kio_bin_opt = None;
    let mut initial_ls_out = None;
    for bin in binaries {
        let Ok(output) = Command::new(bin)
            .args(["--noninteractive", "ls", notebooks_kio_uri])
            .output()
        else {
            continue;
        };
        kio_bin_opt = Some(bin);
        if output.status.success() {
            initial_ls_out = Some((
                notebooks_kio_uri.to_string(),
                String::from_utf8_lossy(&output.stdout).into_owned(),
            ));
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if !stderr.is_empty() {
                errors.push(format!("{bin} ls: {stderr}"));
            }
        }
        break;
    }

    let kio_bin = kio_bin_opt?;
    let (active_uri, entries_out) = if let Some(found) = initial_ls_out {
        found
    } else {
        if let Ok(devs_out) = Command::new(kio_bin)
            .args(["--noninteractive", "ls", "mtp:/"])
            .output()
        {
            if devs_out.status.success() {
                let devs = String::from_utf8_lossy(&devs_out.stdout);
                for dev in devs.lines() {
                    let dev = dev.trim().trim_end_matches('/');
                    if dev.is_empty() || dev == "." || dev == ".." {
                        continue;
                    }
                    candidate_uris.push(format!("mtp:/{dev}/Internal Storage/.notebooks"));
                    candidate_uris.push(format!("mtp:/{dev}/.notebooks"));
                }
            }
        }
        let mut matched = None;
        for uri in candidate_uris.iter().skip(1) {
            if let Ok(out) = Command::new(kio_bin)
                .args(["--noninteractive", "ls", uri])
                .output()
            {
                if out.status.success() {
                    matched = Some((
                        uri.clone(),
                        String::from_utf8_lossy(&out.stdout).into_owned(),
                    ));
                    break;
                }
            }
        }
        matched?
    };

    let cache_root = std::env::temp_dir().join("kindle_scribe_kio_cache");
    let _ = fs::create_dir_all(&cache_root);

    let mut stubs = Vec::new();
    for line in entries_out.lines() {
        let entry = line.trim().trim_end_matches('/');
        if entry.is_empty() || entry == "." || entry == ".." {
            continue;
        }
        let local_slot = cache_root.join(sanitize_filename(entry));
        let is_single =
            entry.to_ascii_lowercase().ends_with(".nbk") || entry.eq_ignore_ascii_case("nbk");
        let remote_nbk = if is_single {
            format!("{}/{}", active_uri.trim_end_matches('/'), entry)
        } else {
            format!("{}/{}/nbk", active_uri.trim_end_matches('/'), entry)
        };
        stubs.push(make_remote_stub(
            entry,
            &remote_nbk,
            0,
            0,
            StubLoadTarget::KioRemote {
                kio_bin: kio_bin.to_string(),
                remote_nbk_uri: remote_nbk.clone(),
                local_slot,
                is_single_file: is_single,
                single_file_name: is_single.then(|| entry.to_string()),
            },
        ));
    }

    let count = stubs.len();
    Some(FastDiscoveryOutcome {
        stubs,
        active_source_label: active_uri.clone(),
        status_message: format!("Connected via KDE MTP ({active_uri}) — {count} notebook(s) indexed"),
        connected_via_mtp: true,
        documents_context: Some(DocumentsLinkContext::Kio {
            kio_bin: kio_bin.to_string(),
            active_uri,
            cache_root,
        }),
        errors: errors.clone(),
    })
}

#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn try_gio_list_stubs(notebooks_kio_uri: &str) -> Option<FastDiscoveryOutcome> {
    let gio_uri = if let Some(rest) = notebooks_kio_uri.strip_prefix("mtp:/") {
        if rest.starts_with('/') {
            format!("mtp:{rest}")
        } else {
            format!("mtp://{rest}")
        }
    } else {
        notebooks_kio_uri.to_string()
    };

    let mut candidate_uris = vec![gio_uri];
    if let Ok(devs_out) = Command::new("gio").args(["list", "mtp://"]).output() {
        if devs_out.status.success() {
            let devs = String::from_utf8_lossy(&devs_out.stdout);
            for dev in devs.lines() {
                let dev = dev.trim().trim_end_matches('/');
                if dev.is_empty() || dev == "." || dev == ".." {
                    continue;
                }
                candidate_uris.push(format!("mtp://{dev}/Internal Storage/.notebooks"));
                candidate_uris.push(format!("mtp://{dev}/.notebooks"));
            }
        }
    }

    let mut found_list = None;
    for uri in &candidate_uris {
        if let Ok(out) = Command::new("gio")
            .args(["list", "-a", "time::modified,standard::size", uri])
            .output()
        {
            if out.status.success() {
                found_list = Some((
                    uri.clone(),
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                ));
                break;
            }
        }
    }

    let (active_uri, stdout) = found_list?;
    let cache_root = std::env::temp_dir().join("kindle_scribe_gio_cache");
    let _ = fs::create_dir_all(&cache_root);

    let mut stubs = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.split('\t');
        let name = parts.next().unwrap_or("").trim().trim_end_matches('/');
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let mut mtime_secs = 0u64;
        let mut size_bytes = 0u64;
        for token in parts {
            for kv in token.split_whitespace() {
                if let Some(v) = kv.strip_prefix("time::modified=") {
                    if let Ok(parsed) = v.parse::<u64>() {
                        mtime_secs = parsed;
                    }
                } else if let Some(v) = kv.strip_prefix("standard::size=") {
                    if let Ok(parsed) = v.parse::<u64>() {
                        size_bytes = parsed;
                    }
                }
            }
        }

        let local_slot = cache_root.join(sanitize_filename(name));
        let is_single =
            name.to_ascii_lowercase().ends_with(".nbk") || name.eq_ignore_ascii_case("nbk");
        let remote_nbk = if is_single {
            format!("{}/{}", active_uri.trim_end_matches('/'), name)
        } else {
            format!("{}/{}/nbk", active_uri.trim_end_matches('/'), name)
        };
        stubs.push(make_remote_stub(
            name,
            &remote_nbk,
            mtime_secs,
            size_bytes,
            StubLoadTarget::GioRemote {
                remote_nbk_uri: remote_nbk.clone(),
                local_slot,
                is_single_file: is_single,
                single_file_name: is_single.then(|| name.to_string()),
            },
        ));
    }

    stubs.sort_by(|a, b| {
        b.modified_unix_secs
            .cmp(&a.modified_unix_secs)
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });

    let count = stubs.len();
    Some(FastDiscoveryOutcome {
        stubs,
        active_source_label: active_uri.clone(),
        status_message: format!("Connected via GIO MTP ({active_uri}) — {count} notebook(s) indexed"),
        connected_via_mtp: true,
        documents_context: Some(DocumentsLinkContext::Gio {
            active_uri,
            cache_root,
        }),
        errors: Vec::new(),
    })
}

/// Parses a single `DiscoveredStub` (copying remote `.nbk` over MTP if needed).
pub fn load_stub_notebook(stub: &DiscoveredStub) -> Result<NotebookDocument, String> {
    debug_log!(
        "MTP",
        "Loading notebook stub id='{}' pdoc={} source='{}'",
        stub.id,
        stub.is_pdf_annotation,
        stub.source_display_path
    );
    match &stub.load_target {
        StubLoadTarget::LocalPath { path, display_path } => {
            read_nbk_notebook(path, Some(display_path.clone()))
        }
        StubLoadTarget::KioRemote {
            kio_bin,
            remote_nbk_uri,
            local_slot,
            is_single_file,
            single_file_name,
        } => {
            let _ = fs::create_dir_all(local_slot);
            if *is_single_file {
                let fname = single_file_name.as_deref().unwrap_or("nbk");
                let local_file = local_slot.join(fname);
                if !kio_copy_file(kio_bin, remote_nbk_uri, &local_file) {
                    return Err(format!("Failed copying remote MTP file {remote_nbk_uri}"));
                }
                read_nbk_notebook(&local_file, Some(remote_nbk_uri.clone()))
            } else {
                let local_nbk = local_slot.join("nbk");
                if !kio_copy_file(kio_bin, remote_nbk_uri, &local_nbk) {
                    return Err(format!("Failed copying remote MTP notebook {remote_nbk_uri}"));
                }
                for suffix in ["-journal", "-wal"] {
                    let remote_j = format!("{remote_nbk_uri}{suffix}");
                    let local_j = local_slot.join(format!("nbk{suffix}"));
                    let _ = kio_copy_file(kio_bin, &remote_j, &local_j);
                }
                let mut doc = read_nbk_notebook(local_slot, Some(remote_nbk_uri.clone()))?;
                if stub.modified_unix_secs > 0 {
                    doc.modified_unix_secs = stub.modified_unix_secs;
                    doc.modified_label = stub.modified_label.clone();
                }
                Ok(doc)
            }
        }
        StubLoadTarget::GioRemote {
            remote_nbk_uri,
            local_slot,
            is_single_file,
            single_file_name,
        } => {
            let _ = fs::create_dir_all(local_slot);
            if *is_single_file {
                let fname = single_file_name.as_deref().unwrap_or("nbk");
                let local_file = local_slot.join(fname);
                let _ = fs::remove_file(&local_file);
                let cp = Command::new("gio")
                    .args(["copy", remote_nbk_uri, &local_file.to_string_lossy()])
                    .output()
                    .map_err(|e| format!("gio copy failed: {e}"))?;
                if !cp.status.success() || !local_file.is_file() {
                    return Err(format!("Failed copying GIO MTP file {remote_nbk_uri}"));
                }
                let mut doc = read_nbk_notebook(&local_file, Some(remote_nbk_uri.clone()))?;
                if stub.modified_unix_secs > 0 {
                    doc.modified_unix_secs = stub.modified_unix_secs;
                    doc.modified_label = stub.modified_label.clone();
                }
                Ok(doc)
            } else {
                let local_nbk = local_slot.join("nbk");
                let _ = fs::remove_file(&local_nbk);
                let cp = Command::new("gio")
                    .args(["copy", remote_nbk_uri, &local_nbk.to_string_lossy()])
                    .output()
                    .map_err(|e| format!("gio copy failed: {e}"))?;
                if !cp.status.success() || !local_nbk.is_file() {
                    return Err(format!("Failed copying GIO MTP notebook {remote_nbk_uri}"));
                }
                for suffix in ["-journal", "-wal"] {
                    let remote_j = format!("{remote_nbk_uri}{suffix}");
                    let local_j = local_slot.join(format!("nbk{suffix}"));
                    let _ = Command::new("gio")
                        .args(["copy", &remote_j, &local_j.to_string_lossy()])
                        .output();
                }
                let mut doc = read_nbk_notebook(local_slot, Some(remote_nbk_uri.clone()))?;
                if stub.modified_unix_secs > 0 {
                    doc.modified_unix_secs = stub.modified_unix_secs;
                    doc.modified_label = stub.modified_label.clone();
                }
                Ok(doc)
            }
        }
        #[cfg(windows)]
        StubLoadTarget::WindowsWpd {
            device_id,
            nbk_object_id,
            journal_object_id,
            wal_object_id,
            local_slot,
            is_single_file,
            single_file_name,
            ..
        } => crate::mtp_windows::load_windows_wpd_stub(
            stub,
            device_id,
            nbk_object_id,
            journal_object_id.as_deref(),
            wal_object_id.as_deref(),
            local_slot,
            *is_single_file,
            single_file_name.as_deref(),
        ),
        #[cfg(target_os = "macos")]
        StubLoadTarget::MacOsAftCli {
            aft_bin,
            remote_nbk_path,
            local_slot,
            is_single_file,
            single_file_name,
        } => crate::mtp_macos::load_macos_aft_stub(
            stub,
            aft_bin,
            remote_nbk_path,
            local_slot,
            *is_single_file,
            single_file_name.as_deref(),
        ),
        #[cfg(target_os = "macos")]
        StubLoadTarget::MacOsLibMtp {
            getfile_bin,
            nbk_file_id,
            journal_file_id,
            wal_file_id,
            local_slot,
            is_single_file,
            single_file_name,
        } => crate::mtp_macos::load_macos_libmtp_stub(
            stub,
            getfile_bin,
            *nbk_file_id,
            *journal_file_id,
            *wal_file_id,
            local_slot,
            *is_single_file,
            single_file_name.as_deref(),
        ),
    }
}

/// Scans `documents/` ONLY once the user enters the PDF annotations view, mapping
/// `{random_id}` -> PDF location without copying remote PDF files eagerly.
pub fn build_pdf_attachment_index(
    ctx: &DocumentsLinkContext,
    needed_ids: &HashSet<String>,
) -> PdfAttachmentIndex {
    let mut index = PdfAttachmentIndex::default();
    if needed_ids.is_empty() {
        return index;
    }

    match ctx {
        DocumentsLinkContext::Local {
            root,
            active_dir,
            override_source_prefix,
        } => {
            let mut doc_dirs = Vec::new();
            for base in [Some(active_dir.as_path()), Some(root.as_path())] {
                if let Some(b) = base {
                    if let Some(parent) = b.parent() {
                        doc_dirs.push(parent.join("documents"));
                        if let Some(gp) = parent.parent() {
                            doc_dirs.push(gp.join("documents"));
                        }
                    }
                    doc_dirs.push(b.join("documents"));
                    doc_dirs.push(b.join("Internal Storage").join("documents"));
                }
            }
            if !doc_dirs.iter().any(|d| d.is_dir()) {
                if let Some(pref) = override_source_prefix {
                    if is_mtp_uri(pref) {
                        let docs_uri = derive_documents_kio_uri(pref);
                        if let Some(mounted_docs) = try_kio_fuse_dbus_mount(&docs_uri) {
                            doc_dirs.insert(0, mounted_docs);
                        }
                    }
                }
            }
            let mut seen_dirs = HashSet::new();
            for docs_dir in doc_dirs {
                if !docs_dir.is_dir() {
                    continue;
                }
                let canon = docs_dir.canonicalize().unwrap_or_else(|_| docs_dir.clone());
                if !seen_dirs.insert(canon) {
                    continue;
                }
                let mut pdf_files = Vec::new();
                let mut pdoc_entries = Vec::new();
                collect_documents_pdfs_and_pdocs(
                    &docs_dir,
                    0,
                    4,
                    &mut pdf_files,
                    &mut pdoc_entries,
                );
                for (pdoc_id_lower, doc_folder) in pdoc_entries {
                    if index.by_pdoc_id.contains_key(&pdoc_id_lower) {
                        continue;
                    }
                    if let Some((pdf_path, pdf_name)) =
                        find_pdf_for_doc_folder(&docs_dir, &doc_folder, &pdf_files)
                    {
                        index.by_pdoc_id.insert(
                            pdoc_id_lower,
                            PdfMatchEntry {
                                local_pdf: Some(pdf_path),
                                pdf_name,
                                remote_uri: None,
                                fetch: RemotePdfFetch::LocalOnly,
                            },
                        );
                    }
                }
            }

            if index.by_pdoc_id.is_empty() {
                if let Some(pref) = override_source_prefix {
                    if is_mtp_uri(pref) {
                        let cache_root = std::env::temp_dir().join("kindle_scribe_kio_cache");
                        for bin in ["kioclient6", "kioclient", "kioclient5"] {
                            if Command::new(bin).arg("--version").output().is_ok() {
                                return build_pdf_index_via_kioclient(
                                    bin,
                                    pref,
                                    &cache_root,
                                    needed_ids,
                                );
                            }
                        }
                    }
                }
            }
        }
        DocumentsLinkContext::Kio {
            kio_bin,
            active_uri,
            cache_root,
        } => {
            return build_pdf_index_via_kioclient(kio_bin, active_uri, cache_root, needed_ids);
        }
        DocumentsLinkContext::Gio {
            active_uri,
            cache_root,
        } => {
            return build_pdf_index_via_gio(active_uri, cache_root, needed_ids);
        }
        #[cfg(windows)]
        DocumentsLinkContext::WindowsWpd {
            device_id,
            documents_object_id,
            cache_root,
        } => {
            return crate::mtp_windows::build_pdf_index_windows_wpd(
                device_id,
                documents_object_id,
                cache_root,
                needed_ids,
            );
        }
        #[cfg(target_os = "macos")]
        DocumentsLinkContext::MacOsAftCli {
            aft_bin,
            docs_remote_dir,
            cache_root,
        } => {
            return crate::mtp_macos::build_pdf_index_macos_aft(
                aft_bin,
                docs_remote_dir,
                cache_root,
                needed_ids,
            );
        }
        #[cfg(target_os = "macos")]
        DocumentsLinkContext::MacOsLibMtp {
            folders_bin,
            files_bin,
            getfile_bin,
            docs_folder_id,
            cache_root,
        } => {
            return crate::mtp_macos::build_pdf_index_macos_libmtp(
                folders_bin,
                files_bin,
                getfile_bin,
                *docs_folder_id,
                cache_root,
                needed_ids,
            );
        }
    }

    index
}

fn build_pdf_index_via_kioclient(
    kio_bin: &str,
    active_uri: &str,
    cache_root: &Path,
    needed_ids: &HashSet<String>,
) -> PdfAttachmentIndex {
    let mut index = PdfAttachmentIndex::default();
    let docs_uri = derive_documents_kio_uri(active_uri);
    let root_uri = docs_uri.trim_end_matches('/').to_string();

    // BFS up to depth 5 inside `documents/` so subfolders like `documents/Books/doc.pdf` work
    let mut pdf_by_parent_and_stem: HashMap<(String, String), (String, String)> = HashMap::new();
    let mut pdf_by_stem: HashMap<String, (String, String)> = HashMap::new();
    let mut pdoc_folders: Vec<(String, String, String, Vec<String>, Option<(String, String)>)> =
        Vec::new();
    let mut queue: Vec<(String, String, usize)> = vec![(String::new(), root_uri.clone(), 0)];

    while let Some((parent_uri, dir_uri, depth)) = queue.pop() {
        if depth > 5 {
            continue;
        }
        let Ok(out) = Command::new(kio_bin)
            .args(["--noninteractive", "ls", &dir_uri])
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }

        let dir_name = dir_uri.rsplit('/').next().unwrap_or("").to_string();
        let mut found_pids = Vec::new();
        let mut folder_pdf: Option<(String, String)> = None;

        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let entry = line.trim().trim_end_matches('/');
            if entry.is_empty() || entry == "." || entry == ".." {
                continue;
            }
            let entry_uri = format!("{}/{}", dir_uri.trim_end_matches('/'), entry);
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
                    (dir_uri.clone(), stem.clone()),
                    (entry.to_string(), entry_uri.clone()),
                );
                pdf_by_stem
                    .entry(stem)
                    .or_insert_with(|| (entry.to_string(), entry_uri.clone()));
                if folder_pdf.is_none() {
                    folder_pdf = Some((entry.to_string(), entry_uri));
                }
            } else if depth < 5 && !lower.contains('.') || lower.ends_with(".sdr") {
                queue.push((dir_uri.clone(), entry_uri, depth + 1));
            }
        }

        if !found_pids.is_empty() {
            pdoc_folders.push((parent_uri, dir_uri, dir_name, found_pids, folder_pdf));
        }
    }

    let pdf_cache_dir = cache_root.join("documents");
    let _ = fs::create_dir_all(&pdf_cache_dir);

    for (parent_uri, _dir_uri, folder_name, found_pids, folder_pdf) in pdoc_folders {
        let clean_stem = strip_kindle_doc_folder_suffix(&folder_name).to_ascii_lowercase();
        let target_pdf = folder_pdf
            .or_else(|| {
                pdf_by_parent_and_stem
                    .get(&(parent_uri, clean_stem.clone()))
                    .cloned()
            })
            .or_else(|| pdf_by_stem.get(&clean_stem).cloned());
        if let Some((pdf_name, remote_pdf_uri)) = target_pdf {
            let local_pdf = pdf_cache_dir.join(sanitize_filename(&pdf_name));
            for pid_l in found_pids {
                index.by_pdoc_id.insert(
                    pid_l,
                    PdfMatchEntry {
                        local_pdf: local_pdf.is_file().then_some(local_pdf.clone()),
                        pdf_name: pdf_name.clone(),
                        remote_uri: Some(remote_pdf_uri.clone()),
                        fetch: RemotePdfFetch::Kio {
                            kio_bin: kio_bin.to_string(),
                            cache_path: local_pdf.clone(),
                        },
                    },
                );
            }
        }
    }
    index
}

fn build_pdf_index_via_gio(
    active_uri: &str,
    cache_root: &Path,
    needed_ids: &HashSet<String>,
) -> PdfAttachmentIndex {
    let mut index = PdfAttachmentIndex::default();
    let docs_uri = derive_documents_kio_uri(active_uri);
    let root_uri = docs_uri.trim_end_matches('/').to_string();

    let mut pdf_by_parent_and_stem: HashMap<(String, String), (String, String)> = HashMap::new();
    let mut pdf_by_stem: HashMap<String, (String, String)> = HashMap::new();
    let mut pdoc_folders: Vec<(String, String, String, Vec<String>, Option<(String, String)>)> =
        Vec::new();
    let mut queue: Vec<(String, String, usize)> = vec![(String::new(), root_uri.clone(), 0)];

    while let Some((parent_uri, dir_uri, depth)) = queue.pop() {
        if depth > 5 {
            continue;
        }
        let Ok(out) = Command::new("gio").args(["list", &dir_uri]).output() else {
            continue;
        };
        if !out.status.success() {
            continue;
        }

        let dir_name = dir_uri.rsplit('/').next().unwrap_or("").to_string();
        let mut found_pids = Vec::new();
        let mut folder_pdf: Option<(String, String)> = None;

        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let entry = line
                .split('\t')
                .next()
                .unwrap_or("")
                .trim()
                .trim_end_matches('/');
            if entry.is_empty() || entry == "." || entry == ".." {
                continue;
            }
            let entry_uri = format!("{}/{}", dir_uri.trim_end_matches('/'), entry);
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
                    (dir_uri.clone(), stem.clone()),
                    (entry.to_string(), entry_uri.clone()),
                );
                pdf_by_stem
                    .entry(stem)
                    .or_insert_with(|| (entry.to_string(), entry_uri.clone()));
                if folder_pdf.is_none() {
                    folder_pdf = Some((entry.to_string(), entry_uri));
                }
            } else if depth < 5 && (!lower.contains('.') || lower.ends_with(".sdr")) {
                queue.push((dir_uri.clone(), entry_uri, depth + 1));
            }
        }

        if !found_pids.is_empty() {
            pdoc_folders.push((parent_uri, dir_uri, dir_name, found_pids, folder_pdf));
        }
    }

    let pdf_cache_dir = cache_root.join("documents");
    let _ = fs::create_dir_all(&pdf_cache_dir);

    for (parent_uri, _dir_uri, folder_name, found_pids, folder_pdf) in pdoc_folders {
        let clean_stem = strip_kindle_doc_folder_suffix(&folder_name).to_ascii_lowercase();
        let target_pdf = folder_pdf
            .or_else(|| {
                pdf_by_parent_and_stem
                    .get(&(parent_uri, clean_stem.clone()))
                    .cloned()
            })
            .or_else(|| pdf_by_stem.get(&clean_stem).cloned());
        if let Some((pdf_name, remote_pdf_uri)) = target_pdf {
            let local_pdf = pdf_cache_dir.join(sanitize_filename(&pdf_name));
            for pid_l in found_pids {
                index.by_pdoc_id.insert(
                    pid_l,
                    PdfMatchEntry {
                        local_pdf: local_pdf.is_file().then_some(local_pdf.clone()),
                        pdf_name: pdf_name.clone(),
                        remote_uri: Some(remote_pdf_uri.clone()),
                        fetch: RemotePdfFetch::Gio {
                            cache_path: local_pdf.clone(),
                        },
                    },
                );
            }
        }
    }
    index
}

/// Attaches the matching original PDF to a single `NotebookDocument`, downloading a remote
/// MTP PDF on demand ONLY when this notebook is actually rendered/opened.
pub fn attach_pdf_from_index(index: &PdfAttachmentIndex, nb: &mut NotebookDocument) {
    if !nb.is_pdf_annotation || nb.attached_pdf_path.is_some() {
        return;
    }
    let matched = nb
        .pdoc_id
        .as_deref()
        .and_then(|pid| index.by_pdoc_id.get(&pid.to_ascii_lowercase()))
        .or_else(|| {
            nb.book_id
                .as_deref()
                .and_then(|bid| index.by_pdoc_id.get(&bid.to_ascii_lowercase()))
        })
        .cloned();

    if let Some(entry) = matched {
        let local_opt = match entry.local_pdf {
            Some(p) if p.is_file() => Some(p),
            _ => match (&entry.fetch, &entry.remote_uri) {
                (
                    RemotePdfFetch::Kio {
                        kio_bin,
                        cache_path,
                    },
                    Some(remote),
                ) => {
                    if cache_path.is_file() || kio_copy_file(kio_bin, remote, cache_path) {
                        Some(cache_path.clone())
                    } else {
                        None
                    }
                }
                (RemotePdfFetch::Gio { cache_path }, Some(remote)) => {
                    if !cache_path.is_file() {
                        let _ = Command::new("gio")
                            .args(["copy", remote, &cache_path.to_string_lossy()])
                            .output();
                    }
                    cache_path.is_file().then_some(cache_path.clone())
                }
                #[cfg(windows)]
                (
                    RemotePdfFetch::WindowsWpd {
                        device_id,
                        object_id,
                        cache_path,
                    },
                    _,
                ) => {
                    if cache_path.is_file()
                        || crate::mtp_windows::wpd_copy_object_to_file(
                            device_id, object_id, cache_path,
                        )
                        .is_ok()
                    {
                        Some(cache_path.clone())
                    } else {
                        None
                    }
                }
                #[cfg(target_os = "macos")]
                (
                    RemotePdfFetch::MacOsAftCli {
                        aft_bin,
                        remote_path,
                        cache_path,
                    },
                    _,
                ) => {
                    if !cache_path.is_file() {
                        let _ = Command::new(aft_bin)
                            .args(["get", remote_path, &cache_path.to_string_lossy()])
                            .output();
                    }
                    cache_path.is_file().then_some(cache_path.clone())
                }
                #[cfg(target_os = "macos")]
                (
                    RemotePdfFetch::MacOsLibMtp {
                        getfile_bin,
                        file_id,
                        cache_path,
                    },
                    _,
                ) => {
                    if !cache_path.is_file() {
                        let _ = Command::new(getfile_bin)
                            .arg(file_id.to_string())
                            .arg(cache_path)
                            .output();
                    }
                    cache_path.is_file().then_some(cache_path.clone())
                }
                _ => None,
            },
        };
        apply_attached_pdf_to_notebook(nb, local_opt, entry.pdf_name, entry.remote_uri);
    }
}
