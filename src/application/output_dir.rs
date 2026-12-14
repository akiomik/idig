//! The output directory of a run, kept apart from the backup it reads
//!
//! `extract` and `device pull` write below an output directory through
//! [`Root`], which follows no links below it (#198). This module adds what is
//! about the run as a whole:
//!
//! - [`Output`] says whether the output directory is a new one, or one that
//!   may exist already.
//! - [`SourceDir`] keeps `extract` from writing into the backup it reads,
//!   which the output directory may hold, or be inside.
//! - [`WrittenFiles`] refuses a file that would replace one written earlier
//!   in the same run, under a name the volume does not tell apart, and one
//!   whose destination holds something that cannot be identified.
//! - [`unused_partial_path`] and [`discard_partial`] are what `device backup`
//!   still writes its files with, by path, until it moves onto [`Root`] too.

use super::confined::{FileIdentity, Name, Root, identity_through, open_dir, partial_name};
use anyhow::{Context as _, Result};
use rustix::fs::OFlags;
use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process;

/// The output directory of `extract` or `device pull`, and whether it may
/// exist already
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Output<'path> {
    /// A new directory that idig creates, with nothing in it that was there
    /// before: the default (#200)
    ///
    /// It gets the permission bits `0700` and no access control entries,
    /// and is refused on a volume that someone else mounted (#212). That
    /// keeps it open only to you on a volume that keeps permissions, but not
    /// on others, such as FAT or exFAT.
    New(&'path Path),
    /// A directory that may exist already, as with `--into-existing`
    ///
    /// Files in it with the same names are replaced. Links on the way to it
    /// are followed, and its access control entries pass on to new files,
    /// as before 0.5.0. This keeps the gaps that #200 describes for a
    /// directory that someone else can write to, or one on the way to it.
    Existing(&'path Path),
}

impl<'path> Output<'path> {
    /// The path of the output directory, as given
    #[must_use]
    #[inline]
    pub const fn path(self) -> &'path Path {
        match self {
            Self::New(path) | Self::Existing(path) => path,
        }
    }

    /// Creates the output directory, or the directories missing on the way
    /// to it, and opens it, calling `check` with each before anything is
    /// created in it
    ///
    /// # Errors
    /// Returns an error if the directory cannot be created, opened or
    /// checked, or, for [`Output::New`], if something is already there
    #[inline]
    pub fn open(self, check: impl Fn(&Root) -> Result<()>) -> Result<Root> {
        match self {
            Self::New(path) => Root::create_new_ambient(path, check),
            Self::Existing(path) => Root::create_ambient(path, check),
        }
    }
}

/// How many temporary names to try before giving up on a file
const PARTIAL_NAME_ATTEMPTS: u32 = 100;

/// How many directories `SourceDir::ensure_outside_from` walks up, at most
///
/// No directory is nearly this deep. The limit only ends a walk that a file
/// system's `..` sends round in a circle.
const MAX_LEVELS: usize = 1 << 16;

/// Returns a temporary path next to `destination` that nothing has yet
///
/// The caller creates a new file there, so that it never writes through
/// something already there, then moves it into place or removes it with
/// [`discard_partial`]. A name that something already has, such as a link
/// that someone placed, is skipped, and the path is never `destination`
/// itself, even if that is named like a temporary file.
pub fn unused_partial_path(destination: &Path) -> Result<PathBuf> {
    let pid = process::id();
    for attempt in 0..PARTIAL_NAME_ATTEMPTS {
        let path = partial_path(destination, pid, attempt);
        if path == destination {
            continue;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "`device backup` writes by path until step 3 of #198 moves it onto `Root`"
        )]
        let checked = fs::symlink_metadata(&path);
        match checked {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(path),
            Ok(_) => {}
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to check {}", path.display()));
            }
        }
    }
    Err(anyhow::anyhow!(
        "Failed to find a free temporary name next to {}",
        destination.display()
    ))
}

