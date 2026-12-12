use sea_orm::sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sea_orm::{DatabaseConnection as SeaOrmConnection, DbErr, RuntimeErr, SqlxSqliteConnector};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::Path;

/// The first 16 bytes of every `SQLite` 3 database file
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

pub struct DatabaseConnection {
    connection: SeaOrmConnection,
}

impl DatabaseConnection {
    /// Opens the `SQLite` database at `path`
    ///
    /// The path is passed as a file name rather than in a `sqlite://` URL, so
    /// characters such as `?`, `#` and `%` in folder names need no escaping.
    ///
    /// # Errors
    ///
    /// Returns an error if the database cannot be opened
    #[inline]
    pub async fn open(path: &Path) -> Result<Self, DbErr> {
        let options = SqliteConnectOptions::new().filename(path);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(|error| DbErr::Conn(RuntimeErr::SqlxError(error)))?;
        Ok(Self {
            connection: SqlxSqliteConnector::from_sqlx_sqlite_pool(pool),
        })
    }

    /// Returns whether `path` is a regular file long enough to hold the
    /// `SQLite` 3 header that does not start with it
    ///
    /// An encrypted backup's `Manifest.db` is such a file, while a decrypted
    /// one starts with the header. Anything that cannot be checked, such as a
    /// missing, short, or non-regular file, gives `false`, so that opening the
    /// database reports the actual problem. Non-regular files are not opened,
    /// because opening a pipe can block.
    #[must_use]
    #[inline]
    pub fn has_non_sqlite_header(path: &Path) -> bool {
        if !fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
            return false;
        }
        let mut header = [0_u8; 16];
        File::open(path)
            .and_then(|mut file| file.read_exact(&mut header))
            .is_ok_and(|()| &header != SQLITE_HEADER)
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
    use sea_orm::Database;
    use std::process::Command;

    #[tokio::test]
    async fn test_open_accepts_any_file_name() -> anyhow::Result<()> {
        use anyhow::Context as _;
        use sea_orm::{ConnectionTrait as _, DbBackend, Statement};
        let dir = TempDir::new()?;
        let original = dir.child("original.db");
        let setup =
            Database::connect(format!("sqlite://{}?mode=rwc", original.path().display())).await?;
        setup
            .execute_unprepared(
                "CREATE TABLE marker (name TEXT); INSERT INTO marker VALUES ('found');",
            )
            .await?;
        setup.close().await?;

        // Characters with a meaning in URLs, as in a backup folder's name
        for name in ["iPhone?old", "iPhone%41", "iPhone#1", "iPhone 2"] {
            let path = dir.child(name).child("Manifest.db");
            dir.child(name).create_dir_all()?;
            fs::copy(original.path(), path.path())?;

            let connection = DatabaseConnection::open(path.path()).await?;
            let row = connection
                .get_connection()
                .query_one(Statement::from_string(
                    DbBackend::Sqlite,
                    "SELECT name FROM marker",
                ))
                .await?
                .context("no row")?;

            assert_eq!(row.try_get::<String>("", "name")?, "found", "{name}");
        }
        Ok(())
    }

    #[test]
    fn test_has_non_sqlite_header() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let plaintext = dir.child("plain.db");
        plaintext.write_binary(b"SQLite format 3\0rest of the page")?;
        let encrypted = dir.child("encrypted.db");
        encrypted.write_binary(&[
            0x17, 0xd5, 0xd8, 0xa7, 0xf4, 0xb2, 0x94, 0x7e, 0x21, 0x11, 0xb4, 0xab, 0x29, 0xbd,
            0xaa, 0x92, 0x00,
        ])?;

        assert!(!DatabaseConnection::has_non_sqlite_header(plaintext.path()));
        assert!(DatabaseConnection::has_non_sqlite_header(encrypted.path()));
        Ok(())
    }

    #[test]
    fn test_has_non_sqlite_header_is_inconclusive_for_incomplete_files() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let empty = dir.child("empty.db");
        empty.touch()?;
        let short = dir.child("short.db");
        short.write_binary(&[0x17, 0xd5, 0xd8])?;
        let directory = dir.child("directory.db");
        directory.create_dir_all()?;

        for path in [
            empty.path(),
            short.path(),
            directory.path(),
            &dir.path().join("missing.db"),
        ] {
            assert!(
                !DatabaseConnection::has_non_sqlite_header(path),
                "{}",
                path.display()
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_has_non_sqlite_header_does_not_open_pipes() -> anyhow::Result<()> {
        let dir = TempDir::new()?;
        let pipe = dir.path().join("pipe.db");
        assert!(Command::new("mkfifo").arg(&pipe).status()?.success());

        // Opening a pipe without a writer would block forever.
        assert!(!DatabaseConnection::has_non_sqlite_header(&pipe));
        Ok(())
    }
}
