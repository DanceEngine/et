//! Read-only SQLite 3 database inspector (`schema`, row counts, and sample rows).

use std::fmt::Write as _;
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aelita_path_uri::build_file_uri_with_query;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use tempfile::NamedTempFile;

use super::pdf::run_blocking_result;

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const SQLITE_TIMEOUT: Duration = Duration::from_secs(30);
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_TABLES_INSPECTED: usize = 50;
const MAX_VIEWS_INSPECTED: usize = 50;
const MAX_EXACT_COUNT_SCAN: i64 = 100_000;
const SAMPLE_ROWS_PER_TABLE: usize = 10;
const MAX_CELL_DISPLAY_CHARS: usize = 120;

/// Returns `true` when `bytes` begins with the SQLite 3 file header signature.
#[must_use]
pub fn is_sqlite_bytes(bytes: &[u8]) -> bool {
    bytes.get(..16) == Some(SQLITE_MAGIC.as_slice())
}

/// Inspect a SQLite 3 database in read-only mode off the async runtime.
///
/// When `disk_path` is `Some`, opens the file directly with `SQLITE_OPEN_READ_ONLY`.
/// When `disk_path` is `None` (e.g., extracted from an archive), writes bytes to a
/// temporary file deleted immediately upon completion.
pub async fn inspect_sqlite_database(
    disk_path: Option<PathBuf>,
    bytes: Vec<u8>,
) -> Result<String, String> {
    let size_bytes = bytes.len() as u64;
    inspect_sqlite_database_with_size(disk_path, bytes, size_bytes).await
}

/// Inspect a SQLite 3 database with an explicit file size (supports direct on-disk inspection
/// of databases exceeding the in-memory `max_read_file_bytes` cap without loading the file).
pub async fn inspect_sqlite_database_with_size(
    disk_path: Option<PathBuf>,
    bytes: Vec<u8>,
    size_bytes: u64,
) -> Result<String, String> {
    run_blocking_result(SQLITE_TIMEOUT, "SQLite", move || {
        inspect_sqlite_sync(disk_path.as_deref(), &bytes, size_bytes)
    })
    .await
}

fn inspect_sqlite_sync(
    disk_path: Option<&Path>,
    bytes: &[u8],
    size_bytes: u64,
) -> Result<String, String> {
    let mut temp_holder: Option<NamedTempFile> = None;
    let target_path: PathBuf = match disk_path {
        Some(path) => path.to_path_buf(),
        None => {
            let mut tmp = NamedTempFile::new()
                .map_err(|err| format!("Failed to create temporary SQLite file: {err}"))?;
            tmp.write_all(bytes)
                .map_err(|err| format!("Failed to stage SQLite bytes: {err}"))?;
            tmp.flush()
                .map_err(|err| format!("Failed to flush staged SQLite file: {err}"))?;
            let path = tmp.path().to_path_buf();
            temp_holder = Some(tmp);
            path
        }
    };

    let (conn, opened_immutable) = open_sqlite_readonly_with_immutable_fallback(&target_path)?;

    let objects = match load_schema_objects(&conn) {
        Ok(objs) => objs,
        Err(first_err) if !opened_immutable => {
            drop(conn);
            let imm_conn = open_sqlite_immutable_uri(&target_path)
                .map_err(|imm_err| format!("{first_err} (immutable fallback: {imm_err})"))?;
            let objs = load_schema_objects(&imm_conn)?;
            return render_sqlite_inspection(&imm_conn, &objs, size_bytes, true, temp_holder);
        }
        Err(err) => return Err(err),
    };

    render_sqlite_inspection(&conn, &objects, size_bytes, opened_immutable, temp_holder)
}