/// Removes the temporary file `partial` after writing it failed with `error`
///
/// The file may hold part of the data, decrypted, so a file that cannot be
/// removed is added to the error rather than left behind silently. One being
/// written when idig is stopped is still left behind (#139).
pub fn discard_partial(partial: &Path, error: anyhow::Error) -> anyhow::Error {
    #[expect(
        clippy::disallowed_methods,
        reason = "`device backup` writes by path until step 3 of #198 moves it onto `AtomicFile`"
    )]
    let removed = fs::remove_file(partial);
    match removed {
        Ok(()) => error,
        Err(remove_error) if remove_error.kind() == ErrorKind::NotFound => error,
        Err(remove_error) => anyhow::anyhow!(
            "{error:#}; the temporary file {} could not be removed: {remove_error}",
            partial.display()
        ),
    }
}

/// The files written below an output directory in one run, by file
/// identity, with where each came from
///
/// On a volume that does not tell apart names that differ only in case or in
/// Unicode form, such as APFS by default, two such names lead to the same
/// file. The second one must not silently replace the first, so a run checks
/// each destination against the files it already wrote.
///
/// A file is identified by its name or, when reading its attributes is
/// denied, through a descriptor. Something at a destination that can be
/// identified neither way may be a file from this run, so the file meant for
/// that destination is refused. A file left there by an earlier run is then
/// refused too, which only happens where you cannot read your own files.
///
/// Known gap, deliberately left for now: on SMB shares without file IDs, the
/// inode is made up from the names along the path, so two different files can
/// share an identity and the second is reported as a collision. Comparing
/// names as well would miss real collisions on APFS. See
/// <https://github.com/akiomik/idig/issues/127>.
///
/// Another known gap: on a volume that cannot store extended attributes, such
/// as exFAT, macOS keeps a file's extended attributes in a `._name` file
/// beside it, and a rename moves that file too. macOS attaches attributes
/// such as `com.apple.provenance` to files that idig writes, so writing
/// `name` can replace an extracted file named `._name`, which no check here
/// sees. See <https://github.com/akiomik/idig/issues/154>.
#[derive(Default)]
pub struct WrittenFiles {
    sources: HashMap<FileIdentity, String>,
}

impl WrittenFiles {
    /// Records that `name` in `dir` now holds the file from `source`
    ///
    /// Call this once the file is at its final name: some file systems, such
    /// as SMB shares without file IDs, derive the inode from the name. A file
    /// that cannot be identified is not recorded, and `written_to` then
    /// refuses its name.
    pub fn record(&mut self, dir: &Root, name: &Name, source: &str) {
        if let Ok(Some(identity)) = dir.identity_of(name) {
            self.sources.insert(identity, source.to_owned());
        }
    }

    /// Returns where the file this run already wrote to `name` in `dir` came
    /// from, if it wrote one
    ///
    /// # Errors
    /// Returns an error if something at `name` cannot be identified, so that
    /// it may be a file this run wrote
    pub fn written_to(&self, dir: &Root, name: &Name) -> Result<Option<&str>> {
        let identity = dir.identity_of(name).with_context(|| {
            format!(
                "Failed to check whether {} holds a file written earlier in this run",
                dir.path_of(name).display()
            )
        })?;
        Ok(identity.and_then(|identity| self.sources.get(&identity).map(String::as_str)))
    }
}

/// The directory that a run reads from, which nothing is written into
///
/// `extract` can be told to write into a folder that holds the backup it
/// reads, or into the backup itself. A path from a crafted backup, or one
/// that happens to match, could then replace one of the backup's own files
/// (#159). The directory is identified by device and inode, so every path
/// that leads to it is recognized, whatever the case or Unicode form of its
/// names, or the links on the way.
///
/// Known gap: a firmlink, such as `/Users` or `/usr/local`, leads from the
/// system volume into the middle of the data volume, and `..` leads back to
/// the system volume. The data volume's directories that it skips, such as
/// `/System/Volumes/Data` or `/System/Volumes/Data/usr`, are not seen above
/// an output directory below it. Only an administrator can make one of them
/// a backup. Nor is a backup on a network share seen through another mount
/// of that share, which gives its files another device number (#167).
#[derive(Debug)]
pub struct SourceDir {
    path: PathBuf,
    /// `None` if its attributes cannot be read, even through a descriptor.
    /// Any directory whose attributes cannot be read may then be it.
    identity: Option<FileIdentity>,
}

