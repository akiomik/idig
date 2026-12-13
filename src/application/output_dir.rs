//! Writing files below an output directory without following links in it
//!
//! `extract` and `device pull` write files at paths that a backup or a device
//! chose. An output directory may be reused, or overlap the backup, so it may
//! hold symbolic links or hard links that someone else placed there. These
//! helpers keep the writes inside it:
//!
//! - Directories are created one at a time, and a symbolic link below the
//!   output directory is refused rather than followed. So is the backup that
//!   `extract` reads, when the output directory holds it.
//! - Each file is written to a new file at a temporary name next to its
//!   destination, which is then moved into place. A link or hard link at the
//!   destination is replaced, not written through, and a failed write keeps
//!   an earlier copy.
//! - A file that would replace one written earlier in the same run, under a
//!   name the volume does not tell apart, is refused, and so is one whose
//!   destination holds something that cannot be identified.

use anyhow::{Context as _, Result};
use rustix::fs::{CWD, Mode, OFlags, openat};
use rustix::io::Errno;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process;

/// How many temporary names to try before giving up on a file
const PARTIAL_NAME_ATTEMPTS: u32 = 100;

/// How many directories `SourceDir::ensure_outside` walks up, at most
///
/// No directory is nearly this deep. The limit only ends a walk that a file
/// system's `..` sends round in a circle.
const MAX_LEVELS: usize = 1 << 16;

/// How `open_dir` opens a directory: for reading, so that its attributes can
/// be read through the descriptor even if an access control list denies
/// reading them by its path
const READ_DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);

/// How `open_dir` opens a directory that cannot be read, only searched
#[cfg(target_os = "macos")]
const SEARCH_DIR_FLAGS: OFlags =
    OFlags::from_bits_retain((libc::O_SEARCH | libc::O_CLOEXEC).cast_unsigned());

/// How `open_dir` opens a directory that cannot be read, only searched
#[cfg(not(target_os = "macos"))]
const SEARCH_DIR_FLAGS: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);

/// How `FileIdentity::of` and `narrow_permissions` open a file: without
/// following a link, and without waiting for a writer to open a pipe
const IDENTITY_OPEN_FLAGS: libc::c_int = libc::O_NOFOLLOW | libc::O_NONBLOCK;

/// Creates `dir` and its missing parents below `output_dir`, one at a time
///
/// Symbolic links below `output_dir` are refused rather than followed, so a
/// link placed in a reused output directory cannot redirect writes outside
/// it. `output_dir` itself may be a link. A directory whose attributes cannot
/// be read, for example because an access control list denies it, is refused
/// too: whether it is a link cannot be checked. With `source`, so is that
/// directory, so that nothing is created or written inside it.
pub fn create_dirs_below(output_dir: &Path, dir: &Path, source: Option<&SourceDir>) -> Result<()> {
    let relative = dir
        .strip_prefix(output_dir)
        .with_context(|| format!("{} is outside {}", dir.display(), output_dir.display()))?;
    let mut current = output_dir.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => ensure_writable_dir(&current, &metadata, source)?,
            Err(error) if error.kind() == ErrorKind::NotFound => match fs::create_dir(&current) {
                Ok(()) => {}
                // Another run into the same output created it in the meantime.
                Err(create_error) if create_error.kind() == ErrorKind::AlreadyExists => {
                    let metadata = fs::symlink_metadata(&current)
                        .with_context(|| format!("Failed to check {}", current.display()))?;
                    ensure_writable_dir(&current, &metadata, source)?;
                }
                Err(create_error) => {
                    return Err(create_error).with_context(|| {
                        format!("Failed to create directory: {}", current.display())
                    });
                }
            },
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to check {}", current.display()));
            }
        }
    }
    Ok(())
}

/// Fails unless `metadata`, read without following links, is a directory's,
/// and that directory is not `source`
fn ensure_writable_dir(
    path: &Path,
    metadata: &fs::Metadata,
    source: Option<&SourceDir>,
) -> Result<()> {
    ensure_real_dir(path, metadata)?;
    if source.is_some_and(|source| source.identity == Some(FileIdentity::from_metadata(metadata))) {
        anyhow::bail!(
            "Refusing to write into the backup being read: {}",
            path.display()
        );
    }
    Ok(())
}

