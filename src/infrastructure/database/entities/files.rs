use crate::domain::entities::File;
use crate::domain::value_objects::{Domain, FileFlags, FileId, RelativePath};
use rusqlite::Row;
use rusqlite::types::ValueRef;

/// The columns of `Files` that [`read_file`] reads, in its order
pub const COLUMNS: &str = r#""fileID", "domain", "relativePath", "flags", "file""#;

/// Why a row of `Files` holds no file, as in a damaged or crafted backup
///
/// It is a type of its own so that it cannot be mistaken for an error of
/// the query, which fails the whole read (#148).
#[derive(Debug)]
pub struct InvalidRow(String);

impl InvalidRow {
    /// What is wrong with the row
    pub fn into_message(self) -> String {
        self.0
    }
}

/// Reads the file in `row`, a row of `Files` whose columns are [`COLUMNS`]
///
/// # Errors
///
/// Returns an error if a column holds a value of another type than Finder
/// writes there, such as NULL, or a number where text should be, or a value
/// that is no valid file ID, domain or path. `file` may hold text, as it
/// could when sqlx read it.
pub fn read_file(row: &Row<'_>) -> Result<File, InvalidRow> {
    let unreadable = |error: rusqlite::Error| InvalidRow(error.to_string());
    let metadata = match row.get_ref(4).map_err(unreadable)? {
        ValueRef::Blob(bytes) | ValueRef::Text(bytes) => bytes.to_vec(),
        other => {
            return Err(unreadable(rusqlite::Error::InvalidColumnType(
                4,
                "file".to_owned(),
                other.data_type(),
            )));
        }
    };
    let file_id: String = row.get(0).map_err(unreadable)?;
    let domain = row.get(1).map_err(unreadable)?;
    let relative_path = row.get(2).map_err(unreadable)?;
    let flags = row.get(3).map_err(unreadable)?;

    let invalid = |what: &str, error: anyhow::Error| InvalidRow(format!("Invalid {what}: {error}"));
    Ok(File::new(
        FileId::new(&file_id).map_err(|error| invalid("FileId", error))?,
        Domain::new(domain).map_err(|error| invalid("Domain", error))?,
        RelativePath::new(relative_path).map_err(|error| invalid("RelativePath", error))?,
        FileFlags::from_bits_retain(flags),
        metadata,
    ))
}
