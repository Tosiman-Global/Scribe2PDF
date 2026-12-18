#![cfg(windows)]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use windows::core::{GUID, HSTRING, PWSTR};
use windows::Win32::Devices::PortableDevices::{
    IEnumPortableDeviceObjectIDs, IPortableDevice, IPortableDeviceContent,
    IPortableDeviceKeyCollection, IPortableDeviceManager, IPortableDevicePropVariantCollection,
    IPortableDeviceProperties, IPortableDeviceResources, IPortableDeviceValues, PortableDeviceFTM,
    PortableDeviceKeyCollection, PortableDeviceManager, PortableDevicePropVariantCollection,
    PortableDeviceValues, PORTABLE_DEVICE_DELETE_WITH_RECURSION, WPD_CLIENT_MAJOR_VERSION,
    WPD_CLIENT_MINOR_VERSION, WPD_CLIENT_NAME, WPD_CLIENT_REVISION, WPD_CONTENT_TYPE_FOLDER,
    WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT, WPD_DEVICE_OBJECT_ID, WPD_OBJECT_CONTENT_TYPE,
    WPD_OBJECT_DATE_MODIFIED, WPD_OBJECT_NAME, WPD_OBJECT_ORIGINAL_FILE_NAME, WPD_OBJECT_SIZE,
    WPD_RESOURCE_DEFAULT,
};
use windows::Win32::Foundation::S_OK;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IStream, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Variant::{VT_BSTR, VT_DATE, VT_FILETIME, VT_LPWSTR, VT_UI4, VT_UI8};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

use crate::model::NotebookDocument;
use crate::mtp::{
    discover_stubs_from_local_path, make_remote_stub_public, sanitize_filename,
    strip_kindle_doc_folder_suffix, DiscoveredStub, DocumentsLinkContext, FastDiscoveryOutcome,
    PdfAttachmentIndex, PdfMatchEntry, RemotePdfFetch, StubLoadTarget,
};
use crate::nbk::{extract_pdoc_id_from_name, read_nbk_notebook};

struct ComGuard;
impl ComGuard {
    fn init() -> Self {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        Self
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

#[derive(Debug, Clone)]
struct WpdChildEntry {
    object_id: String,
    name: String,
    is_folder: bool,
    size_bytes: u64,
    modified_unix_secs: u64,
}

fn pwstr_to_string_and_free(pw: PWSTR) -> String {
    if pw.is_null() {
        return String::new();
    }
    let s = unsafe { pw.to_string().unwrap_or_default() };
    unsafe {
        CoTaskMemFree(Some(pw.0 as *const _));
    }
    s
}

fn create_client_info() -> Result<IPortableDeviceValues, String> {
    unsafe {
        let vals: IPortableDeviceValues =
            CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("CoCreateInstance PortableDeviceValues: {e}"))?;
        let app_name = HSTRING::from("Kindle Scribe NBK Exporter");
        let _ = vals.SetStringValue(&WPD_CLIENT_NAME, &app_name);
        let _ = vals.SetUnsignedIntegerValue(&WPD_CLIENT_MAJOR_VERSION, 1);
        let _ = vals.SetUnsignedIntegerValue(&WPD_CLIENT_MINOR_VERSION, 0);
        let _ = vals.SetUnsignedIntegerValue(&WPD_CLIENT_REVISION, 0);
        Ok(vals)
    }
}

fn enumerate_wpd_device_ids(mgr: &IPortableDeviceManager) -> Vec<String> {
    unsafe {
        let _ = mgr.RefreshDeviceList();
        let mut count: u32 = 0;
        if mgr.GetDevices(std::ptr::null_mut(), &mut count).is_err() || count == 0 {
            return Vec::new();
        }
        let mut ptrs = vec![PWSTR::null(); count as usize];
        if mgr.GetDevices(ptrs.as_mut_ptr(), &mut count).is_err() {
            return Vec::new();
        }
        ptrs.truncate(count as usize);
        ptrs.into_iter()
            .map(pwstr_to_string_and_free)
            .filter(|s| !s.is_empty())
            .collect()
    }
}

fn get_device_friendly_name(mgr: &IPortableDeviceManager, device_id: &str) -> String {
    unsafe {
        let h_id = HSTRING::from(device_id);
        let mut len: u32 = 0;
        if mgr
            .GetDeviceFriendlyName(&h_id, PWSTR::null(), &mut len)
            .is_err()
            || len == 0
        {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize];
        if mgr
            .GetDeviceFriendlyName(&h_id, PWSTR(buf.as_mut_ptr()), &mut len)
            .is_err()
        {
            return String::new();
        }
        let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..nul])
    }
}