fn open_sqlite_readonly_with_immutable_fallback(
    target_path: &Path,
) -> Result<(Connection, bool), String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    match Connection::open_with_flags(target_path, flags) {
        Ok(conn) => {
            configure_readonly_connection(&conn)?;
            Ok((conn, false))
        }
        Err(first_err) => match open_sqlite_immutable_uri(target_path) {
            Ok(imm_conn) => Ok((imm_conn, true)),
            Err(imm_err) => Err(format!(
                "Failed to open SQLite database read-only: {first_err} (immutable fallback: {imm_err})"
            )),
        },
    }
}

fn open_sqlite_immutable_uri(target_path: &Path) -> Result<Connection, String> {
    let uri = build_file_uri_with_query(target_path, "immutable=1");
    let uri_flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(&uri, uri_flags)
        .map_err(|err| format!("Failed to open SQLite database in immutable mode: {err}"))?;
    configure_readonly_connection(&conn)?;
    Ok(conn)
}

fn configure_readonly_connection(conn: &Connection) -> Result<(), String> {
    conn.busy_timeout(SQLITE_BUSY_TIMEOUT)
        .map_err(|err| format!("Failed to configure SQLite busy timeout: {err}"))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|err| format!("Failed to enforce SQLite query_only pragma: {err}"))?;
    Ok(())
}

fn render_sqlite_inspection(
    conn: &Connection,
    objects: &[SchemaObject],
    size_bytes: u64,
    opened_immutable: bool,
    temp_holder: Option<NamedTempFile>,
) -> Result<String, String> {
    let tables: Vec<&SchemaObject> = objects
        .iter()
        .filter(|obj| obj.object_type == "table")
        .collect();
    let views: Vec<&SchemaObject> = objects
        .iter()
        .filter(|obj| obj.object_type == "view")
        .collect();

    let mut out = String::new();
    let mode_suffix = if opened_immutable {
        ", immutable read-only fallback"
    } else {
        ""
    };
    writeln!(
        &mut out,
        "[SQLite 3 database: {size_bytes} bytes, {} table(s), {} view(s){mode_suffix}]",
        tables.len(),
        views.len()
    )
    .ok();

    if tables.is_empty() && views.is_empty() {
        out.push_str("Database contains no user tables or views.");
        drop(temp_holder);
        return Ok(out);
    }

    for table in tables.iter().take(MAX_TABLES_INSPECTED) {
        out.push('\n');
        let escaped = escape_sqlite_ident(&table.name);
        let row_count = query_table_row_count_bounded(conn, &escaped);
        match row_count {
            Ok(RowCountResult::Exact(count)) => {
                writeln!(&mut out, "## Table: {} ({count} row(s))", table.name).ok();
            }
            Ok(RowCountResult::AtLeast(bound)) => {
                writeln!(
                    &mut out,
                    "## Table: {} (>{bound} row(s); exact COUNT(*) skipped to keep inspection bounded)",
                    table.name
                )
                .ok();
            }
            Err(err) => {
                writeln!(
                    &mut out,
                    "## Table: {} (row count error: {err})",
                    table.name
                )
                .ok();
            }
        }
        if let Some(ref ddl) = table.sql {
            writeln!(&mut out, "Schema: {ddl}").ok();
        }
        match query_sample_rows(conn, &escaped, SAMPLE_ROWS_PER_TABLE) {
            Ok((columns, rows)) => {
                if !columns.is_empty() {
                    writeln!(&mut out, "Sample rows (showing {}):", rows.len()).ok();
                    writeln!(&mut out, "| {} |", columns.join(" | ")).ok();
                    for row in &rows {
                        writeln!(&mut out, "| {} |", row.join(" | ")).ok();
                    }
                }
            }
            Err(err) => {
                writeln!(&mut out, "[Sample query failed: {err}]").ok();
            }
        }
    }

    if tables.len() > MAX_TABLES_INSPECTED {
        writeln!(
            &mut out,
            "\n[Table inspection capped at {MAX_TABLES_INSPECTED} of {} tables]",
            tables.len()
        )
        .ok();
    }

    for view in views.iter().take(MAX_VIEWS_INSPECTED) {
        out.push('\n');
        writeln!(&mut out, "## View: {}", view.name).ok();
        if let Some(ref ddl) = view.sql {
            writeln!(&mut out, "Schema: {ddl}").ok();
        }
    }

    if views.len() > MAX_VIEWS_INSPECTED {
        writeln!(
            &mut out,
            "\n[View inspection capped at {MAX_VIEWS_INSPECTED} of {} views]",
            views.len()
        )
        .ok();
    }

    drop(temp_holder);
    Ok(out.trim_end().to_owned())
}

