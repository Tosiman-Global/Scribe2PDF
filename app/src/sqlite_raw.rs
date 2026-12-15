use std::collections::HashSet;

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const ION_BVM: &[u8; 4] = &[0xE0, 0x01, 0x00, 0xEA];

#[derive(Debug, Clone)]
pub enum SqliteCellValue {
    Null,
    Integer(i64),
    Float(f64),
    Blob(Vec<u8>),
    Text(String),
}

impl SqliteCellValue {
    pub fn as_text_or_id(&self) -> String {
        match self {
            SqliteCellValue::Text(s) => s.clone(),
            SqliteCellValue::Integer(i) => format!("${i}"),
            SqliteCellValue::Blob(b) => String::from_utf8_lossy(b).into_owned(),
            SqliteCellValue::Float(f) => format!("{f}"),
            SqliteCellValue::Null => String::new(),
        }
    }

    pub fn as_plain_string(&self) -> Option<String> {
        match self {
            SqliteCellValue::Text(s) => Some(s.clone()),
            SqliteCellValue::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            SqliteCellValue::Integer(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<Vec<u8>> {
        match self {
            SqliteCellValue::Blob(b) => Some(b.clone()),
            SqliteCellValue::Text(s) => Some(s.as_bytes().to_vec()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RawTableSchema {
    pub obj_type: String,
    pub name: String,
    pub tbl_name: String,
    pub rootpage: u32,
    pub sql: String,
}

#[derive(Debug, Clone)]
pub struct RawSqliteRow {
    pub rowid: Option<i64>,
    pub values: Vec<SqliteCellValue>,
}

#[derive(Debug, Clone)]
pub struct RawSqliteExtraction {
    pub page_size: usize,
    pub reserved_bytes: usize,
    pub page_count: usize,
    pub schemas: Vec<RawTableSchema>,
    pub fragments: Vec<(String, String, Vec<u8>)>,
    pub extra_blobs: Vec<(String, String, Vec<u8>)>,
}

/// Pure-Rust SQLite 3 B-tree reader that bypasses SQLite's C schema compiler (`sqlite3InitOne`),
/// allowing recovery of `fragments` and other tables even when `sqlite_master` reports
/// `malformed database schema (?)`.
pub fn read_sqlite_btree_raw(data: &[u8]) -> Result<RawSqliteExtraction, String> {
    if data.len() < 100 || &data[0..16] != SQLITE_MAGIC {
        return Err("Not a SQLite 3 database header".to_string());
    }

    let raw_ps = u16::from_be_bytes([data[16], data[17]]) as usize;
    let page_size = if raw_ps == 1 { 65536 } else { raw_ps };
    if page_size < 512 || !page_size.is_power_of_two() || data.len() < page_size {
        return Err(format!("Invalid SQLite page size: {page_size}"));
    }

    let reserved_bytes = data[20] as usize;
    if reserved_bytes >= page_size.saturating_sub(48) {
        return Err(format!("Invalid SQLite reserved bytes: {reserved_bytes}"));
    }
    let usable_size = page_size - reserved_bytes;
    let page_count = data.len() / page_size;

    // Walk Page 1 (`sqlite_master`)
    let mut schemas = Vec::new();
    let master_rows = walk_btree_rows(data, page_size, usable_size, 1);
    for row in master_rows {
        if row.values.len() >= 4 {
            let obj_type = row.values[0].as_plain_string().unwrap_or_default();
            let name = row.values[1].as_plain_string().unwrap_or_default();
            let tbl_name = row.values[2].as_plain_string().unwrap_or_default();
            let rootpage = row.values[3].as_i64().unwrap_or(0).max(0) as u32;
            let sql = row
                .values
                .get(4)
                .and_then(|v| v.as_plain_string())
                .unwrap_or_default();
            if !obj_type.is_empty() || rootpage > 0 {
                schemas.push(RawTableSchema {
                    obj_type,
                    name,
                    tbl_name,
                    rootpage,
                    sql,
                });
            }
        }
    }

    let mut fragments = Vec::new();
    let mut extra_blobs = Vec::new();
    let mut visited_root_pages = HashSet::new();

    for sch in &schemas {
        if !sch.obj_type.eq_ignore_ascii_case("table") || sch.rootpage == 0 {
            continue;
        }
        if !visited_root_pages.insert(sch.rootpage) {
            continue;
        }
        let rows = walk_btree_rows(data, page_size, usable_size, sch.rootpage);
        let is_fragments = sch.tbl_name.eq_ignore_ascii_case("fragments")
            || sch.name.eq_ignore_ascii_case("fragments");
        let is_local_delta = sch.tbl_name.eq_ignore_ascii_case("local_delta_fragments")
            || sch.name.eq_ignore_ascii_case("local_delta_fragments");

        if is_fragments {
            for row in rows {
                if row.values.len() >= 3 {
                    let id = row.values[0].as_text_or_id();
                    let ftype = row.values[1].as_text_or_id();
                    if let Some(payload) = row.values[2].as_bytes() {
                        if !payload.is_empty() {
                            fragments.push((id, ftype, payload));
                        }
                    }
                } else if row.values.len() == 2 {
                    let id = row.values[0].as_text_or_id();
                    if let Some(payload) = row.values[1].as_bytes() {
                        if !payload.is_empty() {
                            fragments.push((id, "raw_fragment".to_string(), payload));
                        }
                    }
                }
            }
        } else if is_local_delta {
            // Merge/overwrite matching (id, ftype) entries just like `merge_local_delta_fragments`
            for row in rows {
                if row.values.len() >= 3 {
                    let id = row.values[0].as_text_or_id();
                    let ftype = row.values[1].as_text_or_id();
                    if let Some(payload) = row.values[2].as_bytes() {
                        if !payload.is_empty() {
                            if let Some(existing) =
                                fragments.iter_mut().find(|(eid, et, _)| *eid == id && *et == ftype)
                            {
                                existing.2 = payload;
                            } else {
                                fragments.push((id, ftype, payload));
                            }
                        }
                    }
                }
            }
        } else if !sch.tbl_name.eq_ignore_ascii_case("capabilities")
            && !sch.tbl_name.eq_ignore_ascii_case("gc_reachability")
            && !sch.tbl_name.eq_ignore_ascii_case("fragment_properties")
            && !sch.tbl_name.eq_ignore_ascii_case("local_action_fragments")
            && !sch.tbl_name.eq_ignore_ascii_case("kfxid_translation")
            && !sch.tbl_name.starts_with("sqlite_")
        {
            for (idx, row) in rows.into_iter().enumerate() {
                let mut label = format!("{}:{}", sch.tbl_name, idx + 1);
                for (c, val) in row.values.iter().enumerate() {
                    if c == 0 {
                        if let Some(s) = val.as_plain_string() {
                            if !s.is_empty() && s.len() < 120 {
                                label = s;
                                continue;
                            }
                        }
                    }
                    if let Some(bytes) = val.as_bytes() {
                        if !bytes.is_empty() {
                            extra_blobs.push((
                                label.clone(),
                                format!("table:{}", sch.tbl_name),
                                bytes,
                            ));
                        }
                    }
                }
            }
        }
    }

    // If `sqlite_master` on Page 1 didn't yield `fragments` (e.g., corrupted Page 1),
    // scan all leaf table/index pages (2..=page_count) for 3-column KDF fragment records.
    if fragments.is_empty() && page_count >= 2 {
        for pno in 2..=page_count {
            if let Some(pbytes) = page_slice(data, page_size, pno as u32) {
                let ptype = pbytes[0];
                if ptype == 0x0D || ptype == 0x0A {
                    let rows = parse_leaf_page(data, page_size, usable_size, pno as u32);
                    for row in rows {
                        if row.values.len() >= 3 {
                            let id = row.values[0].as_text_or_id();
                            let ftype = row.values[1].as_text_or_id();
                            if let Some(payload) = row.values[2].as_bytes() {
                                if !payload.is_empty()
                                    && (!id.is_empty() || payload.starts_with(ION_BVM))
                                {
                                    fragments.push((id, ftype, payload));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(RawSqliteExtraction {
        page_size,
        reserved_bytes,
        page_count,
        schemas,
        fragments,
        extra_blobs,
    })
}

/// Scans an arbitrary byte buffer for embedded Amazon Ion 1.0 streams (`$ion_1_0` BVM `E0 01 00 EA`).
/// Returns `(offset, stream_slice_bytes)` pairs.
pub fn scan_embedded_ion_streams(data: &[u8]) -> Vec<(usize, Vec<u8>)> {
    let mut offsets = Vec::new();
    let mut i = 0usize;
    while i + 4 <= data.len() {
        if &data[i..i + 4] == ION_BVM {
            offsets.push(i);
            i += 4;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(offsets.len());
    for (idx, &start) in offsets.iter().enumerate() {
        let next_start = offsets.get(idx + 1).copied().unwrap_or(data.len());
        let max_end = next_start.min(start.saturating_add(512 * 1024));
        out.push((start, data[start..max_end].to_vec()));
    }
    out
}

pub fn describe_sqlite_page1(data: &[u8]) -> String {
    if data.len() < 100 {
        return format!("file_len={} bytes", data.len());
    }
    let raw_ps = u16::from_be_bytes([data[16], data[17]]) as usize;
    let ps = if raw_ps == 1 { 65536 } else { raw_ps };
    let write_ver = data[18];
    let read_ver = data[19];
    let reserved = data[20];
    let p1_btree_type = data[100];
    let cell_count = u16::from_be_bytes([data[103], data[104]]);
    format!(
        "len={} page_size={} ver={}/{} reserved={} p1_btree=0x{:02X} p1_cells={}",
        data.len(),
        ps,
        write_ver,
        read_ver,
        reserved,
        p1_btree_type,
        cell_count
    )
}

fn page_slice(data: &[u8], page_size: usize, page_no: u32) -> Option<&[u8]> {
    if page_no == 0 {
        return None;
    }
    let start = (page_no as usize - 1).checked_mul(page_size)?;
    let end = start.checked_add(page_size)?;
    data.get(start..end)
}

fn walk_btree_rows(
    data: &[u8],
    page_size: usize,
    usable_size: usize,
    root_page: u32,
) -> Vec<RawSqliteRow> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![root_page];

    while let Some(pno) = stack.pop() {
        if pno == 0 || !visited.insert(pno) || visited.len() > 20_000 {
            continue;
        }
        let Some(pbytes) = page_slice(data, page_size, pno) else {
            continue;
        };
        let hdr_off = if pno == 1 { 100 } else { 0 };
        if hdr_off + 8 > pbytes.len() {
            continue;
        }
        let ptype = pbytes[hdr_off];
        match ptype {
            0x0D | 0x0A => {
                out.extend(parse_leaf_page(data, page_size, usable_size, pno));
            }
            0x05 | 0x02 => {
                if hdr_off + 12 > pbytes.len() {
                    continue;
                }
                let cell_count =
                    u16::from_be_bytes([pbytes[hdr_off + 3], pbytes[hdr_off + 4]]) as usize;
                let right_child = u32::from_be_bytes([
                    pbytes[hdr_off + 8],
                    pbytes[hdr_off + 9],
                    pbytes[hdr_off + 10],
                    pbytes[hdr_off + 11],
                ]);
                let ptr_base = hdr_off + 12;
                let mut children = Vec::with_capacity(cell_count + 1);
                for i in 0..cell_count {
                    let off = ptr_base + i * 2;
                    if off + 2 > pbytes.len() {
                        break;
                    }
                    let cell_off = u16::from_be_bytes([pbytes[off], pbytes[off + 1]]) as usize;
                    if cell_off + 4 <= pbytes.len() {
                        let left_child = u32::from_be_bytes([
                            pbytes[cell_off],
                            pbytes[cell_off + 1],
                            pbytes[cell_off + 2],
                            pbytes[cell_off + 3],
                        ]);
                        children.push(left_child);
                    }
                }
                children.push(right_child);
                // Push in reverse order so leftmost child is popped first
                for ch in children.into_iter().rev() {
                    stack.push(ch);
                }
            }
            _ => {}
        }
    }

    out
}

fn parse_leaf_page(
    data: &[u8],
    page_size: usize,
    usable_size: usize,
    page_no: u32,
) -> Vec<RawSqliteRow> {
    let mut rows = Vec::new();
    let Some(pbytes) = page_slice(data, page_size, page_no) else {
        return rows;
    };
    let hdr_off = if page_no == 1 { 100 } else { 0 };
    if hdr_off + 8 > pbytes.len() {
        return rows;
    }
    let ptype = pbytes[hdr_off];
    if ptype != 0x0D && ptype != 0x0A {
        return rows;
    }
    let is_table_leaf = ptype == 0x0D;
    let cell_count = u16::from_be_bytes([pbytes[hdr_off + 3], pbytes[hdr_off + 4]]) as usize;
    let ptr_base = hdr_off + 8;

    for i in 0..cell_count {
        let ptr_off = ptr_base + i * 2;
        if ptr_off + 2 > pbytes.len() {
            break;
        }
        let cell_off = u16::from_be_bytes([pbytes[ptr_off], pbytes[ptr_off + 1]]) as usize;
        if cell_off >= pbytes.len() {
            continue;
        }

        let mut pos = cell_off;
        let Some(payload_len_u64) = read_sqlite_varint(pbytes, &mut pos) else {
            continue;
        };
        let payload_len = payload_len_u64 as usize;
        let rowid = if is_table_leaf {
            read_sqlite_varint(pbytes, &mut pos).map(|v| v as i64)
        } else {
            None
        };

        let max_local = if is_table_leaf {
            usable_size.saturating_sub(35)
        } else {
            ((usable_size.saturating_sub(12)) * 64 / 255).saturating_sub(23)
        };
        let min_local = ((usable_size.saturating_sub(12)) * 32 / 255).saturating_sub(23);

        let local_len = if payload_len <= max_local {
            payload_len
        } else {
            let denom = usable_size.saturating_sub(4).max(1);
            let surplus = min_local + ((payload_len - min_local) % denom);
            if surplus <= max_local {
                surplus
            } else {
                min_local
            }
        };

        if pos + local_len > pbytes.len() || payload_len > 64 * 1024 * 1024 {
            continue;
        }

        let mut full_payload = Vec::with_capacity(payload_len);
        full_payload.extend_from_slice(&pbytes[pos..pos + local_len]);

        if local_len < payload_len {
            if pos + local_len + 4 > pbytes.len() {
                continue;
            }
            let mut next_ovf = u32::from_be_bytes([
                pbytes[pos + local_len],
                pbytes[pos + local_len + 1],
                pbytes[pos + local_len + 2],
                pbytes[pos + local_len + 3],
            ]);
            let mut ovf_visited = HashSet::new();
            while full_payload.len() < payload_len && next_ovf != 0 {
                if !ovf_visited.insert(next_ovf) || ovf_visited.len() > 20_000 {
                    break;
                }
                let Some(ovf_page) = page_slice(data, page_size, next_ovf) else {
                    break;
                };
                if ovf_page.len() < 4 || usable_size > ovf_page.len() {
                    break;
                }
                next_ovf = u32::from_be_bytes([
                    ovf_page[0],
                    ovf_page[1],
                    ovf_page[2],
                    ovf_page[3],
                ]);
                let take = (payload_len - full_payload.len()).min(usable_size.saturating_sub(4));
                full_payload.extend_from_slice(&ovf_page[4..4 + take]);
            }
        }

        if let Some(values) = decode_sqlite_record(&full_payload) {
            rows.push(RawSqliteRow { rowid, values });
        }
    }

    rows
}

fn decode_sqlite_record(payload: &[u8]) -> Option<Vec<SqliteCellValue>> {
    let mut pos = 0usize;
    let hdr_len = read_sqlite_varint(payload, &mut pos)? as usize;
    if hdr_len > payload.len() || hdr_len < pos {
        return None;
    }

    let mut serial_types = Vec::new();
    while pos < hdr_len {
        let st = read_sqlite_varint(payload, &mut pos)?;
        serial_types.push(st);
    }

    let mut data_pos = hdr_len;
    let mut values = Vec::with_capacity(serial_types.len());
    for st in serial_types {
        match st {
            0 => values.push(SqliteCellValue::Null),
            1 => {
                let b = *payload.get(data_pos)?;
                data_pos += 1;
                values.push(SqliteCellValue::Integer((b as i8) as i64));
            }
            2 => {
                let s = payload.get(data_pos..data_pos + 2)?;
                data_pos += 2;
                values.push(SqliteCellValue::Integer(
                    i16::from_be_bytes([s[0], s[1]]) as i64,
                ));
            }
            3 => {
                let s = payload.get(data_pos..data_pos + 3)?;
                data_pos += 3;
                let sign = if (s[0] & 0x80) != 0 { 0xFF } else { 0x00 };
                let v = i32::from_be_bytes([sign, s[0], s[1], s[2]]) as i64;
                values.push(SqliteCellValue::Integer(v));
            }
            4 => {
                let s = payload.get(data_pos..data_pos + 4)?;
                data_pos += 4;
                values.push(SqliteCellValue::Integer(
                    i32::from_be_bytes([s[0], s[1], s[2], s[3]]) as i64,
                ));
            }
            5 => {
                let s = payload.get(data_pos..data_pos + 6)?;
                data_pos += 6;
                let sign = if (s[0] & 0x80) != 0 { 0xFF } else { 0x00 };
                let v = i64::from_be_bytes([sign, sign, s[0], s[1], s[2], s[3], s[4], s[5]]);
                values.push(SqliteCellValue::Integer(v));
            }
            6 => {
                let s = payload.get(data_pos..data_pos + 8)?;
                data_pos += 8;
                values.push(SqliteCellValue::Integer(i64::from_be_bytes([
                    s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
                ])));
            }
            7 => {
                let s = payload.get(data_pos..data_pos + 8)?;
                data_pos += 8;
                values.push(SqliteCellValue::Float(f64::from_be_bytes([
                    s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
                ])));
            }
            8 => values.push(SqliteCellValue::Integer(0)),
            9 => values.push(SqliteCellValue::Integer(1)),
            10 | 11 => values.push(SqliteCellValue::Null),
            n if n >= 12 && (n % 2 == 0) => {
                let len = ((n - 12) / 2) as usize;
                let slice = payload.get(data_pos..data_pos + len)?;
                data_pos += len;
                values.push(SqliteCellValue::Blob(slice.to_vec()));
            }
            n => {
                let len = ((n - 13) / 2) as usize;
                let slice = payload.get(data_pos..data_pos + len)?;
                data_pos += len;
                values.push(SqliteCellValue::Text(
                    String::from_utf8_lossy(slice).into_owned(),
                ));
            }
        }
    }
    Some(values)
}

fn read_sqlite_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    for i in 0..9 {
        let b = *buf.get(*pos)?;
        *pos += 1;
        if i == 8 {
            val = (val << 8) | (b as u64);
            return Some(val);
        }
        val = (val << 7) | ((b & 0x7F) as u64);
        if (b & 0x80) == 0 {
            return Some(val);
        }
    }
    Some(val)
}