fn get_device_manufacturer(mgr: &IPortableDeviceManager, device_id: &str) -> String {
    unsafe {
        let h_id = HSTRING::from(device_id);
        let mut len: u32 = 0;
        if mgr
            .GetDeviceManufacturer(&h_id, PWSTR::null(), &mut len)
            .is_err()
            || len == 0
        {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize];
        if mgr
            .GetDeviceManufacturer(&h_id, PWSTR(buf.as_mut_ptr()), &mut len)
            .is_err()
        {
            return String::new();
        }
        let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..nul])
    }
}

fn open_wpd_device(device_id: &str) -> Result<(IPortableDevice, IPortableDeviceContent), String> {
    unsafe {
        let device: IPortableDevice =
            CoCreateInstance(&PortableDeviceFTM, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("CoCreateInstance PortableDeviceFTM: {e}"))?;
        let client_info = create_client_info()?;
        let h_id = HSTRING::from(device_id);
        device
            .Open(&h_id, &client_info)
            .map_err(|e| format!("WPD Open failed for '{device_id}': {e}"))?;
        let content = device
            .Content()
            .map_err(|e| format!("WPD Content failed: {e}"))?;
        Ok((device, content))
    }
}

fn build_entry_keys() -> Result<IPortableDeviceKeyCollection, String> {
    unsafe {
        let keys: IPortableDeviceKeyCollection =
            CoCreateInstance(&PortableDeviceKeyCollection, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("PortableDeviceKeyCollection: {e}"))?;
        let _ = keys.Add(&WPD_OBJECT_NAME);
        let _ = keys.Add(&WPD_OBJECT_ORIGINAL_FILE_NAME);
        let _ = keys.Add(&WPD_OBJECT_CONTENT_TYPE);
        let _ = keys.Add(&WPD_OBJECT_SIZE);
        let _ = keys.Add(&WPD_OBJECT_DATE_MODIFIED);
        Ok(keys)
    }
}

fn read_prop_string(vals: &IPortableDeviceValues, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let s = vals.GetStringValue(key).ok()?;
        let out = pwstr_to_string_and_free(s);
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }
}

fn read_prop_u64(vals: &IPortableDeviceValues, key: &PROPERTYKEY) -> u64 {
    unsafe { vals.GetUnsignedLargeIntegerValue(key).unwrap_or(0) }
}

fn read_prop_guid(vals: &IPortableDeviceValues, key: &PROPERTYKEY) -> Option<GUID> {
    unsafe { vals.GetGuidValue(key).ok() }
}

