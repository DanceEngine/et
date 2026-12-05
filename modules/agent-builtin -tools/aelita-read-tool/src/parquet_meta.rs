//! Lightweight, bounds-checked Apache Parquet footer metadata inspector.
//!
//! Reads the Thrift Compact Protocol `FileMetaData` footer from `PAR1` files
//! without pulling in Arrow/Parquet runtime crates, returning file size, format
//! version, row count, row-group count, writer info, and full column schema.

use std::fmt::Write as _;

const PARQUET_MAGIC: &[u8; 4] = b"PAR1";
const MAX_THRIFT_DEPTH: usize = 16;

/// Returns `true` when `bytes` has valid Parquet header and trailer magic (`PAR1`).
#[must_use]
pub fn is_parquet_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 12
        && bytes.get(..4) == Some(PARQUET_MAGIC.as_slice())
        && bytes.get(bytes.len() - 4..) == Some(PARQUET_MAGIC.as_slice())
}

/// Extract a human-readable schema and statistics summary from Parquet bytes.
#[must_use]
pub fn inspect_parquet_metadata(bytes: &[u8]) -> String {
    let size_bytes = bytes.len() as u64;
    match parse_parquet_footer(bytes) {
        Ok(meta) => render_parquet_summary(&meta, size_bytes),
        Err(reason) => format!(
            "[Parquet file ({size_bytes} bytes): PAR1 magic detected; footer metadata could not be parsed ({reason}).]"
        ),
    }
}

/// Extract a human-readable schema and statistics summary directly from an already-isolated
/// Parquet Thrift Compact `FileMetaData` footer slice (used for Range-read oversized files).
#[must_use]
pub fn inspect_parquet_footer_slice(footer_slice: &[u8], size_bytes: u64) -> String {
    let mut reader = CompactReader::new(footer_slice);
    match parse_file_metadata(&mut reader) {
        Ok(meta) => render_parquet_summary(&meta, size_bytes),
        Err(reason) => format!(
            "[Parquet file ({size_bytes} bytes): PAR1 magic detected; footer metadata could not be parsed ({reason}).]"
        ),
    }
}

struct ParquetFooterMeta {
    version: i32,
    num_rows: i64,
    row_group_count: usize,
    created_by: Option<String>,
    schema: Vec<SchemaElement>,
}

struct SchemaElement {
    name: String,
    physical_type: Option<i32>,
    type_length: Option<i32>,
    repetition_type: Option<i32>,
    num_children: Option<i32>,
    converted_type: Option<i32>,
    logical_type: Option<String>,
}

fn collect_schema_columns<'a>(schema: &'a [SchemaElement]) -> Vec<(String, &'a SchemaElement)> {
    let mut columns = Vec::new();
    // Each stack entry holds `(group_name, remaining_direct_children)`.
    // Element 0 is the root message container; its name is omitted from column paths.
    let mut stack: Vec<(Option<&'a str>, usize)> = Vec::new();
    for (idx, el) in schema.iter().enumerate() {
        if idx == 0 {
            let root_children = el
                .num_children
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0);
            stack.push((None, root_children));
            continue;
        }
        while let Some(&(_, rem)) = stack.last() {
            if rem == 0 {
                stack.pop();
            } else {
                break;
            }
        }
        let mut path_parts: Vec<&'a str> = stack
            .iter()
            .filter_map(|&(parent_name, _)| parent_name)
            .collect();
        path_parts.push(&el.name);
        let full_path = path_parts.join(".");

        if let Some((_, rem)) = stack.last_mut() {
            *rem = rem.saturating_sub(1);
        }

        let child_count = el
            .num_children
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0);
        if child_count > 0 && el.physical_type.is_none() {
            stack.push((Some(&el.name), child_count));
        } else {
            columns.push((full_path, el));
        }
    }
    columns
}

fn render_parquet_summary(meta: &ParquetFooterMeta, size_bytes: u64) -> String {
    let mut out = String::new();
    writeln!(
        &mut out,
        "[Parquet file: {size_bytes} bytes, format v{}, {} rows, {} row group(s)]",
        meta.version, meta.num_rows, meta.row_group_count
    )
    .ok();
    if let Some(ref creator) = meta.created_by {
        writeln!(&mut out, "Created by: {creator}").ok();
    }

    let columns = collect_schema_columns(&meta.schema);

    writeln!(&mut out, "Schema ({} column(s)):", columns.len()).ok();
    for (full_path, col) in columns {
        let phys = match col.physical_type {
            Some(code) => physical_type_name(code, col.type_length),
            None => "GROUP".to_owned(),
        };
        let rep = match col.repetition_type {
            Some(0) => "REQUIRED",
            Some(1) => "OPTIONAL",
            Some(2) => "REPEATED",
            _ => "UNSPECIFIED",
        };
        let logical = col
            .logical_type
            .as_deref()
            .or_else(|| col.converted_type.and_then(converted_type_name));
        match logical {
            Some(annot) => {
                writeln!(&mut out, "- {full_path}: {phys} ({rep}, {annot})").ok();
            }
            None => {
                writeln!(&mut out, "- {full_path}: {phys} ({rep})").ok();
            }
        }
    }
    out.push_str(
        "Note: columnar Parquet data pages are stored in binary format; schema and row counts were read from the file footer.",
    );
    out
}