/// Fails unless `metadata`, read without following links, is a directory's
fn ensure_real_dir(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    if metadata.file_type().is_symlink() {
        anyhow::bail!(
            "Refusing to follow a symbolic link in the output directory: {}",
            path.display()
        );
    }
    if !metadata.is_dir() {
        anyhow::bail!("Not a directory: {}", path.display());
    }
    Ok(())
}

/// Returns a temporary path next to `destination` that nothing has yet
///
/// The caller creates a new file there, so that it never writes through
/// something already there, then moves it into place with
/// [`move_into_place`] or removes it with [`discard_partial`]. A name that
/// something already has, such as a link that someone placed, is skipped,
/// and the path is never `destination` itself, even if that is named like a
/// temporary file.
pub fn unused_partial_path(destination: &Path) -> Result<PathBuf> {
    let pid = process::id();
    for attempt in 0..PARTIAL_NAME_ATTEMPTS {
        let path = partial_path(destination, pid, attempt);
        if path == destination {
            continue;
        }
        match fs::symlink_metadata(&path) {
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

/// Moves the finished temporary file `partial` to `destination`
///
/// The writer created `partial` as a regular file, so anything else there
/// was swapped in, and is refused where its type can be read. `rename` replaces a symbolic link or hard
/// link at `destination` instead of following it. If `destination` is a
/// regular file, the new file gets at most its permissions: an earlier copy
/// that its owner made private stays private, as it did when files were
/// written in place.
///
/// This is best effort, like the collision checks of `device pull`. If the
/// attributes of `destination` cannot be read, for example because an access
/// control list denies it, the new file keeps its own permissions. If those
/// of `partial` cannot be read by its path, they are read and narrowed
/// through a descriptor where that is allowed, which also refuses a link or
/// anything else that is not a regular file. Where it is not, the new file
/// keeps its own permissions, as before, and its type is unknown, so it is
/// moved whatever it is, also as before. Only someone who can write to the
/// output directory can put such an entry there, and they could as well
/// swap in anything just before the rename, which is done by path (#161).
///
/// # Errors
/// Returns an error if `partial` is not a regular file, if its permissions,
/// read by its path, need narrowing and that fails (see
/// [`narrow_permissions`]), or if it cannot be moved
pub fn move_into_place(partial: &Path, destination: &Path) -> Result<()> {
    let new = fs::symlink_metadata(partial).ok();
    if let Some(new) = &new {
        anyhow::ensure!(
            new.is_file(),
            "{} is no longer a regular file",
            partial.display()
        );
    }
    if let Ok(earlier) = fs::symlink_metadata(destination)
        && earlier.is_file()
    {
        let allowed = earlier.permissions().mode();
        let fits = new.as_ref().is_some_and(|new| {
            let mode = new.permissions().mode() & 0o7777;
            mode & allowed == mode
        });
        if !fits {
            let narrowed = narrow_permissions(partial, allowed)?;
            // Where its mode was read by path and needs narrowing, it is not
            // moved, rather than replace a private file with one that others
            // can read. Where it is unknown, it is moved as it is, as before.
            anyhow::ensure!(
                narrowed || new.is_none(),
                "Failed to narrow the permissions of {}: it can be opened neither for \
                 reading nor for writing (#187)",
                partial.display()
            );
        }
    }
    fs::rename(partial, destination)
        .with_context(|| format!("Failed to move {} into place", destination.display()))
}

/// Removes the permission bits of `partial` that `allowed` does not have
///
/// The mode is read again and set through one descriptor, opened without
/// following a link. Where another account can write to the output
/// directory, it may swap `partial` between the steps, but whatever is there
/// then only loses bits, and a link is refused (#183).
///
/// Returns `false`, changing nothing, if the attributes cannot be read
/// through a descriptor: the file can be opened neither for reading nor for
/// writing, as with a umask that leaves its owner no access, or an access
/// control list denies them. Narrowing through the descriptor that wrote the
/// file would avoid this (#187).
///
/// # Errors
/// Returns an error if `partial` is a link or not a regular file, or if it
/// cannot be opened or its permissions set for another reason
fn narrow_permissions(partial: &Path, allowed: u32) -> Result<bool> {
    let file = match open_without_following(partial) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::PermissionDenied => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Failed to open {} to set its permissions",
                    partial.display()
                )
            });
        }
    };
    let Ok(metadata) = file.metadata() else {
        return Ok(false);
    };
    anyhow::ensure!(
        metadata.is_file(),
        "{} is no longer a regular file",
        partial.display()
    );
    let mode = metadata.permissions().mode() & 0o7777;
    let narrowed = mode & allowed;
    if narrowed != mode {
        file.set_permissions(fs::Permissions::from_mode(narrowed))
            .with_context(|| format!("Failed to set permissions on {}", partial.display()))?;
    }
    Ok(true)
}