fn read_prop_modified_unix_secs(vals: &IPortableDeviceValues) -> u64 {
    unsafe {
        let Ok(mut pv) = vals.GetValue(&WPD_OBJECT_DATE_MODIFIED) else {
            return 0;
        };
        let vt = pv.Anonymous.Anonymous.vt;
        let secs = if vt == VT_DATE {
            let ole_days = pv.Anonymous.Anonymous.Anonymous.date;
            if ole_days > 25569.0 && ole_days.is_finite() {
                ((ole_days - 25569.0) * 86_400.0).round() as u64
            } else {
                0
            }
        } else if vt == VT_FILETIME {
            let ft = pv.Anonymous.Anonymous.Anonymous.filetime;
            let raw = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
            (raw / 10_000_000).saturating_sub(11_644_473_600)
        } else if vt == VT_UI8 {
            let raw = pv.Anonymous.Anonymous.Anonymous.uhVal;
            if raw > 116_444_736_000_000_000 {
                (raw / 10_000_000).saturating_sub(11_644_473_600)
            } else {
                raw
            }
        } else if vt == VT_UI4 {
            pv.Anonymous.Anonymous.Anonymous.ulVal as u64
        } else if vt == VT_BSTR {
            let bstr = &pv.Anonymous.Anonymous.Anonymous.bstrVal;
            parse_wpd_date_string(&bstr.to_string()).unwrap_or(0)
        } else if vt == VT_LPWSTR {
            let p = pv.Anonymous.Anonymous.Anonymous.pwszVal;
            if p.is_null() {
                0
            } else {
                parse_wpd_date_string(&p.to_string().unwrap_or_default()).unwrap_or(0)
            }
        } else {
            0
        };
        let _ = PropVariantClear(&mut pv as *mut PROPVARIANT);
        secs
    }
}

fn parse_wpd_date_string(s: &str) -> Option<u64> {
    // Handles WPD string dates like "2026/12/09:18:45:12.000" or "2026-12-09T18:45:12"
    let digits: Vec<u32> = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|tok| !tok.is_empty())
        .filter_map(|tok| tok.parse::<u32>().ok())
        .collect();
    if digits.len() < 3 {
        return None;
    }
    let year = digits[0] as i64;
    let month = digits[1];
    let day = digits[2];
    if !(1970..=2100).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let hour = *digits.get(3).unwrap_or(&0) as i64;
    let min = *digits.get(4).unwrap_or(&0) as i64;
    let sec = *digits.get(5).unwrap_or(&0) as i64;
    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + hour * 3600 + min * 60 + sec).max(0) as u64)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let d = d as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn list_wpd_children(
    content: &IPortableDeviceContent,
    props: &IPortableDeviceProperties,
    keys: &IPortableDeviceKeyCollection,
    parent_id: &str,
) -> Vec<WpdChildEntry> {
    let mut out = Vec::new();
    unsafe {
        let h_parent = HSTRING::from(parent_id);
        let Ok(enumerator): Result<IEnumPortableDeviceObjectIDs, _> =
            content.EnumObjects(0, &h_parent, None)
        else {
            return out;
        };

        let mut batch = [PWSTR::null(); 32];
        loop {
            let mut fetched: u32 = 0;
            let hr = enumerator.Next(&mut batch, &mut fetched);
            if fetched == 0 {
                break;
            }
            for slot in batch.iter_mut().take(fetched as usize) {
                let obj_id = pwstr_to_string_and_free(std::mem::replace(slot, PWSTR::null()));
                if obj_id.is_empty() {
                    continue;
                }
                let h_obj = HSTRING::from(obj_id.as_str());
                let Ok(vals) = props.GetValues(&h_obj, keys) else {
                    continue;
                };
                let name = read_prop_string(&vals, &WPD_OBJECT_ORIGINAL_FILE_NAME)
                    .or_else(|| read_prop_string(&vals, &WPD_OBJECT_NAME))
                    .unwrap_or_else(|| obj_id.clone());
                let ctype = read_prop_guid(&vals, &WPD_OBJECT_CONTENT_TYPE);
                let is_folder = ctype == Some(WPD_CONTENT_TYPE_FOLDER)
                    || ctype == Some(WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT);
                let size_bytes = read_prop_u64(&vals, &WPD_OBJECT_SIZE);
                let modified_unix_secs = read_prop_modified_unix_secs(&vals);
                out.push(WpdChildEntry {
                    object_id: obj_id,
                    name,
                    is_folder,
                    size_bytes,
                    modified_unix_secs,
                });
            }
            if hr != S_OK {
                break;
            }
        }
    }
    out
}