fn physical_type_name(code: i32, type_length: Option<i32>) -> String {
    match code {
        0 => "BOOLEAN".to_owned(),
        1 => "INT32".to_owned(),
        2 => "INT64".to_owned(),
        3 => "INT96".to_owned(),
        4 => "FLOAT".to_owned(),
        5 => "DOUBLE".to_owned(),
        6 => "BYTE_ARRAY".to_owned(),
        7 => match type_length {
            Some(len) => format!("FIXED_LEN_BYTE_ARRAY({len})"),
            None => "FIXED_LEN_BYTE_ARRAY".to_owned(),
        },
        other => format!("TYPE({other})"),
    }
}

fn converted_type_name(code: i32) -> Option<&'static str> {
    Some(match code {
        0 => "UTF8",
        1 => "MAP",
        2 => "MAP_KEY_VALUE",
        3 => "LIST",
        4 => "ENUM",
        5 => "DECIMAL",
        6 => "DATE",
        7 => "TIME_MILLIS",
        8 => "TIME_MICROS",
        9 => "TIMESTAMP_MILLIS",
        10 => "TIMESTAMP_MICROS",
        11 => "UINT_8",
        12 => "UINT_16",
        13 => "UINT_32",
        14 => "UINT_64",
        15 => "INT_8",
        16 => "INT_16",
        17 => "INT_32",
        18 => "INT_64",
        19 => "JSON",
        20 => "BSON",
        21 => "INTERVAL",
        _ => return None,
    })
}

fn parse_parquet_footer(bytes: &[u8]) -> Result<ParquetFooterMeta, String> {
    if !is_parquet_bytes(bytes) {
        return Err("missing PAR1 header/trailer magic".to_owned());
    }
    let len_offset = bytes.len() - 8;
    let Some(&[b0, b1, b2, b3]) = bytes.get(len_offset..len_offset + 4) else {
        return Err("truncated footer length field".to_owned());
    };
    let footer_len = u32::from_le_bytes([b0, b1, b2, b3]) as usize;
    if footer_len == 0 || footer_len > len_offset.saturating_sub(4) {
        return Err(format!("invalid footer length {footer_len}"));
    }
    let footer_start = len_offset - footer_len;
    let footer_slice = bytes
        .get(footer_start..len_offset)
        .ok_or_else(|| "footer bounds out of range".to_owned())?;

    let mut reader = CompactReader::new(footer_slice);
    parse_file_metadata(&mut reader)
}

fn parse_file_metadata(reader: &mut CompactReader<'_>) -> Result<ParquetFooterMeta, String> {
    let mut version = 0_i32;
    let mut num_rows = 0_i64;
    let mut row_group_count = 0_usize;
    let mut created_by: Option<String> = None;
    let mut schema: Vec<SchemaElement> = Vec::new();
    let mut last_field_id = 0_i16;

    while let Some((field_id, type_id)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, type_id) {
            (1, 5) => version = reader.read_zigzag_i32()?,
            (2, 9) => {
                let (elem_type, count) = reader.read_list_header()?;
                if elem_type != 12 {
                    return Err(format!("unexpected schema list element type {elem_type}"));
                }
                for _ in 0..count {
                    schema.push(parse_schema_element(reader)?);
                }
            }
            (3, 6) => num_rows = reader.read_zigzag_i64()?,
            (4, 9) => {
                let (elem_type, count) = reader.read_list_header()?;
                row_group_count = count;
                for _ in 0..count {
                    reader.skip_value(elem_type, 1)?;
                }
            }
            (6, 8) => {
                created_by = Some(reader.read_string()?);
            }
            _ => reader.skip_value(type_id, 1)?,
        }
    }

    Ok(ParquetFooterMeta {
        version,
        num_rows,
        row_group_count,
        created_by,
        schema,
    })
}