/// Opens the file at `path` without following a link, for reading, or for
/// writing if reading is denied
///
/// Through either, its owner can read and set its permissions, whatever its
/// mode allows. Neither truncates it.
fn open_without_following(path: &Path) -> io::Result<File> {
    let open = |options: &mut OpenOptions| {
        #[expect(
            clippy::disallowed_methods,
            reason = "`IDENTITY_OPEN_FLAGS` include `O_NOFOLLOW`"
        )]
        let opened = options.custom_flags(IDENTITY_OPEN_FLAGS).open(path);
        opened
    };
    open(OpenOptions::new().read(true)).or_else(|error| {
        if error.kind() == ErrorKind::PermissionDenied {
            open(OpenOptions::new().write(true))
        } else {
            Err(error)
        }
    })
}

/// Removes the temporary file `partial` after writing it failed with `error`
///
/// The file may hold part of the data, decrypted, so a file that cannot be
/// removed is added to the error rather than left behind silently. One being
/// written when idig is stopped is still left behind (#139).
pub fn discard_partial(partial: &Path, error: anyhow::Error) -> anyhow::Error {
    match fs::remove_file(partial) {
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
/// A file is identified by its path or, when reading its attributes is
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
    /// Records that `local` now holds the file from `source`
    ///
    /// Call this once the file is at its final name: some file systems, such
    /// as SMB shares without file IDs, derive the inode from the name. A file
    /// that cannot be identified is not recorded, and `written_to` then
    /// refuses its path.
    pub fn record(&mut self, local: &Path, source: &str) {
        if let Ok(Some(identity)) = FileIdentity::of(local) {
            self.sources.insert(identity, source.to_owned());
        }
    }

    /// Returns where the file this run already wrote to `local` came from,
    /// if it wrote one
    ///
    /// # Errors
    /// Returns an error if something at `local` cannot be identified, so that
    /// it may be a file this run wrote
    pub fn written_to(&self, local: &Path) -> Result<Option<&str>> {
        let identity = FileIdentity::of(local).with_context(|| {
            format!(
                "Failed to check whether {} holds a file written earlier in this run",
                local.display()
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
    /// Returns the directory `dir`, following links
    ///
    /// # Errors
    /// Returns an error if `dir` cannot be opened, or its attributes cannot
    /// be read for a reason other than a denial
    pub fn new(dir: &Path) -> Result<Self> {
        let identity = open_dir(CWD, dir)
            .and_then(|opened| identity_through(&opened))
            .with_context(|| format!("Failed to check {}", dir.display()))?;
        Ok(Self {
            path: dir.to_path_buf(),
            identity,
        })
    }

    /// Creates the output directory `output_dir` and its missing parents,
    /// without creating anything inside this directory
    ///
    /// The longest part of `output_dir` that exists is checked first, and
    /// then each directory as it is created, before anything is created in
    /// it. Links in `output_dir` are followed, as it is your choice.
    ///
    /// # Errors
    /// Returns an error if `output_dir` is this directory or inside it, or if
    /// it cannot be created or checked
    pub fn create_output_dir(&self, output_dir: &Path) -> Result<()> {
        let mut existing = output_dir;
        let mut missing = Vec::new();
        // Something whose attributes cannot be read, for example because an
        // access control list denies it, is there, and is checked below.
        while fs::metadata(or_current(existing))
            .is_err_and(|error| error.kind() == ErrorKind::NotFound)
        {
            let (Some(parent), Some(last)) = (existing.parent(), existing.components().next_back())
            else {
                break;
            };
            missing.push(last);
            existing = parent;
        }
        if missing.is_empty()
            && fs::metadata(or_current(existing)).is_ok_and(|metadata| !metadata.is_dir())
        {
            anyhow::bail!(
                "Failed to create output directory: {}: something other than a directory is \
                 there",
                output_dir.display()
            );
        }
        self.ensure_outside(existing, output_dir)?;
        let mut current = existing.to_path_buf();
        for component in missing.into_iter().rev() {
            current.push(component);
            match fs::create_dir(&current) {
                Ok(()) => {}
                // Created in the meantime, or `.` or `..`
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "Failed to create output directory: {}",
                            output_dir.display()
                        )
                    });
                }
            }
            self.ensure_outside(&current, output_dir)?;
        }
        Ok(())
    }

    /// Fails if `dir`, or a directory above it, is this directory
    ///
    /// The directories above are opened one at a time through `..`, which the
    /// system resolves from where each really is, after any links. No path is
    /// built, so none becomes too long, and the current directory's own path
    /// is never needed.
    ///
    /// A directory opened only to search it, as it cannot be read, may also
    /// deny reading its attributes. It is passed over: it is not this one,
    /// whose attributes were read in the same way. If this one's could not
    /// be, it may be this one, and `dir` is refused. Nothing above a directory
    /// that cannot be searched can be reached, so whether `dir` is inside this
    /// directory is then not known, and it is refused.
    fn ensure_outside(&self, dir: &Path, output_dir: &Path) -> Result<()> {
        let unknown = || {
            format!(
                "Failed to check whether {} is inside the backup being read",
                output_dir.display()
            )
        };
        let mut current = open_dir(CWD, or_current(dir))
            .with_context(|| format!("Failed to check {}", dir.display()))?;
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
            current = open_dir(&current, Path::new("..")).with_context(unknown)?;
        }
        Err(anyhow::anyhow!(unknown()))
    }
}