fn find_wpd_notebooks_and_docs(
    content: &IPortableDeviceContent,
    props: &IPortableDeviceProperties,
    keys: &IPortableDeviceKeyCollection,
) -> Option<(WpdChildEntry, Option<WpdChildEntry>)> {
    let device_root = unsafe { WPD_DEVICE_OBJECT_ID.to_string().unwrap_or_else(|_| "DEVICE".into()) };
    let storages = list_wpd_children(content, props, keys, &device_root);

    // Prefer "Internal Storage", otherwise inspect all top-level functional storages
    let mut ordered_storages = storages.clone();
    ordered_storages.sort_by_key(|s| {
        if s.name.eq_ignore_ascii_case("Internal Storage") {
            0
        } else {
            1
        }
    });

    for storage in ordered_storages {
        let top_entries = list_wpd_children(content, props, keys, &storage.object_id);
        let nb_opt = top_entries
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(".notebooks"))
            .cloned()
            .or_else(|| {
                top_entries
                    .iter()
                    .find(|e| e.name.eq_ignore_ascii_case("system"))
                    .and_then(|sys| {
                        list_wpd_children(content, props, keys, &sys.object_id)
                            .into_iter()
                            .find(|e| e.name.eq_ignore_ascii_case(".notebooks"))
                    })
            });

        if let Some(nb_dir) = nb_opt {
            let docs_dir = top_entries
                .into_iter()
                .find(|e| e.name.eq_ignore_ascii_case("documents"));
            return Some((nb_dir, docs_dir));
        }
    }
    None
}