fn parse_schema_element(reader: &mut CompactReader<'_>) -> Result<SchemaElement, String> {
    let mut name = String::new();
    let mut physical_type = None;
    let mut type_length = None;
    let mut repetition_type = None;
    let mut num_children = None;
    let mut converted_type = None;
    let mut logical_type = None;
    let mut last_field_id = 0_i16;

    while let Some((field_id, type_id)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, type_id) {
            (1, 5) => physical_type = Some(reader.read_zigzag_i32()?),
            (2, 5) => type_length = Some(reader.read_zigzag_i32()?),
            (3, 5) => repetition_type = Some(reader.read_zigzag_i32()?),
            (4, 8) => name = reader.read_string()?,
            (5, 5) => num_children = Some(reader.read_zigzag_i32()?),
            (6, 5) => converted_type = Some(reader.read_zigzag_i32()?),
            (10, 12) => logical_type = parse_logical_type(reader)?,
            _ => reader.skip_value(type_id, 1)?,
        }
    }

    Ok(SchemaElement {
        name,
        physical_type,
        type_length,
        repetition_type,
        num_children,
        converted_type,
        logical_type,
    })
}

fn parse_logical_type(reader: &mut CompactReader<'_>) -> Result<Option<String>, String> {
    let mut result: Option<String> = None;
    let mut last_field_id = 0_i16;
    while let Some((field_id, type_id)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, type_id) {
            (1, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("STRING".to_owned());
            }
            (2, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("MAP".to_owned());
            }
            (3, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("LIST".to_owned());
            }
            (4, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("ENUM".to_owned());
            }
            (5, 12) => {
                result = Some(parse_decimal_logical_type(reader)?);
            }
            (6, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("DATE".to_owned());
            }
            (7, 12) => {
                result = Some(parse_time_or_timestamp_logical_type(reader, "TIME")?);
            }
            (8, 12) => {
                result = Some(parse_time_or_timestamp_logical_type(reader, "TIMESTAMP")?);
            }
            (10, 12) => {
                result = Some(parse_int_logical_type(reader)?);
            }
            (11, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("UNKNOWN".to_owned());
            }
            (12, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("JSON".to_owned());
            }
            (13, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("BSON".to_owned());
            }
            (14, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("UUID".to_owned());
            }
            (15, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("FLOAT16".to_owned());
            }
            (16, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("VARIANT".to_owned());
            }
            (17, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("GEOMETRY".to_owned());
            }
            (18, 12) => {
                reader.skip_value(12, 2)?;
                result = Some("GEOGRAPHY".to_owned());
            }
            _ => reader.skip_value(type_id, 2)?,
        }
    }
    Ok(result)
}

fn parse_decimal_logical_type(reader: &mut CompactReader<'_>) -> Result<String, String> {
    let mut scale = 0_i32;
    let mut precision = 0_i32;
    let mut last_field_id = 0_i16;
    while let Some((field_id, type_id)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, type_id) {
            (1, 5) => scale = reader.read_zigzag_i32()?,
            (2, 5) => precision = reader.read_zigzag_i32()?,
            _ => reader.skip_value(type_id, 3)?,
        }
    }
    Ok(format!("DECIMAL({precision},{scale})"))
}

fn parse_time_or_timestamp_logical_type(
    reader: &mut CompactReader<'_>,
    kind: &str,
) -> Result<String, String> {
    let mut is_utc = false;
    let mut unit = "UNKNOWN";
    let mut last_field_id = 0_i16;
    while let Some((field_id, type_id)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, type_id) {
            (1, 1) => is_utc = true,
            (1, 2) => is_utc = false,
            (2, 12) => {
                let mut u_last = 0_i16;
                while let Some((u_field, u_type)) = reader.read_field_header(&mut u_last)? {
                    match (u_field, u_type) {
                        (1, 12) => {
                            reader.skip_value(12, 4)?;
                            unit = "MILLIS";
                        }
                        (2, 12) => {
                            reader.skip_value(12, 4)?;
                            unit = "MICROS";
                        }
                        (3, 12) => {
                            reader.skip_value(12, 4)?;
                            unit = "NANOS";
                        }
                        _ => reader.skip_value(u_type, 4)?,
                    }
                }
            }
            _ => reader.skip_value(type_id, 3)?,
        }
    }
    let tz = if is_utc { "UTC" } else { "LOCAL" };
    Ok(format!("{kind}({unit}, {tz})"))
}

fn parse_int_logical_type(reader: &mut CompactReader<'_>) -> Result<String, String> {
    let mut bit_width = 0_i8;
    let mut is_signed = true;
    let mut last_field_id = 0_i16;
    while let Some((field_id, type_id)) = reader.read_field_header(&mut last_field_id)? {
        match (field_id, type_id) {
            (1, 3) => bit_width = reader.read_byte()? as i8,
            (2, 1) => is_signed = true,
            (2, 2) => is_signed = false,
            _ => reader.skip_value(type_id, 3)?,
        }
    }
    if is_signed {
        Ok(format!("INT({bit_width})"))
    } else {
        Ok(format!("UINT({bit_width})"))
    }
}