impl SourceDir {
    /// Returns the directory open as `dir`, whose path is `path`
    ///
    /// This is the directory that was opened to read the backup, so the
    /// check is of the backup that is read, even if a link on the way to
    /// `path` changes afterwards.
    ///
    /// # Errors
    /// Returns an error if its attributes cannot be read through `dir` for
    /// a reason other than a denial
    pub fn through(dir: BorrowedFd<'_>, path: &Path) -> Result<Self> {
        let identity =
            identity_through(dir).with_context(|| format!("Failed to check {}", path.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
            identity,
        })
    }

    /// Returns the directory `dir`, following links
    #[cfg(test)]
    pub fn new(dir: &Path) -> Result<Self> {
        use rustix::fs::CWD;
        let opened = open_dir(CWD, dir, OFlags::empty()).map_err(io::Error::from)?;
        Self::through(opened.as_fd(), dir)
    }

    /// Creates the output directory `output` and its missing parents,
    /// without creating anything inside this directory, and opens it
    ///
    /// Links in the existing part of the path are followed, as it is your
    /// choice. The longest part of it that exists is checked once it is
    /// opened, and each missing directory once it is created through the one
    /// above it, before anything is created in it (see [`Output::open`]).
    ///
    /// # Errors
    /// Returns an error if `output` is this directory or inside it, or if it
    /// cannot be created, checked or opened
    pub fn create_output_dir(&self, output: Output<'_>) -> Result<Root> {
        output.open(|dir| {
            let opened = dir
                .as_fd()
                .try_clone_to_owned()
                .with_context(|| format!("Failed to check {}", dir.path().display()))?;
            self.ensure_outside_from(opened, output.path())
        })
    }

    /// Fails if `dir`, a directory below the output directory, may be this
    /// directory, so that nothing is created or written in it
    ///
    /// As in `ensure_outside_from`, a directory whose attributes cannot be read
    /// through its descriptor is passed over: it is not this one, whose
    /// attributes were read in the same way. If this one's could not be, it
    /// may be this one, and is refused.
    ///
    /// # Errors
    /// Returns an error if `dir` is or may be this directory, or its
    /// attributes cannot be read for a reason other than a denial
    pub fn ensure_not(&self, dir: &Root) -> Result<()> {
        let identity = dir
            .identity()
            .with_context(|| format!("Failed to check {}", dir.path().display()))?;
        match (self.identity, identity) {
            (Some(source), Some(found)) if source == found => Err(anyhow::anyhow!(
                "Refusing to write into the backup being read: {}",
                dir.path().display()
            )),
            (None, None) => Err(anyhow::anyhow!(
                "Failed to check whether {} is the backup being read: it denies reading its \
                 attributes, like the backup",
                dir.path().display()
            )),
            _ => Ok(()),
        }
    }

    /// Fails if the directory open as `current`, or a directory above it, is
    /// this directory
    ///
    /// The directories above are opened one at a time through `..`, which the
    /// system resolves from where each really is, after any links. No path is
    /// built, so none becomes too long, and the current directory's own path
    /// is never needed.
    ///
    /// A directory opened only to search it, as it cannot be read, may also
    /// deny reading its attributes. It is passed over: it is not this one,
    /// whose attributes were read in the same way. If this one's could not
    /// be, it may be this one, and `output_dir` is refused. Nothing above a
    /// directory that cannot be searched can be reached, so whether
    /// `output_dir` is inside this directory is then not known, and it is
    /// refused.
    fn ensure_outside_from(&self, mut current: OwnedFd, output_dir: &Path) -> Result<()> {
        let unknown = || {
            format!(
                "Failed to check whether {} is inside the backup being read",
                output_dir.display()
            )
        };
        let mut below = None;
        for _ in 0..MAX_LEVELS {
            match identity_through(&current).with_context(unknown)? {
                Some(identity) => {
                    if Some(identity) == self.identity {
                        anyhow::bail!(
                            "Refusing to extract into the backup being read: {} is {} or inside it",
                            output_dir.display(),
                            self.path.display()
                        );
                    }
                    // The root is its own parent.
                    if below == Some(identity) {
                        return Ok(());
                    }
                    below = Some(identity);
                }
                None if self.identity.is_some() => below = None,
                None => {
                    anyhow::bail!(
                        "{}: a directory there, like the backup, denies reading its attributes",
                        unknown()
                    );
                }
            }
            current = open_dir(&current, "..", OFlags::empty())
                .map_err(io::Error::from)
                .with_context(unknown)?;
        }
        Err(anyhow::anyhow!(unknown()))
    }
}

