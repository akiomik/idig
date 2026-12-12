use sea_orm::{Database, DatabaseConnection as SeaOrmConnection, DbErr};
use std::fs::File;
use std::io::{self, ErrorKind, Read as _};
use std::path::Path;

/// The first 16 bytes of every `SQLite` 3 database file
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

pub struct DatabaseConnection {
    connection: SeaOrmConnection,
}

impl DatabaseConnection {
    /// Creates a new database connection
    ///
    /// # Errors
    ///
    /// Returns an error if the database connection fails
    #[inline]
    pub async fn new(database_url: &str) -> Result<Self, DbErr> {
        let connection = Database::connect(database_url).await?;
        Ok(Self { connection })
    }

    /// Returns whether the file at `path` starts with the `SQLite` 3 header
    ///
    /// An encrypted backup's `Manifest.db` does not, while a decrypted one does.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened or read
    #[inline]
    pub fn has_sqlite_header(path: &Path) -> io::Result<bool> {
        let mut header = [0_u8; 16];
        match File::open(path)?.read_exact(&mut header) {
            Ok(()) => Ok(&header == SQLITE_HEADER),
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(false),
            Err(error) => Err(error),
        }
    }

    #[cfg(test)]
    #[must_use]
    #[inline]
    pub const fn new_from_connection(connection: SeaOrmConnection) -> Self {
        Self { connection }
    }

    #[must_use]
    #[inline]
    pub const fn get_connection(&self) -> &SeaOrmConnection {
        &self.connection
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_fs::TempDir;
    use assert_fs::prelude::*;

    #[test]
    fn test_has_sqlite_header() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let plaintext = dir.child("plain.db");
        plaintext.write_binary(b"SQLite format 3\0rest of the page")?;
        let encrypted = dir.child("encrypted.db");
        encrypted.write_binary(&[
            0x17, 0xd5, 0xd8, 0xa7, 0xf4, 0xb2, 0x94, 0x7e, 0x21, 0x11, 0xb4, 0xab, 0x29, 0xbd,
            0xaa, 0x92, 0x00,
        ])?;
        let short = dir.child("short.db");
        short.write_binary(b"SQLite")?;

        assert!(DatabaseConnection::has_sqlite_header(plaintext.path())?);
        assert!(!DatabaseConnection::has_sqlite_header(encrypted.path())?);
        assert!(!DatabaseConnection::has_sqlite_header(short.path())?);
        assert!(DatabaseConnection::has_sqlite_header(&dir.path().join("missing.db")).is_err());
        Ok(())
    }
}