pub fn discover_stubs_windows_mtp(raw_uri: &str) -> FastDiscoveryOutcome {
    // 1. Check mapped drive letters (e.g. D:\.notebooks, E:\Internal Storage\.notebooks)
    for letter in b'D'..=b'Z' {
        let drive_root = PathBuf::from(format!("{}:\\", letter as char));
        if drive_root.join(".notebooks").is_dir()
            || drive_root.join("Internal Storage").join(".notebooks").is_dir()
        {
            let res = discover_stubs_from_local_path(&drive_root, None, true);
            if !res.stubs.is_empty() {
                return res;
            }
        }
    }

    // 2. Native Windows Portable Devices (WPD) COM enumeration
    let _com = ComGuard::init();
    let mut errors = Vec::new();

    let mgr: IPortableDeviceManager = match unsafe {
        CoCreateInstance(&PortableDeviceManager, None, CLSCTX_INPROC_SERVER)
    } {
        Ok(m) => m,
        Err(e) => {
            return FastDiscoveryOutcome {
                stubs: Vec::new(),
                active_source_label: raw_uri.to_string(),
                status_message: format!("Windows WPD unavailable: {e}"),
                connected_via_mtp: false,
                documents_context: None,
                errors: vec![format!("PortableDeviceManager: {e}")],
            };
        }
    };

    let mut device_ids = enumerate_wpd_device_ids(&mgr);
    if device_ids.is_empty() {
        return FastDiscoveryOutcome {
            stubs: Vec::new(),
            active_source_label: raw_uri.to_string(),
            status_message: "Scribe is not connected (no Windows MTP device found)".to_string(),
            connected_via_mtp: false,
            documents_context: None,
            errors,
        };
    }

    // Sort Kindle/Scribe devices first
    device_ids.sort_by_key(|id| {
        let fname = get_device_friendly_name(&mgr, id).to_ascii_lowercase();
        let mfg = get_device_manufacturer(&mgr, id).to_ascii_lowercase();
        if fname.contains("kindle")
            || fname.contains("scribe")
            || mfg.contains("amazon")
            || mfg.contains("lab126")
        {
            0
        } else {
            1
        }
    });

    let cache_root = std::env::temp_dir().join("kindle_scribe_wpd_cache");
    let _ = fs::create_dir_all(&cache_root);

    for device_id in device_ids {
        let friendly = get_device_friendly_name(&mgr, &device_id);
        let (_dev, content) = match open_wpd_device(&device_id) {
            Ok(pair) => pair,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        let Ok(props) = (unsafe { content.Properties() }) else {
            continue;
        };
        let Ok(keys) = build_entry_keys() else {
            continue;
        };

        let Some((nb_folder, docs_folder_opt)) =
            find_wpd_notebooks_and_docs(&content, &props, &keys)
        else {
            continue;
        };

        let entries = list_wpd_children(&content, &props, &keys, &nb_folder.object_id);
        let mut stubs = Vec::new();
        for entry in entries {
            let local_slot = cache_root.join(sanitize_filename(&entry.name));
            let is_single = !entry.is_folder
                && (entry.name.to_ascii_lowercase().ends_with(".nbk")
                    || entry.name.eq_ignore_ascii_case("nbk"));

            let (obj_id, journal_id, wal_id, mtime, size, remote_uri) = if is_single {
                (
                    entry.object_id.clone(),
                    None,
                    None,
                    entry.modified_unix_secs,
                    entry.size_bytes,
                    format!("mtp-wpd://{}/{}", entry.object_id, entry.name),
                )
            } else if entry.is_folder {
                let sub = list_wpd_children(&content, &props, &keys, &entry.object_id);
                let Some(nbk_child) = sub
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case("nbk"))
                    .or_else(|| {
                        sub.iter()
                            .find(|c| c.name.to_ascii_lowercase().ends_with(".nbk"))
                    })
                else {
                    continue;
                };
                let journal_child = sub
                    .iter()
                    .find(|c| {
                        c.name
                            .eq_ignore_ascii_case(&format!("{}-journal", nbk_child.name))
                    })
                    .map(|c| c.object_id.clone());
                let wal_child = sub
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&format!("{}-wal", nbk_child.name)))
                    .map(|c| c.object_id.clone());
                let best_mtime = entry.modified_unix_secs.max(nbk_child.modified_unix_secs);
                (
                    nbk_child.object_id.clone(),
                    journal_child,
                    wal_child,
                    best_mtime,
                    nbk_child.size_bytes,
                    format!("mtp-wpd://{}/{}", entry.object_id, nbk_child.name),
                )
            } else {
                continue;
            };

            stubs.push(make_remote_stub_public(
                &entry.name,
                &remote_uri,
                mtime,
                size,
                StubLoadTarget::WindowsWpd {
                    device_id: device_id.clone(),
                    folder_object_id: entry.object_id.clone(),
                    nbk_object_id: obj_id,
                    journal_object_id: journal_id,
                    wal_object_id: wal_id,
                    local_slot,
                    is_single_file: is_single,
                    single_file_name: is_single.then_some(entry.name.clone()),
                },
            ));
        }

        stubs.sort_by(|a, b| {
            b.modified_unix_secs
                .cmp(&a.modified_unix_secs)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        });

        let label = if friendly.is_empty() {
            "Windows MTP (Kindle Scribe)".to_string()
        } else {
            format!("Windows MTP ({friendly})")
        };
        let count = stubs.len();
        return FastDiscoveryOutcome {
            stubs,
            active_source_label: label.clone(),
            status_message: format!("Connected via {label} — {count} notebook(s) indexed"),
            connected_via_mtp: true,
            documents_context: docs_folder_opt.map(|d| DocumentsLinkContext::WindowsWpd {
                device_id: device_id.clone(),
                documents_object_id: d.object_id,
                cache_root,
            }),
            errors,
        };
    }

    FastDiscoveryOutcome {
        stubs: Vec::new(),
        active_source_label: raw_uri.to_string(),
        status_message: "Scribe is not connected (Kindle .notebooks not found on Windows MTP)"
            .to_string(),
        connected_via_mtp: false,
        documents_context: None,
        errors,
    }
}