/// Returns a temporary path next to `destination`, unique to process `pid`
/// and `attempt`
///
/// The name is short, so it fits in any directory. It can be longer than the
/// destination's name, though, and a path within about 20 bytes of macOS's
/// 1024-byte limit then becomes too long (#142).
pub fn partial_path(destination: &Path, pid: u32, attempt: u32) -> PathBuf {
    destination.with_file_name(partial_name(pid, attempt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_fs::TempDir;
    use pretty_assertions::assert_eq;

    /// An output directory that cannot be created is reported as such, and
    /// one that cannot be checked, such as a broken link, is not taken for
    /// a directory outside the backup (#159)
    #[cfg(unix)]
    #[test]
    fn test_create_output_dir_reports_what_fails() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let temp = TempDir::new()?;
        let backup = temp.path().join("backup");
        fs::create_dir(&backup)?;
        let source = SourceDir::new(&backup)?;
        let read_only = temp.path().join("read-only");
        fs::create_dir(&read_only)?;
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o500))?;
        let broken = temp.path().join("broken");
        symlink(temp.path().join("missing"), &broken)?;
        let file = temp.path().join("file");
        fs::write(&file, "")?;

        let unwritable = source.create_output_dir(Output::Existing(&read_only.join("new")));
        let unresolved = source.create_output_dir(Output::Existing(&broken));
        let not_a_dir = source.create_output_dir(Output::Existing(&file));
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o700))?;

        let unwritable = unwritable.err().map(|error| format!("{error:#}"));
        assert!(
            unwritable
                .as_deref()
                .is_some_and(|error| error.starts_with("Failed to create output directory")),
            "{unwritable:?}"
        );
        let unresolved = unresolved.err().map(|error| format!("{error:#}"));
        assert_eq!(
            unresolved,
            Some(format!(
                "Failed to check {}: No such file or directory (os error 2)",
                broken.display()
            ))
        );
        assert_eq!(
            not_a_dir.err().map(|error| format!("{error:#}")),
            Some(format!(
                "Failed to create output directory: {}: something other than a directory is \
                 there",
                file.display()
            ))
        );
        Ok(())
    }

    /// An output directory with a long path, near the limit on a path's
    /// length, is checked, created and opened (#159)
    #[test]
    fn test_create_output_dir_accepts_a_long_path() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = temp.path().join("backup");
        fs::create_dir(&backup)?;
        let source = SourceDir::new(&backup)?;
        // macOS allows 1023 bytes. Each level adds 26 bytes, and the new
        // directory 4 more.
        let mut long = fs::canonicalize(temp.path())?;
        while long.as_os_str().len() <= 1000 - 26 {
            long.push("abcdefghijklmnopqrstuvwxy");
        }
        fs::create_dir_all(&long)?;

        let existing = source.create_output_dir(Output::Existing(&long))?;
        let new = source.create_output_dir(Output::Existing(&long.join("new")))?;

        assert!(long.join("new").is_dir());
        assert_eq!(existing.path(), long);
        assert_eq!(new.path(), long.join("new"));
        Ok(())
    }

    /// The directory that is opened is the one that was checked: one that
    /// leads into the backup is refused even when it is opened, not only on
    /// the way to it
    #[cfg(unix)]
    #[test]
    fn test_create_output_dir_checks_what_it_opens() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new()?;
        let backup = temp.path().join("backup");
        fs::create_dir(&backup)?;
        let source = SourceDir::new(&backup)?;
        let link = temp.path().join("link");
        symlink(&backup, &link)?;

        let result = source.create_output_dir(Output::Existing(&link));

        assert_eq!(
            result.err().map(|error| format!("{error:#}")),
            Some(format!(
                "Refusing to extract into the backup being read: {} is {} or inside it",
                link.display(),
                backup.display()
            ))
        );
        Ok(())
    }

    /// A directory below the output directory is refused where it is the
    /// backup, and allowed elsewhere
    /// A new output directory inside the backup, or through a link to it,
    /// is refused before anything is created in the backup (#159)
    #[test]
    fn test_create_output_dir_refuses_a_new_one_inside_the_backup() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new()?;
        let backup = temp.path().join("backup");
        fs::create_dir(&backup)?;
        let source = SourceDir::new(&backup)?;
        symlink(&backup, temp.path().join("link"))?;

        for output in [backup.join("new"), temp.path().join("link/new/sub")] {
            let result = source.create_output_dir(Output::New(&output));

            assert_eq!(
                result.err().map(|error| format!("{error:#}")),
                Some(format!(
                    "Refusing to extract into the backup being read: {} is {} or inside it",
                    output.display(),
                    backup.display()
                ))
            );
        }
        assert_eq!(fs::read_dir(&backup)?.count(), 0);
        let outside = source.create_output_dir(Output::New(&temp.path().join("out")))?;
        assert_eq!(outside.path(), temp.path().join("out"));
        Ok(())
    }

    #[test]
    fn test_ensure_not_refuses_the_backup() -> Result<()> {
        let temp = TempDir::new()?;
        let backup = temp.path().join("backup");
        fs::create_dir(&backup)?;
        let other = temp.path().join("other");
        fs::create_dir(&other)?;
        let source = SourceDir::new(&backup)?;

        let refused = source.ensure_not(&Root::open_ambient(&backup)?);
        let allowed = source.ensure_not(&Root::open_ambient(&other)?);

        assert_eq!(
            refused.err().map(|error| format!("{error:#}")),
            Some(format!(
                "Refusing to write into the backup being read: {}",
                backup.display()
            ))
        );
        assert!(allowed.is_ok(), "{allowed:?}");
        Ok(())
    }

    /// Where neither the backup nor a directory below the output directory
    /// can be identified, the directory may be the backup, and is refused.
    /// One that can be identified is not the backup, which cannot be.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_ensure_not_refuses_what_may_be_the_backup() -> Result<()> {
        use crate::application::test_acl::{Denials, deny};
        let temp = TempDir::new()?;
        let backup = temp.path().join("backup");
        fs::create_dir(&backup)?;
        let hidden = temp.path().join("hidden");
        fs::create_dir(&hidden)?;
        let other = temp.path().join("other");
        fs::create_dir(&other)?;
        let denials = Denials(temp.path());
        deny(&backup, "list,readattr")?;
        deny(&hidden, "list,readattr")?;

        let checked = SourceDir::new(&backup).and_then(|source| {
            Ok((
                source.identity,
                source.ensure_not(&Root::open_ambient(&hidden)?),
                source.ensure_not(&Root::open_ambient(&other)?),
            ))
        });
        drop(denials);

        let (identity, unknown, allowed) = checked?;
        assert_eq!(identity, None);
        assert_eq!(
            unknown.err().map(|error| format!("{error:#}")),
            Some(format!(
                "Failed to check whether {} is the backup being read: it denies reading its \
                 attributes, like the backup",
                hidden.display()
            ))
        );
        assert!(allowed.is_ok(), "{allowed:?}");
        Ok(())
    }

    /// An output directory below one that denies reading its attributes, or
    /// listing it as well, is refused inside the backup and allowed outside
    /// it, however long its path (#159)
    #[cfg(target_os = "macos")]
    #[test]
    fn test_create_output_dir_below_a_directory_whose_attributes_are_denied() -> Result<()> {
        use crate::application::test_acl::{Denials, deny};
        let temp = TempDir::new()?;
        let root = fs::canonicalize(temp.path())?;
        let backup = root.join("backup");
        fs::create_dir_all(backup.join("denied").join("existing"))?;
        fs::create_dir_all(backup.join("hidden").join("existing"))?;
        let source = SourceDir::new(&backup)?;
        // Each level adds 26 bytes, and the new directory 4 more.
        let mut long = root.join("denied");
        while long.as_os_str().len() <= 1000 - 26 {
            long.push("abcdefghijklmnopqrstuvwxy");
        }
        fs::create_dir_all(&long)?;
        fs::create_dir_all(root.join("hidden").join("existing"))?;
        let denials = Denials(temp.path());
        for dir in [&backup, &root] {
            deny(&dir.join("denied"), "readattr")?;
            deny(&dir.join("hidden"), "list,readattr")?;
        }

        let inside = [
            backup.join("denied").join("existing"),
            backup.join("denied").join("new"),
            backup.join("hidden").join("existing"),
            backup.join("hidden").join("new"),
        ];
        let refused =
            inside.map(|output| (source.create_output_dir(Output::Existing(&output)), output));
        let outside = [
            long.clone(),
            long.join("new"),
            root.join("hidden").join("existing"),
            root.join("hidden").join("new"),
        ];
        let allowed =
            outside.map(|output| (source.create_output_dir(Output::Existing(&output)), output));
        drop(denials);

        for (result, output) in refused {
            assert_eq!(
                result.err().map(|error| format!("{error:#}")),
                Some(format!(
                    "Refusing to extract into the backup being read: {} is {} or inside it",
                    output.display(),
                    backup.display()
                ))
            );
        }
        assert!(!backup.join("denied").join("new").exists());
        assert!(!backup.join("hidden").join("new").exists());
        for (result, output) in allowed {
            assert!(result.is_ok(), "{}: {result:?}", output.display());
            assert!(output.is_dir(), "{}", output.display());
        }
        Ok(())
    }

    /// A backup that denies reading its attributes by its path is still
    /// identified, through a descriptor, and an output directory inside it
    /// is refused (#159)
    #[cfg(target_os = "macos")]
    #[test]
    fn test_source_dir_whose_attributes_are_denied() -> Result<()> {
        use crate::application::test_acl::{Denials, deny};
        let temp = TempDir::new()?;
        let backup = temp.path().join("backup");
        fs::create_dir(&backup)?;
        let denials = Denials(temp.path());
        deny(&backup, "readattr")?;

        let source = SourceDir::new(&backup);
        let inside = source.as_ref().map(|source| {
            source
                .create_output_dir(Output::Existing(&backup.join("new")))
                .map(|_| ())
        });
        let outside = source.as_ref().map(|source| {
            source
                .create_output_dir(Output::Existing(&temp.path().join("out")))
                .map(|_| ())
        });
        drop(denials);

        assert_eq!(
            inside
                .map_err(|error| format!("{error:#}"))
                .map(|result| result.err().map(|error| format!("{error:#}"))),
            Ok(Some(format!(
                "Refusing to extract into the backup being read: {} is {} or inside it",
                backup.join("new").display(),
                backup.display()
            )))
        );
        assert!(!backup.join("new").exists());
        assert!(matches!(outside, Ok(Ok(()))), "{outside:?}");
        Ok(())
    }

    /// A backup that denies listing it and reading its attributes cannot be
    /// identified, but its files can still be read by name. An output
    /// directory outside it is allowed, and one that may be inside it, as a
    /// directory on the way cannot be identified either, is refused (#159)
    #[cfg(target_os = "macos")]
    #[test]
    fn test_source_dir_that_cannot_be_identified() -> Result<()> {
        use crate::application::test_acl::{Denials, deny};
        let temp = TempDir::new()?;
        let backup = temp.path().join("backup");
        fs::create_dir(&backup)?;
        let hidden = temp.path().join("hidden");
        fs::create_dir_all(hidden.join("existing"))?;
        let denials = Denials(temp.path());
        deny(&backup, "list,readattr")?;
        deny(&hidden, "list,readattr")?;

        let source = SourceDir::new(&backup)?;
        let outside = source.create_output_dir(Output::Existing(&temp.path().join("out")));
        let results = [backup.join("new"), hidden.join("existing")]
            .map(|output| (source.create_output_dir(Output::Existing(&output)), output));
        drop(denials);

        assert_eq!(source.identity, None);
        assert!(outside.is_ok(), "{outside:?}");
        for (result, output) in results {
            assert_eq!(
                result.err().map(|error| format!("{error:#}")),
                Some(format!(
                    "Failed to check whether {} is inside the backup being read: a directory \
                     there, like the backup, denies reading its attributes",
                    output.display()
                ))
            );
        }
        assert!(!backup.join("new").exists());
        Ok(())
    }

    #[test]
    fn test_partial_path() {
        assert_eq!(
            partial_path(Path::new("/tmp/out/DCIM/IMG_0001.HEIC"), 42, 3),
            PathBuf::from("/tmp/out/DCIM/.idig-partial-42-3")
        );
    }

    /// A temporary name that something already has, such as a link that
    /// someone placed, is skipped rather than written through
    #[cfg(unix)]
    #[test]
    fn test_unused_partial_path_skips_taken_names() -> Result<()> {
        use std::os::unix::fs::symlink;
        let output = TempDir::new()?;
        let destination = output.path().join("x");
        let pid = process::id();
        symlink("/nonexistent", partial_path(&destination, pid, 0))?;
        fs::create_dir(partial_path(&destination, pid, 1))?;

        assert_eq!(
            unused_partial_path(&destination)?,
            partial_path(&destination, pid, 2)
        );
        Ok(())
    }

    /// A file may be named like a temporary file; its temporary file must
    /// still be another one
    #[test]
    fn test_unused_partial_path_is_never_the_destination() -> Result<()> {
        let output = TempDir::new()?;
        let destination = partial_path(&output.path().join("x"), process::id(), 0);

        let partial = unused_partial_path(&destination)?;

        assert_ne!(partial, destination);
        Ok(())
    }

    /// A temporary name that cannot be checked is reported, not taken
    #[cfg(unix)]
    #[test]
    fn test_unused_partial_path_reports_a_failed_check() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let output = TempDir::new()?;
        // Without search permission, nothing in it can be checked.
        let unsearchable = output.path().join("unsearchable");
        fs::create_dir(&unsearchable)?;
        fs::set_permissions(&unsearchable, fs::Permissions::from_mode(0o600))?;

        let partial = unused_partial_path(&unsearchable.join("file"));
        fs::set_permissions(&unsearchable, fs::Permissions::from_mode(0o700))?;

        let partial = partial.err().map(|error| format!("{error:#}"));
        assert!(
            partial
                .as_deref()
                .is_some_and(|error| error.starts_with("Failed to check")),
            "{partial:?}"
        );
        Ok(())
    }

    /// A temporary file that cannot be removed is reported, as it may hold
    /// part of a file, for example decrypted data
    #[cfg(unix)]
    #[test]
    fn test_discard_partial_reports_a_file_it_cannot_remove() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let output = TempDir::new()?;
        let partial = unused_partial_path(&output.path().join("x"))?;
        fs::write(&partial, "part of the data")?;
        fs::set_permissions(output.path(), fs::Permissions::from_mode(0o500))?;

        let kept = discard_partial(&partial, anyhow::anyhow!("copy failed"));
        fs::set_permissions(output.path(), fs::Permissions::from_mode(0o700))?;
        let removed = discard_partial(&partial, anyhow::anyhow!("copy failed"));

        let kept = format!("{kept:#}");
        assert!(kept.starts_with("copy failed"), "{kept}");
        assert!(kept.contains("could not be removed"), "{kept}");
        assert!(kept.contains(".idig-partial-"), "{kept}");
        assert_eq!(format!("{removed:#}"), "copy failed");
        assert!(!partial.exists());
        // A file that is already gone needs no mention.
        let gone = discard_partial(&partial, anyhow::anyhow!("copy failed"));
        assert_eq!(format!("{gone:#}"), "copy failed");
        Ok(())
    }
}
