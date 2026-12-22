use crate::domain::entities::File;
use crate::domain::value_objects::{Domain, FileFlags, FileId, RelativePath};
use anyhow::Result;
use rusqlite::Row;
use rusqlite::types::ValueRef;

/// The columns of `Files` that [`Model::read`] reads, in its order
pub const COLUMNS: &str = r#""fileID", "domain", "relativePath", "flags", "file""#;

/// A row of `Files` in `Manifest.db`
pub struct Model {
    pub file_id: String,
    pub domain: String,
    pub relative_path: String,
    pub flags: i32,
    pub file: Vec<u8>,
}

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

impl Model {
    /// Reads `row`, whose columns are [`COLUMNS`]
    ///
    /// # Errors
    ///
    /// Returns an error if a column holds a value of another type than
    /// Finder writes there, such as NULL, or a number where text should be.
    /// `file` may hold text, as it could when sqlx read it.
    pub fn read(row: &Row<'_>) -> Result<Self, InvalidRow> {
        let invalid = |error: rusqlite::Error| InvalidRow(error.to_string());
        let file = match row.get_ref(4).map_err(invalid)? {
            ValueRef::Blob(bytes) | ValueRef::Text(bytes) => bytes.to_vec(),
            other => {
                return Err(invalid(rusqlite::Error::InvalidColumnType(
                    4,
                    "file".to_owned(),
                    other.data_type(),
                )));
            }
        };
        Ok(Self {
            file_id: row.get(0).map_err(invalid)?,
            domain: row.get(1).map_err(invalid)?,
            relative_path: row.get(2).map_err(invalid)?,
            flags: row.get(3).map_err(invalid)?,
            file,
        })
    }

    /// Converts the database model to domain `File`
    ///
    /// # Errors
    /// Returns an error if any of the value objects cannot be constructed from the raw data
    pub fn into_domain(self) -> Result<File> {
        let file_id =
            FileId::new(&self.file_id).map_err(|e| anyhow::anyhow!("Invalid FileId: {e}"))?;
        let domain =
            Domain::new(self.domain).map_err(|e| anyhow::anyhow!("Invalid Domain: {e}"))?;
        let relative_path = RelativePath::new(self.relative_path)
            .map_err(|e| anyhow::anyhow!("Invalid RelativePath: {e}"))?;
        let flags = FileFlags::from_bits_truncate(self.flags);

        Ok(File::reconstruct(
            file_id,
            domain,
            relative_path,
            flags,
            self.file,
        ))
    }
}