pub fn wpd_copy_object_to_file(
    device_id: &str,
    object_id: &str,
    dest_file: &Path,
) -> Result<(), String> {
    let _com = ComGuard::init();
    let (_dev, content) = open_wpd_device(device_id)?;
    unsafe {
        let resources: IPortableDeviceResources = content
            .Transfer()
            .map_err(|e| format!("WPD Transfer interface failed: {e}"))?;
        let h_obj = HSTRING::from(object_id);
        let mut optimal_buf: u32 = 0;
        let mut stream_opt: Option<IStream> = None;
        resources
            .GetStream(
                &h_obj,
                &WPD_RESOURCE_DEFAULT,
                STGM_READ.0,
                &mut optimal_buf,
                &mut stream_opt,
            )
            .map_err(|e| format!("WPD GetStream failed for '{object_id}': {e}"))?;
        let stream = stream_opt.ok_or_else(|| "WPD GetStream returned null IStream".to_string())?;

        if let Some(parent) = dest_file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let chunk_size = optimal_buf.clamp(65_536, 1_048_576) as usize;
        let mut buf = vec![0u8; chunk_size];
        let mut bytes = Vec::new();
        loop {
            let mut read_len: u32 = 0;
            let hr = stream.Read(
                buf.as_mut_ptr() as *mut _,
                chunk_size as u32,
                Some(&mut read_len),
            );
            if read_len > 0 {
                bytes.extend_from_slice(&buf[..read_len as usize]);
            }
            if hr.is_err() || read_len == 0 {
                break;
            }
        }
        fs::write(dest_file, bytes)
            .map_err(|e| format!("Failed writing WPD stream '{}': {e}", dest_file.display()))
    }
}