/// The identity of the directory open as `dir`, or `None` if its attributes
/// cannot be read even through it, as when it was opened only to search it
fn identity_through(dir: &File) -> io::Result<Option<FileIdentity>> {
    match dir.metadata() {
        Ok(metadata) => Ok(Some(FileIdentity::from_metadata(&metadata))),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => Ok(None),
        Err(error) => Err(error),
    }
}

/// Opens the directory at `path`, relative to the directory `at`, following
/// links
///
/// It is opened for reading, or, if that is denied, only to search it.
fn open_dir(at: impl AsFd, path: &Path) -> io::Result<File> {
    let opened = match openat(&at, path, READ_DIR_FLAGS, Mode::empty()) {
        Err(Errno::ACCESS) => openat(&at, path, SEARCH_DIR_FLAGS, Mode::empty()),
        result => result,
    }?;
    Ok(File::from(opened))
}

/// Returns `path`, or `.` if it is empty, as the parent of a relative name is
fn or_current(path: &Path) -> &Path {
    if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    }
}

/// Identifies a local file independently of the name used to reach it
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

impl FileIdentity {
    /// The identity of the file at `path`, or `None` if nothing that this run
    /// could have written is there
    ///
    /// An access control list can deny reading a file's attributes by its
    /// path, but not through a descriptor for it, so the file is opened then.
    /// A link is not followed: this run never writes one. Nor does a pipe
    /// block the open.
    ///
    /// # Errors
    /// Returns the error from reading the attributes if something is at
    /// `path` but can be neither checked nor opened
    fn of(path: &Path) -> io::Result<Option<Self>> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "`IDENTITY_OPEN_FLAGS` include `O_NOFOLLOW`"
                )]
                let opened = OpenOptions::new()
                    .read(true)
                    .custom_flags(IDENTITY_OPEN_FLAGS)
                    .open(path);
                match opened {
                    Ok(file) => file.metadata()?,
                    // `O_NOFOLLOW` refuses a link with `ELOOP`.
                    Err(open_error) if open_error.raw_os_error() == Some(libc::ELOOP) => {
                        return Ok(None);
                    }
                    Err(_) => return Err(error),
                }
            }
        };
        Ok(Some(Self::from_metadata(&metadata)))
    }

    /// The identity of the file whose attributes are `metadata`
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// Returns a temporary path next to `destination`, unique to process `pid`
/// and `attempt`
///
/// The name is short, so it fits in any directory. It can be longer than the
/// destination's name, though, and a path within about 20 bytes of macOS's
/// 1024-byte limit then becomes too long (#142).
pub fn partial_path(destination: &Path, pid: u32, attempt: u32) -> PathBuf {
    destination.with_file_name(format!(".idig-partial-{pid}-{attempt}"))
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

        let unwritable = source.create_output_dir(&read_only.join("new"));
        let unresolved = source.create_output_dir(&broken);
        let not_a_dir = source.create_output_dir(&file);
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
    /// length, is checked and created (#159)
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

        source.create_output_dir(&long)?;
        source.create_output_dir(&long.join("new"))?;

        assert!(long.join("new").is_dir());
        Ok(())
    }

    /// Denies `rights`, which include reading attributes, on the file or link
    /// at `path` itself, even to its owner
    ///
    /// `chmod` opens a pipe, which blocks, so a pipe is given the denial
    /// through its directory instead.
    #[cfg(target_os = "macos")]
    fn deny(path: &Path, rights: &str) -> Result<()> {
        use std::process::Command;
        let status = Command::new("chmod")
            .args(["-h", "+a", &format!("everyone deny {rights}")])
            .arg(path)
            .status()?;
        anyhow::ensure!(status.success(), "chmod failed");
        anyhow::ensure!(fs::symlink_metadata(path).is_err(), "still readable");
        Ok(())
    }

    /// Allows reading the attributes of everything in `dir` again
    #[cfg(target_os = "macos")]
    fn allow_attributes(dir: &Path) -> Result<()> {
        use std::process::Command;
        let status = Command::new("chmod").args(["-R", "-N"]).arg(dir).status()?;
        anyhow::ensure!(status.success(), "chmod failed");
        Ok(())
    }

    /// Allows reading the attributes of everything in a directory again when
    /// dropped, so that a test that fails or returns early leaves nothing that
    /// cannot be removed
    #[cfg(target_os = "macos")]
    struct Denials<'a>(&'a Path);

    #[cfg(target_os = "macos")]
    impl Drop for Denials<'_> {
        fn drop(&mut self) {
            if let Err(error) = allow_attributes(self.0) {
                eprintln!("{}: {error:#}", self.0.display());
            }
        }
    }

    /// A file whose attributes cannot be read is identified through a
    /// descriptor, and a link whose attributes cannot be read is not
    /// followed: it is not the file it leads to, and this run never writes a
    /// link. A file that can be neither checked nor opened may be one from
    /// this run, so it is an error, while nothing at all is not.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_identity_of_files_whose_attributes_are_denied() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new()?;
        let file = dir.path().join("file.txt");
        fs::write(&file, "data")?;
        let expected = FileIdentity::of(&file)?;
        let unreadable = dir.path().join("unreadable.txt");
        fs::write(&unreadable, "data")?;
        let link = dir.path().join("link.txt");
        symlink(&file, &link)?;
        let denials = Denials(dir.path());
        deny(&file, "readattr")?;
        deny(&unreadable, "read,readattr")?;
        deny(&link, "readattr")?;

        let of_file = FileIdentity::of(&file);
        let of_unreadable = FileIdentity::of(&unreadable);
        let of_link = FileIdentity::of(&link);
        let of_missing = FileIdentity::of(&dir.path().join("missing.txt"));
        drop(denials);

        assert!(expected.is_some());
        assert_eq!(of_file?, expected);
        assert_eq!(
            of_unreadable.map_err(|error| error.kind()),
            Err(ErrorKind::PermissionDenied)
        );
        assert_eq!(of_link?, None);
        assert_eq!(of_missing?, None);
        Ok(())
    }

    /// An output directory below one that denies reading its attributes, or
    /// listing it as well, is refused inside the backup and allowed outside
    /// it, however long its path (#159)
    #[cfg(target_os = "macos")]
    #[test]
    fn test_create_output_dir_below_a_directory_whose_attributes_are_denied() -> Result<()> {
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
        let refused = inside.map(|output| (source.create_output_dir(&output), output));
        let outside = [
            long.clone(),
            long.join("new"),
            root.join("hidden").join("existing"),
            root.join("hidden").join("new"),
        ];
        let allowed = outside.map(|output| (source.create_output_dir(&output), output));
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
        let temp = TempDir::new()?;
        let backup = temp.path().join("backup");
        fs::create_dir(&backup)?;
        let denials = Denials(temp.path());
        deny(&backup, "readattr")?;

        let source = SourceDir::new(&backup);
        let inside = source
            .as_ref()
            .map(|source| source.create_output_dir(&backup.join("new")));
        let outside = source
            .as_ref()
            .map(|source| source.create_output_dir(&temp.path().join("out")));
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
        let temp = TempDir::new()?;
        let backup = temp.path().join("backup");
        fs::create_dir(&backup)?;
        let hidden = temp.path().join("hidden");
        fs::create_dir_all(hidden.join("existing"))?;
        let denials = Denials(temp.path());
        deny(&backup, "list,readattr")?;
        deny(&hidden, "list,readattr")?;

        let source = SourceDir::new(&backup)?;
        let outside = source.create_output_dir(&temp.path().join("out"));
        let results = [backup.join("new"), hidden.join("existing")]
            .map(|output| (source.create_output_dir(&output), output));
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

    /// Opening a pipe to identify it does not wait for a writer
    #[cfg(target_os = "macos")]
    #[test]
    fn test_identity_of_a_pipe_does_not_block() -> Result<()> {
        use std::process::Command;
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;
        let dir = TempDir::new()?;
        // Files created in `dir` deny reading their attributes.
        let denials = Denials(dir.path());
        let denied = Command::new("chmod")
            .args(["+a", "everyone deny readattr,file_inherit,only_inherit"])
            .arg(dir.path())
            .status()?;
        anyhow::ensure!(denied.success(), "chmod failed");
        let pipe = dir.path().join("pipe");
        anyhow::ensure!(Command::new("mkfifo").arg(&pipe).status()?.success());
        anyhow::ensure!(fs::symlink_metadata(&pipe).is_err(), "still readable");

        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(FileIdentity::of(&pipe)));
        let identity = receiver.recv_timeout(Duration::from_secs(10));
        drop(denials);

        assert!(matches!(identity, Ok(Ok(Some(_)))), "{identity:?}");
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

    /// Replacing an earlier file never lets more people read or write it
    #[cfg(unix)]
    #[test]
    fn test_move_into_place_keeps_narrower_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::fs::symlink;
        let output = TempDir::new()?;
        let mode =
            |path: &Path| -> Result<u32> { Ok(fs::metadata(path)?.permissions().mode() & 0o777) };
        let new_file = |name: &str, permissions: u32| -> Result<PathBuf> {
            let path = output.path().join(name);
            fs::write(&path, name)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(permissions))?;
            Ok(path)
        };

        // An earlier copy that its owner made private stays private.
        let private = new_file("private", 0o600)?;
        move_into_place(&new_file("partial-1", 0o644)?, &private)?;
        assert_eq!(mode(&private)?, 0o600);
        assert_eq!(fs::read_to_string(&private)?, "partial-1");

        // Otherwise the new file keeps its own permissions.
        let open = new_file("open", 0o644)?;
        move_into_place(&new_file("partial-2", 0o640)?, &open)?;
        assert_eq!(mode(&open)?, 0o640);
        let absent = output.path().join("absent");
        move_into_place(&new_file("partial-3", 0o644)?, &absent)?;
        assert_eq!(mode(&absent)?, 0o644);

        // A link's own permissions say nothing about the file, and the file
        // it points to is not the one being replaced.
        let link = output.path().join("link");
        symlink(&private, &link)?;
        move_into_place(&new_file("partial-4", 0o666)?, &link)?;
        assert_eq!(mode(&link)?, 0o666);
        assert!(!fs::symlink_metadata(&link)?.file_type().is_symlink());

        // A new file that its owner cannot read is still narrowed, through
        // a descriptor opened for writing.
        let readable = new_file("readable", 0o600)?;
        move_into_place(&new_file("partial-5", 0o244)?, &readable)?;
        assert_eq!(mode(&readable)?, 0o200);

        // One that can be opened neither way is not moved, rather than
        // replacing a private file with one that others can read.
        let private_again = new_file("private-again", 0o600)?;
        let unopenable = new_file("partial-6", 0o044)?;
        assert!(move_into_place(&unopenable, &private_again).is_err());
        assert_eq!(fs::read_to_string(&private_again)?, "private-again");

        // But one that needs no narrowing is not opened, so it is moved even
        // if it cannot be opened, as with a umask that leaves its owner no
        // access.
        let private_too = new_file("private-too", 0o600)?;
        move_into_place(&new_file("partial-7", 0o000)?, &private_too)?;
        assert_eq!(mode(&private_too)?, 0o000);
        Ok(())
    }

    /// The temporary file was created as a regular file, so anything else at
    /// its path was swapped in, and is not moved into place, even where
    /// nothing is replaced
    #[cfg(unix)]
    #[test]
    fn test_move_into_place_refuses_anything_but_a_regular_file() -> Result<()> {
        use std::os::unix::fs::symlink;
        use std::process::Command;
        let output = TempDir::new()?;
        let yours = output.path().join("yours");
        fs::write(&yours, "yours")?;
        let link = output.path().join("link");
        symlink(&yours, &link)?;
        let pipe = output.path().join("pipe");
        anyhow::ensure!(Command::new("mkfifo").arg(&pipe).status()?.success());

        for partial in [&link, &pipe] {
            let destination = output.path().join("destination");

            let result = move_into_place(partial, &destination);

            assert!(result.is_err(), "{} was moved", partial.display());
            assert!(fs::symlink_metadata(&destination).is_err());
            assert!(fs::symlink_metadata(partial).is_ok());
        }
        Ok(())
    }

    /// A new file whose attributes cannot be read by its path, for example
    /// because an access control list denies it, is still narrowed through a
    /// descriptor where that is allowed. Where it is not, it is moved as it
    /// is, as before.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_move_into_place_narrows_a_file_whose_attributes_are_denied() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        use std::process::Command;
        let output = TempDir::new()?;
        let move_denied = |name: &str, permissions: u32| -> Result<(Result<()>, u32)> {
            let destination = output.path().join(name);
            fs::write(&destination, "earlier")?;
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o600))?;
            let partial = output.path().join(format!("{name}.partial"));
            fs::write(&partial, "new")?;
            fs::set_permissions(&partial, fs::Permissions::from_mode(permissions))?;
            let denied = Command::new("chmod")
                .args(["+a", "everyone deny readattr"])
                .arg(&partial)
                .status()?;
            anyhow::ensure!(denied.success(), "chmod failed");
            anyhow::ensure!(fs::symlink_metadata(&partial).is_err(), "still readable");

            let result = move_into_place(&partial, &destination);
            let allowed = Command::new("chmod").arg("-N").arg(&destination).status()?;
            anyhow::ensure!(allowed.success(), "chmod failed");
            let mode = fs::metadata(&destination)?.permissions().mode() & 0o777;
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o600))?;
            anyhow::ensure!(fs::read_to_string(&destination)? == "new", "not moved");
            Ok((result, mode))
        };

        for (name, permissions, expected) in [
            // Readable, so its attributes can be read through a descriptor.
            ("readable", 0o644, 0o600),
            // Only writable, and macOS denies the attributes through a
            // descriptor that is only open for writing.
            ("writable", 0o200, 0o200),
            // Neither readable nor writable, so it cannot be opened.
            ("closed", 0o000, 0o000),
        ] {
            let (result, mode) = move_denied(name, permissions)?;
            result?;
            assert_eq!(mode, expected, "{name}");
        }
        Ok(())
    }

    /// A link whose own attributes cannot be read is not taken for a file
    /// whose permissions are unknown: opening it refuses it, and the move
    /// fails
    #[cfg(target_os = "macos")]
    #[test]
    fn test_move_into_place_refuses_a_link_whose_attributes_are_denied() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::fs::symlink;
        use std::process::Command;
        let output = TempDir::new()?;
        let yours = output.path().join("yours");
        fs::write(&yours, "yours")?;
        let destination = output.path().join("destination");
        fs::write(&destination, "earlier")?;
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o600))?;
        let partial = output.path().join("partial");
        symlink(&yours, &partial)?;
        let denied = Command::new("chmod")
            .args(["-h", "+a", "everyone deny readattr"])
            .arg(&partial)
            .status()?;
        anyhow::ensure!(denied.success(), "chmod failed");
        anyhow::ensure!(fs::symlink_metadata(&partial).is_err(), "still readable");

        let result = move_into_place(&partial, &destination);
        let allowed = Command::new("chmod")
            .args(["-h", "-N"])
            .arg(&partial)
            .status()?;
        anyhow::ensure!(allowed.success(), "chmod failed");

        assert!(result.is_err());
        assert!(fs::symlink_metadata(&destination)?.is_file());
        assert_eq!(fs::read_to_string(&destination)?, "earlier");
        Ok(())
    }

    /// `narrow_permissions` opens the file without following a link, so a
    /// link swapped in after the check of the file's type is refused
    #[cfg(unix)]
    #[test]
    fn test_narrow_permissions_refuses_a_link() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::fs::symlink;
        let output = TempDir::new()?;
        let yours = output.path().join("yours");
        fs::write(&yours, "yours")?;
        fs::set_permissions(&yours, fs::Permissions::from_mode(0o644))?;
        let link = output.path().join("link");
        symlink(&yours, &link)?;

        let result = narrow_permissions(&link, 0o600);

        assert!(result.is_err());
        assert_eq!(fs::metadata(&yours)?.permissions().mode() & 0o777, 0o644);
        Ok(())
    }

    /// Where another account can write to the output directory, it may swap
    /// the temporary file for a link to one of your files. Its permissions are
    /// read and set through one descriptor that does not follow the link, so
    /// the file it leads to keeps its own (#183).
    #[cfg(unix)]
    #[test]
    fn test_move_into_place_does_not_change_permissions_through_a_link() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::fs::symlink;
        let output = TempDir::new()?;
        let yours = output.path().join("yours");
        fs::write(&yours, "yours")?;
        fs::set_permissions(&yours, fs::Permissions::from_mode(0o644))?;
        let destination = output.path().join("destination");
        fs::write(&destination, "earlier")?;
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o600))?;
        let partial = output.path().join("partial");
        symlink(&yours, &partial)?;

        let result = move_into_place(&partial, &destination);

        assert!(result.is_err());
        assert_eq!(fs::metadata(&yours)?.permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::read_to_string(&destination)?, "earlier");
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

    /// Other errors than the expected "not found" and "already exists" are
    /// reported, each saying which step failed
    #[cfg(unix)]
    #[test]
    fn test_helpers_report_which_step_failed() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let output = TempDir::new()?;
        // Without search permission, nothing in it can be checked.
        let unsearchable = output.path().join("unsearchable");
        fs::create_dir(&unsearchable)?;
        fs::set_permissions(&unsearchable, fs::Permissions::from_mode(0o600))?;
        // Without write permission, nothing can be created in it.
        let read_only = output.path().join("read-only");
        fs::create_dir(&read_only)?;
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o500))?;

        let checked = create_dirs_below(output.path(), &unsearchable.join("a"), None);
        let created = create_dirs_below(output.path(), &read_only.join("a"), None);
        let partial = unused_partial_path(&unsearchable.join("file"));
        for dir in [&unsearchable, &read_only] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }

        let message = |result: Result<_>| result.err().map(|error| format!("{error:#}"));
        let checked = message(checked).unwrap_or_default();
        assert!(checked.starts_with("Failed to check"), "{checked}");
        let created = message(created).unwrap_or_default();
        assert!(
            created.starts_with("Failed to create directory"),
            "{created}"
        );
        let partial = message(partial.map(|_| ())).unwrap_or_default();
        assert!(partial.starts_with("Failed to check"), "{partial}");
        Ok(())
    }

    /// Two runs into the same output may create the same new directory at
    /// once; neither may fail because the other got there first
    #[test]
    fn test_create_dirs_below_tolerates_a_concurrent_creator() -> Result<()> {
        use std::sync::{Arc, Barrier};
        use std::thread;
        let output = TempDir::new()?;
        for round in 0..200 {
            let dir = output.path().join(format!("round-{round}/DCIM/100APPLE"));
            let barrier = Arc::new(Barrier::new(2));
            let workers: Vec<_> = (0..2)
                .map(|_| {
                    let (output, dir, barrier) = (
                        output.path().to_path_buf(),
                        dir.clone(),
                        Arc::clone(&barrier),
                    );
                    thread::spawn(move || {
                        barrier.wait();
                        create_dirs_below(&output, &dir, None).map_err(|error| format!("{error:#}"))
                    })
                })
                .collect();
            for worker in workers {
                let created = worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("worker panicked"))?;
                assert_eq!(created, Ok(()), "round {round}");
            }
        }
        Ok(())
    }
}