enum RowCountResult {
    Exact(i64),
    AtLeast(i64),
}

struct SchemaObject {
    object_type: String,
    name: String,
    sql: Option<String>,
}

fn load_schema_objects(conn: &Connection) -> Result<Vec<SchemaObject>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT type, name, sql FROM sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' \
             ORDER BY type, name",
        )
        .map_err(|err| format!("Failed to query sqlite_master: {err}"))?;

    let rows = stmt
        .query_map([], |row| {
            Ok(SchemaObject {
                object_type: row.get(0)?,
                name: row.get(1)?,
                sql: row.get(2)?,
            })
        })
        .map_err(|err| format!("Failed to read sqlite_master rows: {err}"))?;

    let mut objects = Vec::new();
    for item in rows {
        objects.push(item.map_err(|err| format!("Failed to decode schema row: {err}"))?);
    }
    Ok(objects)
}

fn query_table_row_count_bounded(
    conn: &Connection,
    escaped_ident: &str,
) -> Result<RowCountResult, String> {
    let probe_limit = MAX_EXACT_COUNT_SCAN + 1;
    let sql =
        format!("SELECT COUNT(*) FROM (SELECT 1 FROM \"{escaped_ident}\" LIMIT {probe_limit})");
    let count = conn
        .query_row(&sql, [], |row| row.get::<_, i64>(0))
        .map_err(|err| err.to_string())?;
    if count > MAX_EXACT_COUNT_SCAN {
        Ok(RowCountResult::AtLeast(MAX_EXACT_COUNT_SCAN))
    } else {
        Ok(RowCountResult::Exact(count))
    }
}

fn query_sample_rows(
    conn: &Connection,
    escaped_ident: &str,
    limit: usize,
) -> Result<(Vec<String>, Vec<Vec<String>>), String> {
    let sql = format!("SELECT * FROM \"{escaped_ident}\" LIMIT {limit}");
    let mut stmt = conn.prepare(&sql).map_err(|err| err.to_string())?;
    let col_count = stmt.column_count();
    let columns: Vec<String> = stmt.column_names().map(str::to_owned).collect();

    let mut rows_out = Vec::new();
    let mut rows = stmt.query([]).map_err(|err| err.to_string())?;
    while let Some(row) = rows.next().map_err(|err| err.to_string())? {
        let mut cells = Vec::with_capacity(col_count);
        for idx in 0..col_count {
            let value = row.get_ref(idx).map_err(|err| err.to_string())?;
            cells.push(format_sqlite_value(value));
        }
        rows_out.push(cells);
    }

    Ok((columns, rows_out))
}

fn escape_sqlite_ident(name: &str) -> String {
    name.replace('"', "\"\"")
}

fn format_sqlite_value(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => "NULL".to_owned(),
        ValueRef::Integer(n) => n.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(bytes) => {
            let decoded = String::from_utf8_lossy(bytes);
            let single_line = decoded
                .replace('\r', "\\r")
                .replace('\n', "\\n")
                .replace('|', "\\|");
            truncate_chars(&single_line, MAX_CELL_DISPLAY_CHARS)
        }
        ValueRef::Blob(bytes) => format!("<BLOB {} bytes>", bytes.len()),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut iter = text.char_indices();
    if let Some((byte_idx, _)) = iter.nth(max_chars)
        && let Some(prefix) = text.get(..byte_idx)
    {
        return format!("{prefix}...");
    }
    text.to_owned()
}
