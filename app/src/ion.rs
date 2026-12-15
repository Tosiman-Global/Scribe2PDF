use crate::yj_symbols::SymbolTable;

pub const ION_BVM: [u8; 4] = [0xE0, 0x01, 0x00, 0xEA];

#[derive(Debug, Clone, PartialEq)]
pub enum IonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Symbol(u64),
    String(String),
    Blob(Vec<u8>),
    List(Vec<IonValue>),
    Sexp(Vec<IonValue>),
    Struct(Vec<(u64, IonValue)>),
    Annotated(Vec<u64>, Box<IonValue>),
}

impl IonValue {
    pub fn unwrap_annotated(&self) -> &IonValue {
        match self {
            IonValue::Annotated(_, inner) => inner.unwrap_annotated(),
            other => other,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self.unwrap_annotated() {
            IonValue::Int(i) => Some(*i as f64),
            IonValue::Float(f) => Some(*f),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self.unwrap_annotated() {
            IonValue::Int(i) => Some(*i),
            IonValue::Float(f) => Some(*f as i64),
            _ => None,
        }
    }

    pub fn as_str<'a>(&'a self, symtab: &'a SymbolTable) -> Option<&'a str> {
        match self.unwrap_annotated() {
            IonValue::String(s) => Some(s.as_str()),
            IonValue::Symbol(id) => symtab.get(*id),
            _ => None,
        }
    }

    pub fn as_resolved_string(&self, symtab: &SymbolTable) -> Option<String> {
        match self.unwrap_annotated() {
            IonValue::String(s) => Some(s.clone()),
            IonValue::Symbol(id) => Some(symtab.resolve(*id)),
            _ => None,
        }
    }

    pub fn as_struct_fields(&self) -> Option<&[(u64, IonValue)]> {
        match self.unwrap_annotated() {
            IonValue::Struct(fields) => Some(fields.as_slice()),
            _ => None,
        }
    }

    pub fn as_seq(&self) -> Option<&[IonValue]> {
        match self.unwrap_annotated() {
            IonValue::List(items) | IonValue::Sexp(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    pub fn as_blob(&self) -> Option<&[u8]> {
        match self.unwrap_annotated() {
            IonValue::Blob(bytes) => Some(bytes.as_slice()),
            _ => None,
        }
    }
}

/// Locates the start of an Amazon Binary Ion 1.0 stream (`E0 01 00 EA`), including inside KFX `ENT ` / `CONT` headers.
pub fn find_ion_bvm_offset(data: &[u8]) -> Option<usize> {
    if data.len() < 4 {
        return None;
    }
    if data[..4] == ION_BVM {
        return Some(0);
    }
    // KFX entities (`ENT ` or `CONT`) place a small header before the Ion BVM
    let search_limit = data.len().min(128);
    data[..search_limit]
        .windows(4)
        .position(|w| w == ION_BVM)
}

/// Parses a Binary Ion 1.0 byte slice, updating `symtab` whenever a `$ion_symbol_table` annotation is encountered.
pub fn parse_ion_stream(data: &[u8], symtab: &mut SymbolTable) -> Result<Vec<IonValue>, String> {
    let start = find_ion_bvm_offset(data).ok_or_else(|| "Not a Binary Ion 1.0 stream".to_string())?;
    let mut pos = start + 4;
    let mut out = Vec::new();
    while pos < data.len() {
        if let Some(val) = parse_value(data, &mut pos, data.len(), symtab)? {
            maybe_apply_symbol_table(&val, symtab);
            out.push(val);
        }
    }
    Ok(out)
}

fn read_var_uint(data: &[u8], pos: &mut usize, end: usize) -> Result<u64, String> {
    let mut result: u64 = 0;
    let mut shifts = 0;
    while *pos < end {
        let b = data[*pos];
        *pos += 1;
        result = (result << 7) | ((b & 0x7F) as u64);
        if (b & 0x80) != 0 {
            return Ok(result);
        }
        shifts += 7;
        if shifts > 63 {
            return Err("Ion VarUInt overflow".to_string());
        }
    }
    Err("Unexpected EOF reading Ion VarUInt".to_string())
}

fn read_var_int(data: &[u8], pos: &mut usize, end: usize) -> Result<i64, String> {
    if *pos >= end {
        return Err("Unexpected EOF reading Ion VarInt".to_string());
    }
    let first = data[*pos];
    *pos += 1;
    let negative = (first & 0x40) != 0;
    let mut mag = (first & 0x3F) as i64;
    if (first & 0x80) != 0 {
        return Ok(if negative { -mag } else { mag });
    }
    let mut shifts = 6;
    while *pos < end {
        let b = data[*pos];
        *pos += 1;
        mag = (mag << 7) | ((b & 0x7F) as i64);
        if (b & 0x80) != 0 {
            return Ok(if negative { -mag } else { mag });
        }
        shifts += 7;
        if shifts > 62 {
            return Err("Ion VarInt overflow".to_string());
        }
    }
    Err("Unexpected EOF in multi-byte Ion VarInt".to_string())
}

fn read_uint_be(slice: &[u8]) -> u64 {
    let mut v = 0u64;
    for &b in slice {
        v = (v << 8) | (b as u64);
    }
    v
}

fn read_signed_int_be(slice: &[u8]) -> i64 {
    if slice.is_empty() {
        return 0;
    }
    let negative = (slice[0] & 0x80) != 0;
    let mut mag = (slice[0] & 0x7F) as i64;
    for &b in &slice[1..] {
        mag = (mag << 8) | (b as i64);
    }
    if negative { -mag } else { mag }
}

fn parse_value(
    data: &[u8],
    pos: &mut usize,
    end: usize,
    symtab: &mut SymbolTable,
) -> Result<Option<IonValue>, String> {
    if *pos >= end {
        return Ok(None);
    }
    // Check embedded BVM (`E0 01 00 EA`)
    if *pos + 4 <= end && data[*pos..*pos + 4] == ION_BVM {
        *pos += 4;
        return Ok(None);
    }

    let desc = data[*pos];
    *pos += 1;
    let tc = desc >> 4;
    let ln = desc & 0x0F;

    if tc == 0 {
        if ln == 0x0F {
            return Ok(Some(IonValue::Null));
        }
        let pad_len = if ln == 0x0E {
            read_var_uint(data, pos, end)? as usize
        } else {
            ln as usize
        };
        if *pos + pad_len > end {
            return Err("Ion NOP padding exceeds container bounds".to_string());
        }
        *pos += pad_len;
        return Ok(None);
    }

    if ln == 0x0F {
        return Ok(Some(IonValue::Null));
    }

    if tc == 1 {
        return match ln {
            0 => Ok(Some(IonValue::Bool(false))),
            1 => Ok(Some(IonValue::Bool(true))),
            _ => Err(format!("Invalid Ion bool low nibble: {ln}")),
        };
    }

    // Struct with ln == 1 means sorted fields + VarUInt length
    let len = if (tc == 0x0D && ln == 1) || ln == 0x0E {
        read_var_uint(data, pos, end)? as usize
    } else {
        ln as usize
    };

    if *pos + len > end {
        return Err(format!(
            "Ion value type {tc:#x} length {len} exceeds remaining {} bytes",
            end - *pos
        ));
    }
    let val_start = *pos;
    let val_end = val_start + len;

    let parsed = match tc {
        2 => {
            let v = read_uint_be(&data[val_start..val_end]);
            *pos = val_end;
            IonValue::Int(v as i64)
        }
        3 => {
            let v = read_uint_be(&data[val_start..val_end]);
            *pos = val_end;
            IonValue::Int(-(v as i64))
        }
        4 => {
            let f = match len {
                0 => 0.0,
                4 => {
                    let mut arr = [0u8; 4];
                    arr.copy_from_slice(&data[val_start..val_end]);
                    f32::from_be_bytes(arr) as f64
                }
                8 => {
                    let mut arr = [0u8; 8];
                    arr.copy_from_slice(&data[val_start..val_end]);
                    f64::from_be_bytes(arr)
                }
                _ => {
                    *pos = val_end;
                    return Err(format!("Unsupported Ion float byte length: {len}"));
                }
            };
            *pos = val_end;
            IonValue::Float(f)
        }
        5 => {
            // Decimal: VarInt exponent + signed-magnitude Int coefficient
            let f = if len == 0 {
                0.0
            } else {
                let mut sub = val_start;
                let exp = read_var_int(data, &mut sub, val_end)?;
                let coeff = read_signed_int_be(&data[sub..val_end]);
                (coeff as f64) * 10f64.powi(exp as i32)
            };
            *pos = val_end;
            IonValue::Float(f)
        }
        6 => {
            // Timestamp raw bytes preserved as string-ish or blob
            let raw = data[val_start..val_end].to_vec();
            *pos = val_end;
            IonValue::Blob(raw)
        }
        7 => {
            let sym_id = read_uint_be(&data[val_start..val_end]);
            *pos = val_end;
            IonValue::Symbol(sym_id)
        }
        8 => {
            let s = String::from_utf8_lossy(&data[val_start..val_end]).into_owned();
            *pos = val_end;
            IonValue::String(s)
        }
        9 | 10 => {
            let bytes = data[val_start..val_end].to_vec();
            *pos = val_end;
            IonValue::Blob(bytes)
        }
        11 | 12 => {
            let mut sub = val_start;
            let mut items = Vec::new();
            while sub < val_end {
                if let Some(v) = parse_value(data, &mut sub, val_end, symtab)? {
                    items.push(v);
                }
            }
            *pos = val_end;
            if tc == 11 {
                IonValue::List(items)
            } else {
                IonValue::Sexp(items)
            }
        }
        13 => {
            let mut sub = val_start;
            let mut fields = Vec::new();
            while sub < val_end {
                let field_sym = read_var_uint(data, &mut sub, val_end)?;
                if let Some(v) = parse_value(data, &mut sub, val_end, symtab)? {
                    fields.push((field_sym, v));
                }
            }
            *pos = val_end;
            IonValue::Struct(fields)
        }
        14 => {
            let mut sub = val_start;
            let annot_bytes = read_var_uint(data, &mut sub, val_end)? as usize;
            if sub + annot_bytes > val_end {
                return Err("Ion annotation header exceeds value bounds".to_string());
            }
            let annot_end = sub + annot_bytes;
            let mut annots = Vec::new();
            while sub < annot_end {
                annots.push(read_var_uint(data, &mut sub, annot_end)?);
            }
            let inner = parse_value(data, &mut sub, val_end, symtab)?
                .unwrap_or(IonValue::Null);
            *pos = val_end;
            IonValue::Annotated(annots, Box::new(inner))
        }
        _ => {
            *pos = val_end;
            IonValue::Null
        }
    };

    Ok(Some(parsed))
}

/// Applies `$ion_symbol_table` (`$3`) structs to `SymbolTable`.
pub fn maybe_apply_symbol_table(val: &IonValue, symtab: &mut SymbolTable) {
    match val {
        IonValue::Annotated(annots, inner) if annots.contains(&3) => {
            apply_symbol_table_struct(inner, symtab);
        }
        _ => {}
    }
}

pub fn apply_symbol_table_struct(val: &IonValue, symtab: &mut SymbolTable) {
    let Some(fields) = val.as_struct_fields() else {
        return;
    };
    let mut append = false;
    let mut imported_max_ids = Vec::new();
    let mut locals = Vec::new();

    for (fid, fval) in fields {
        match *fid {
            // 6 = imports
            6 => match fval.unwrap_annotated() {
                IonValue::Symbol(3) => {
                    append = true;
                }
                IonValue::List(items) => {
                    for imp in items {
                        if let Some(imp_fields) = imp.as_struct_fields() {
                            let mut max_id = 0u64;
                            let mut name = String::new();
                            for (ifid, ifval) in imp_fields {
                                if *ifid == 4 {
                                    if let IonValue::String(s) = ifval.unwrap_annotated() {
                                        name = s.clone();
                                    }
                                } else if *ifid == 8 {
                                    if let Some(m) = ifval.as_i64() {
                                        if m > 0 {
                                            max_id = m as u64;
                                        }
                                    }
                                }
                            }
                            if max_id == 0 && name == "YJ_symbols" {
                                max_id = 851;
                            }
                            imported_max_ids.push(max_id);
                        }
                    }
                }
                _ => {}
            },
            // 7 = symbols
            7 => {
                if let Some(items) = fval.as_seq() {
                    for sym_item in items {
                        match sym_item.unwrap_annotated() {
                            IonValue::String(s) => locals.push(s.clone()),
                            _ => locals.push(String::new()),
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if !imported_max_ids.is_empty() || !locals.is_empty() {
        symtab.apply_symbol_table_imports_and_locals(&imported_max_ids, append, &locals);
    }
}

// --- Binary Ion Encoder (for creating genuine KDF/Ion `.nbk` files in tests & demo samples) ---

pub fn encode_ion_stream(values: &[IonValue]) -> Vec<u8> {
    let mut out = Vec::from(ION_BVM);
    for v in values {
        encode_ion_value(v, &mut out);
    }
    out
}

fn push_var_uint(v: u64, out: &mut Vec<u8>) {
    let mut chunks = [0u8; 10];
    let mut n = 0usize;
    let mut cur = v;
    chunks[0] = ((cur & 0x7F) as u8) | 0x80;
    n += 1;
    cur >>= 7;
    while cur > 0 {
        chunks[n] = (cur & 0x7F) as u8;
        n += 1;
        cur >>= 7;
    }
    for i in (0..n).rev() {
        out.push(chunks[i]);
    }
}

fn push_typed_bytes(tc: u8, payload: &[u8], out: &mut Vec<u8>) {
    if payload.len() < 14 {
        out.push((tc << 4) | (payload.len() as u8));
    } else {
        out.push((tc << 4) | 0x0E);
        push_var_uint(payload.len() as u64, out);
    }
    out.extend_from_slice(payload);
}

fn encode_uint_be(mut v: u64) -> Vec<u8> {
    if v == 0 {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    while v > 0 {
        bytes.push((v & 0xFF) as u8);
        v >>= 8;
    }
    bytes.reverse();
    bytes
}

pub fn encode_ion_value(val: &IonValue, out: &mut Vec<u8>) {
    match val {
        IonValue::Null => out.push(0x0F),
        IonValue::Bool(false) => out.push(0x10),
        IonValue::Bool(true) => out.push(0x11),
        IonValue::Int(i) => {
            if *i >= 0 {
                let b = encode_uint_be(*i as u64);
                push_typed_bytes(2, &b, out);
            } else {
                let b = encode_uint_be(i.unsigned_abs());
                push_typed_bytes(3, &b, out);
            }
        }
        IonValue::Float(f) => {
            if *f == 0.0 && f.is_sign_positive() {
                out.push(0x40);
            } else {
                push_typed_bytes(4, &f.to_be_bytes(), out);
            }
        }
        IonValue::Symbol(id) => {
            let b = encode_uint_be(*id);
            push_typed_bytes(7, &b, out);
        }
        IonValue::String(s) => {
            push_typed_bytes(8, s.as_bytes(), out);
        }
        IonValue::Blob(bytes) => {
            push_typed_bytes(10, bytes, out);
        }
        IonValue::List(items) => {
            let mut buf = Vec::new();
            for item in items {
                encode_ion_value(item, &mut buf);
            }
            push_typed_bytes(11, &buf, out);
        }
        IonValue::Sexp(items) => {
            let mut buf = Vec::new();
            for item in items {
                encode_ion_value(item, &mut buf);
            }
            push_typed_bytes(12, &buf, out);
        }
        IonValue::Struct(fields) => {
            let mut buf = Vec::new();
            for (fid, fval) in fields {
                push_var_uint(*fid, &mut buf);
                encode_ion_value(fval, &mut buf);
            }
            push_typed_bytes(13, &buf, out);
        }
        IonValue::Annotated(annots, inner) => {
            let mut abuf = Vec::new();
            for &a in annots {
                push_var_uint(a, &mut abuf);
            }
            let mut body = Vec::new();
            push_var_uint(abuf.len() as u64, &mut body);
            body.extend_from_slice(&abuf);
            encode_ion_value(inner, &mut body);
            push_typed_bytes(14, &body, out);
        }
    }
}