struct CompactReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> CompactReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_byte(&mut self) -> Result<u8, String> {
        let Some(&b) = self.buf.get(self.pos) else {
            return Err("unexpected EOF in Parquet footer".to_owned());
        };
        self.pos += 1;
        Ok(b)
    }

    fn read_varint(&mut self) -> Result<u64, String> {
        let mut result = 0_u64;
        let mut shift = 0_u32;
        loop {
            if shift >= 64 {
                return Err("varint overflow in Parquet footer".to_owned());
            }
            let b = self.read_byte()?;
            result |= u64::from(b & 0x7F) << shift;
            if (b & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
    }

    fn read_zigzag_i16(&mut self) -> Result<i16, String> {
        let n = self.read_varint()?;
        let decoded = ((n >> 1) as i64) ^ -((n & 1) as i64);
        i16::try_from(decoded).map_err(|err| format!("i16 field id out of range: {err}"))
    }

    fn read_zigzag_i32(&mut self) -> Result<i32, String> {
        let n = self.read_varint()?;
        let decoded = ((n >> 1) as i64) ^ -((n & 1) as i64);
        i32::try_from(decoded).map_err(|err| format!("i32 value out of range: {err}"))
    }

    fn read_zigzag_i64(&mut self) -> Result<i64, String> {
        let n = self.read_varint()?;
        Ok(((n >> 1) as i64) ^ -((n & 1) as i64))
    }

    fn read_field_header(&mut self, last_field_id: &mut i16) -> Result<Option<(i16, u8)>, String> {
        let header = self.read_byte()?;
        if header == 0 {
            return Ok(None);
        }
        let type_id = header & 0x0F;
        let delta = (header >> 4) & 0x0F;
        let field_id = if delta != 0 {
            last_field_id
                .checked_add(i16::from(delta))
                .ok_or_else(|| "field id overflow in Parquet footer".to_owned())?
        } else {
            self.read_zigzag_i16()?
        };
        *last_field_id = field_id;
        Ok(Some((field_id, type_id)))
    }

    fn read_list_header(&mut self) -> Result<(u8, usize), String> {
        let header = self.read_byte()?;
        let size_nibble = (header >> 4) & 0x0F;
        let elem_type = header & 0x0F;
        let count = if size_nibble == 0x0F {
            usize::try_from(self.read_varint()?)
                .map_err(|err| format!("list length overflow: {err}"))?
        } else {
            usize::from(size_nibble)
        };
        Ok((elem_type, count))
    }

    fn read_string(&mut self) -> Result<String, String> {
        let len = usize::try_from(self.read_varint()?)
            .map_err(|err| format!("string length overflow: {err}"))?;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "string slice overflow".to_owned())?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| "truncated string in Parquet footer".to_owned())?;
        self.pos = end;
        Ok(String::from_utf8_lossy(slice).into_owned())
    }

    fn skip_bytes(&mut self, len: usize) -> Result<(), String> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "byte skip overflow".to_owned())?;
        if end > self.buf.len() {
            return Err("unexpected EOF while skipping Parquet footer bytes".to_owned());
        }
        self.pos = end;
        Ok(())
    }

    fn skip_value(&mut self, type_id: u8, depth: usize) -> Result<(), String> {
        if depth > MAX_THRIFT_DEPTH {
            return Err("maximum Thrift nesting depth exceeded".to_owned());
        }
        match type_id {
            1 | 2 => Ok(()),
            3 => self.skip_bytes(1),
            4..=6 => {
                let _ = self.read_varint()?;
                Ok(())
            }
            7 => self.skip_bytes(8),
            8 => {
                let len = usize::try_from(self.read_varint()?)
                    .map_err(|err| format!("binary length overflow: {err}"))?;
                self.skip_bytes(len)
            }
            9 | 10 => {
                let (elem_type, count) = self.read_list_header()?;
                for _ in 0..count {
                    self.skip_value(elem_type, depth + 1)?;
                }
                Ok(())
            }
            11 => {
                let count = usize::try_from(self.read_varint()?)
                    .map_err(|err| format!("map length overflow: {err}"))?;
                if count > 0 {
                    let kv = self.read_byte()?;
                    let k_type = (kv >> 4) & 0x0F;
                    let v_type = kv & 0x0F;
                    for _ in 0..count {
                        self.skip_value(k_type, depth + 1)?;
                        self.skip_value(v_type, depth + 1)?;
                    }
                }
                Ok(())
            }
            12 => {
                let mut nested_last = 0_i16;
                while let Some((_, nested_type)) = self.read_field_header(&mut nested_last)? {
                    self.skip_value(nested_type, depth + 1)?;
                }
                Ok(())
            }
            other => Err(format!("unsupported Thrift compact type {other}")),
        }
    }
}