pub fn load_windows_wpd_stub(
    stub: &DiscoveredStub,
    device_id: &str,
    nbk_object_id: &str,
    journal_object_id: Option<&str>,
    wal_object_id: Option<&str>,
    local_slot: &Path,
    is_single_file: bool,
    single_file_name: Option<&str>,
) -> Result<NotebookDocument, String> {
    let _ = fs::create_dir_all(local_slot);
    let target_name = if is_single_file {
        single_file_name.unwrap_or("nbk")
    } else {
        "nbk"
    };
    let local_nbk = local_slot.join(target_name);
    wpd_copy_object_to_file(device_id, nbk_object_id, &local_nbk)?;

    if let Some(jid) = journal_object_id {
        let _ = wpd_copy_object_to_file(
            device_id,
            jid,
            &local_slot.join(format!("{target_name}-journal")),
        );
    }
    if let Some(wid) = wal_object_id {
        let _ = wpd_copy_object_to_file(
            device_id,
            wid,
            &local_slot.join(format!("{target_name}-wal")),
        );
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

pub fn build_pdf_index_windows_wpd(
    device_id: &str,
    documents_object_id: &str,
    cache_root: &Path,
    needed_ids: &HashSet<String>,
) -> PdfAttachmentIndex {
    let mut index = PdfAttachmentIndex::default();
    if needed_ids.is_empty() {
        return index;
    }

    let _com = ComGuard::init();
    let Ok((_dev, content)) = open_wpd_device(device_id) else {
        return index;
    };
    let Ok(props) = (unsafe { content.Properties() }) else {
        return index;
    };
    let Ok(keys) = build_entry_keys() else {
        return index;
    };

    // BFS up to depth 5 inside `documents_object_id` so subfolders like `documents/Books/doc.pdf` work
    let mut pdf_by_parent_and_stem: HashMap<(String, String), (String, String)> = HashMap::new();
    let mut pdf_by_stem: HashMap<String, (String, String)> = HashMap::new();
    let mut pdoc_folders: Vec<(String, String, Vec<String>, Option<(String, String)>)> = Vec::new();
    let mut queue: Vec<(String, String, String, usize)> = vec![(
        String::new(),
        documents_object_id.to_string(),
        "documents".to_string(),
        0,
    )];

    while let Some((parent_id, dir_id, dir_name, depth)) = queue.pop() {
        if depth > 5 {
            continue;
        }
        let entries = list_wpd_children(&content, &props, &keys, &dir_id);
        let mut found_pids = Vec::new();
        let mut folder_pdf: Option<(String, String)> = None;

        for e in entries {
            if let Some(pid) = extract_pdoc_id_from_name(&e.name) {
                let pid_l = pid.to_ascii_lowercase();
                if needed_ids.contains(&pid_l) {
                    found_pids.push(pid_l);
                }
            }
            if !e.is_folder && e.name.to_ascii_lowercase().ends_with(".pdf") {
                let stem = strip_kindle_doc_folder_suffix(&e.name).to_ascii_lowercase();
                pdf_by_parent_and_stem.insert(
                    (dir_id.clone(), stem.clone()),
                    (e.name.clone(), e.object_id.clone()),
                );
                pdf_by_stem
                    .entry(stem)
                    .or_insert_with(|| (e.name.clone(), e.object_id.clone()));
                if folder_pdf.is_none() {
                    folder_pdf = Some((e.name, e.object_id));
                }
            } else if e.is_folder && depth < 5 {
                queue.push((dir_id.clone(), e.object_id, e.name, depth + 1));
            }
        }

        if !found_pids.is_empty() {
            pdoc_folders.push((parent_id, dir_name, found_pids, folder_pdf));
        }
    }

    let pdf_cache_dir = cache_root.join("documents");
    let _ = fs::create_dir_all(&pdf_cache_dir);

    for (parent_id, folder_name, found_pids, folder_pdf) in pdoc_folders {
        let clean_stem = strip_kindle_doc_folder_suffix(&folder_name).to_ascii_lowercase();
        let target_pdf = folder_pdf
            .or_else(|| {
                pdf_by_parent_and_stem
                    .get(&(parent_id, clean_stem.clone()))
                    .cloned()
            })
            .or_else(|| pdf_by_stem.get(&clean_stem).cloned());
        if let Some((pdf_name, pdf_obj_id)) = target_pdf {
            let local_pdf = pdf_cache_dir.join(sanitize_filename(&pdf_name));
            for pid_l in found_pids {
                index.by_pdoc_id.insert(
                    pid_l,
                    PdfMatchEntry {
                        local_pdf: local_pdf.is_file().then_some(local_pdf.clone()),
                        pdf_name: pdf_name.clone(),
                        remote_uri: Some(format!("mtp-wpd://{pdf_obj_id}/{pdf_name}")),
                        fetch: RemotePdfFetch::WindowsWpd {
                            device_id: device_id.to_string(),
                            object_id: pdf_obj_id.clone(),
                            cache_path: local_pdf.clone(),
                        },
                    },
                );
            }
        }
    }

    index
}

pub fn delete_windows_wpd_uri(source_display_path: &str) -> Result<(), String> {
    let rest = source_display_path
        .strip_prefix("mtp-wpd://")
        .ok_or_else(|| format!("Not a Windows WPD URI: {source_display_path}"))?;
    let object_id = rest
        .split('/')
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Invalid WPD URI: {source_display_path}"))?;

    let _com = ComGuard::init();
    let mgr: IPortableDeviceManager = unsafe {
        CoCreateInstance(&PortableDeviceManager, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("PortableDeviceManager: {e}"))?
    };

    for device_id in enumerate_wpd_device_ids(&mgr) {
        let Ok((_dev, content)) = open_wpd_device(&device_id) else {
            continue;
        };
        unsafe {
            let Ok(coll): Result<IPortableDevicePropVariantCollection, _> = CoCreateInstance(
                &PortableDevicePropVariantCollection,
                None,
                CLSCTX_INPROC_SERVER,
            ) else {
                continue;
            };
            let mut pv = PROPVARIANT::default();
            (*pv.Anonymous.Anonymous).vt = VT_LPWSTR;
            let wide: Vec<u16> = object_id.encode_utf16().chain(std::iter::once(0)).collect();
            (*pv.Anonymous.Anonymous).Anonymous.pwszVal = PWSTR(wide.as_ptr() as *mut u16);
            let _ = coll.Add(&pv);
            if content
                .Delete(
                    PORTABLE_DEVICE_DELETE_WITH_RECURSION.0 as u32,
                    &coll,
                    std::ptr::null_mut(),
                )
                .is_ok()
            {
                return Ok(());
            }
        }
    }

    Err(format!(
        "Could not delete Windows MTP object '{object_id}' (device disconnected or read-only)."
    ))
}
