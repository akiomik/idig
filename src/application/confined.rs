//! Files below a directory, reached through its descriptor by names that
//! cannot leave it
//!
//! `extract` and `device pull` write files at paths that a backup or a device
//! chose, below an output directory that may be reused, or overlap the
//! backup, so it may hold links that someone else placed there. Checking a
//! path and then acting on the path again leaves a gap in which what the
//! path leads to can change. Here, nothing below the directory is reached by
//! a path at all (#198):
//!
//! - A [`RelPath`] holds names only. It cannot start with `/` or hold `..`,
//!   and a [`Name`] cannot hold `/`, so a name looked up in a directory's
//!   descriptor stays in that directory.
//! - A [`Root`] is a directory's descriptor. [`Root::create_dirs`] opens or
//!   creates the directories of a `RelPath` one at a time, each through the
//!   one above it, and refuses a symbolic link rather than follow it.
//! - An [`AtomicFile`] is a new file, created at a temporary name where
//!   nothing is, that replaces the file at its name only once it is
//!   complete, and is otherwise removed.
//!
//! Paths are kept only to name things in messages, so a path of any length
//! works, even one longer than the system allows for a path (#142).

use anyhow::{Context as _, Result};
use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, Stat, fchmod, fstat, mkdirat, openat, renameat, statat,
    unlinkat,
};
use rustix::io::Errno;
use rustix::path::Arg;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::process;

/// How many temporary names `AtomicFile::create` tries before giving up
const TEMP_NAME_ATTEMPTS: u32 = 100;

/// How `open_dir` opens a directory: for reading, so that its attributes can
/// be read through the descriptor even if an access control list denies
/// reading them by its path
const READ_DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);

/// How `open_dir` opens a directory that cannot be read, only searched
#[cfg(target_os = "macos")]
const SEARCH_DIR_FLAGS: OFlags =
    OFlags::from_bits_retain(libc::O_SEARCH.cast_unsigned()).union(OFlags::CLOEXEC);

/// How `open_dir` opens a directory that cannot be read, only searched
#[cfg(not(target_os = "macos"))]
const SEARCH_DIR_FLAGS: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);

/// How `Root::stat_of` opens a file whose attributes cannot be read by its
/// name: without following a link, without waiting for a writer to open a
/// pipe, and without making a terminal the controlling one
const PEEK_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

/// How `AtomicFile::create` creates its file: only where nothing is, not
/// even a link, and for reading too, as macOS denies reading the attributes
/// through a descriptor that is only open for writing where an access
/// control list denies reading them by the name
const CREATE_FLAGS: OFlags = OFlags::RDWR
    .union(OFlags::CREATE)
    .union(OFlags::EXCL)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// The permission bits of a new directory, less those the umask removes
const DIR_MODE: Mode = Mode::RWXU.union(Mode::RWXG).union(Mode::RWXO);

/// One name in a directory: not empty, `.` or `..`, and without `/` or NUL
///
/// Only [`RelPath`] and [`AtomicFile`] make one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Name(String);

impl Name {
    /// The name as text
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A path below a directory, as the names that lead there from it
///
/// It cannot leave the directory: it does not start with `/` and holds no
/// `..`. Empty names and `.` are left out, as a lookup passes over them. It
/// is empty for the directory itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelPath {
    names: Vec<Name>,
}

impl RelPath {
    /// Returns `path`, names separated by `/`, as a path below a directory
    ///
    /// # Errors
    /// Returns an error if `path` starts with `/`, has the name `..`, or
    /// holds NUL
    pub fn parse(path: &str) -> Result<Self> {
        anyhow::ensure!(
            !path.starts_with('/') && !path.split('/').any(|part| part == ".."),
            "Refusing a path that leaves the directory it is in: {path}"
        );
        anyhow::ensure!(
            !path.contains('\0'),
            "Refusing a path with a NUL character: {path}"
        );
        let names = path
            .split('/')
            .filter(|part| !matches!(*part, "" | "."))
            .map(|part| Name(part.to_owned()))
            .collect();
        Ok(Self { names })
    }

    /// Returns `path`, the path of a file below a directory, as the path of
    /// the directory it is in and its name there
    ///
    /// The path must end in a name. With a trailing `.` or `/`, macOS would
    /// look up the last name as a directory, through a link if it is one.
    ///
    /// # Errors
    /// Returns an error if `path` is not a path below a directory (see
    /// [`RelPath::parse`]), or does not end in a name
    pub fn parse_file(path: &str) -> Result<(Self, Name)> {
        let mut dir = Self::parse(path)?;
        let ends_in_name = path
            .rsplit('/')
            .next()
            .is_some_and(|last| !matches!(last, "" | "."));
        match dir.names.pop() {
            Some(name) if ends_in_name => Ok((dir, name)),
            _ => anyhow::bail!("Refusing a path that does not end in a name: {path}"),
        }
    }
}

/// Identifies a file independently of the name used to reach it
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    device: u64,
    inode: u64,
}

impl FileIdentity {
    /// The identity of the file whose attributes are `stat`
    pub const fn from_stat(stat: &Stat) -> Self {
        Self {
            device: device_number(stat),
            inode: stat.st_ino,
        }
    }
}

/// The device number in `stat`, which macOS gives as a signed number
///
/// One function for every system, so that cargo-mutants, which CI runs on
/// macOS, mutates the code that is built there.
const fn device_number(stat: &Stat) -> u64 {
    #[cfg(target_os = "macos")]
    let device = stat.st_dev.cast_unsigned() as u64;
    #[cfg(not(target_os = "macos"))]
    let device = stat.st_dev;
    device
}

/// The identity of the directory open as `dir`, or `None` if its attributes
/// cannot be read even through it, as when it was opened only to search it
///
/// # Errors
/// Returns an error if its attributes cannot be read for another reason
pub fn identity_through(dir: impl AsFd) -> io::Result<Option<FileIdentity>> {
    match fstat(dir) {
        Ok(stat) => Ok(Some(FileIdentity::from_stat(&stat))),
        Err(Errno::ACCESS) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Opens the directory at `path`, relative to the directory `at`, with the
/// flags `extra` added, such as `NOFOLLOW`
///
/// It is opened for reading, or, if that is denied, only to search it.
///
/// # Errors
/// Returns the error from opening it only to search it, or another error
/// from opening it for reading
pub fn open_dir<P: Arg + Copy>(at: impl AsFd, path: P, extra: OFlags) -> Result<OwnedFd, Errno> {
    match openat(&at, path, READ_DIR_FLAGS.union(extra), Mode::empty()) {
        Err(Errno::ACCESS) => openat(&at, path, SEARCH_DIR_FLAGS.union(extra), Mode::empty()),
        result => result,
    }
}

/// Returns the name of the temporary file that process `pid` tries at
/// `attempt`
///
/// The name is short, so it fits in any directory.
pub fn partial_name(pid: u32, attempt: u32) -> String {
    format!(".idig-partial-{pid}-{attempt}")
}

/// A directory, held open, below which files are reached by their names
///
/// Its path is kept only to name it, and what is in it, in messages.
#[derive(Debug)]
pub struct Root {
    fd: OwnedFd,
    path: PathBuf,
}

impl AsFd for Root {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Root {
    /// Opens the directory at `path`, following links on the way, as it is
    /// your choice
    ///
    /// Known gap: someone who can write to a directory on the way can put a
    /// link there before it is opened, and so choose where the output goes
    /// (#200).
    ///
    /// # Errors
    /// Returns an error if `path` is not a directory or cannot be opened
    pub fn open_ambient(path: &Path) -> Result<Self> {
        let fd = open_dir(CWD, or_current(path), OFlags::empty())
            .map_err(io::Error::from)
            .with_context(|| format!("Failed to open {}", path.display()))?;
        Ok(Self {
            fd,
            path: path.to_path_buf(),
        })
    }

    /// Opens the directory at `path`, creating it and the directories on the
    /// way to it that are missing
    ///
    /// The part of `path` that exists is opened as with
    /// [`Root::open_ambient`], following links, as it is your choice. Each
    /// missing directory is then created through the one above it, and
    /// opened without following a link. So a directory on the way that is
    /// swapped for a link once it is opened, or a link swapped in for a
    /// directory just created, cannot make anything be created elsewhere
    /// (#200). `..` is resolved as the system would. `check` is called with
    /// each directory before anything is created in it, and with the last.
    ///
    /// Known gap: a link that someone who can write to a directory on the
    /// way puts there before it is opened, or before a missing directory is
    /// created at its name, is followed, as before (#200).
    ///
    /// # Errors
    /// Returns an error if something other than a directory is at `path`, a
    /// directory cannot be created, opened or checked, or `check` fails
    pub fn create_ambient(path: &Path, check: impl Fn(&Self) -> Result<()>) -> Result<Self> {
        let mut existing = path;
        let mut missing = Vec::new();
        // Something whose attributes cannot be read, for example because an
        // access control list denies it, is there, and is opened below.
        while fs::metadata(or_current(existing))
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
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
                path.display()
            );
        }
        let mut current = Self::open_ambient(existing)?;
        check(&current)?;
        for component in missing.into_iter().rev() {
            current = match component {
                Component::Normal(name) => current.create_ambient_dir(name, path)?,
                // `..`, which the system resolves from where the directory
                // really is
                other => current.open_ambient_dir(other.as_os_str())?,
            };
            check(&current)?;
        }
        Ok(Self {
            fd: current.fd,
            path: path.to_path_buf(),
        })
    }

    /// Creates the directory `name` in this one, on the way to the output
    /// directory `output`, and opens it
    fn create_ambient_dir(&self, name: &OsStr, output: &Path) -> Result<Self> {
        match mkdirat(&self.fd, name, DIR_MODE) {
            Ok(()) => self.open_new_dir(name),
            // Created in the meantime, as by another run into the same
            // output, so opened as it would have been had it been there
            Err(Errno::EXIST) => self.open_ambient_dir(name),
            Err(error) => Err(io::Error::from(error)).with_context(|| {
                format!("Failed to create output directory: {}", output.display())
            }),
        }
    }

    /// Opens the directory `name` in this one, following a link
    fn open_ambient_dir(&self, name: &OsStr) -> Result<Self> {
        let path = self.path.join(name);
        let fd = open_dir(&self.fd, name, OFlags::empty())
            .map_err(io::Error::from)
            .with_context(|| format!("Failed to check {}", path.display()))?;
        Ok(Self { fd, path })
    }

    /// Opens the directory `name` that this run has just created in this
    /// one, without following a link: a link there now was swapped in by
    /// someone else
    fn open_new_dir(&self, name: &OsStr) -> Result<Self> {
        self.opened_subdir(name, open_dir(&self.fd, name, OFlags::NOFOLLOW))
    }

    /// The path that this directory was opened at, for messages
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The path of `name` in this directory, for messages
    pub fn path_of(&self, name: &Name) -> PathBuf {
        self.path.join(&name.0)
    }

    /// The identity of this directory, or `None` if its attributes cannot be
    /// read even through its descriptor, as when it could only be opened to
    /// search it
    ///
    /// # Errors
    /// Returns an error if its attributes cannot be read for another reason
    pub fn identity(&self) -> io::Result<Option<FileIdentity>> {
        identity_through(&self.fd)
    }

    /// The identity of what is at `name` in this directory, or `None` if
    /// nothing that this run could have written is there
    ///
    /// A link is not followed: this run never writes one.
    ///
    /// # Errors
    /// Returns the error from reading the attributes if something is at
    /// `name` but can be neither checked nor opened
    pub fn identity_of(&self, name: &Name) -> io::Result<Option<FileIdentity>> {
        Ok(self
            .stat_of(name)?
            .map(|stat| FileIdentity::from_stat(&stat)))
    }

    /// The attributes of what is at `name` in this directory, without
    /// following a link, or `None` if nothing is there
    ///
    /// An access control list can deny reading a file's attributes by its
    /// name, but not through a descriptor for it, so the file is opened then.
    /// A pipe does not block the open. A link whose own attributes are
    /// denied gives `None`, as opening it refuses it.
    ///
    /// # Errors
    /// Returns the error from reading the attributes if something is at
    /// `name` but can be neither checked nor opened
    fn stat_of(&self, name: &Name) -> io::Result<Option<Stat>> {
        match statat(&self.fd, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(stat)),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => match openat(&self.fd, name.as_str(), PEEK_FLAGS, Mode::empty()) {
                Ok(opened) => Ok(Some(fstat(opened)?)),
                // `NOFOLLOW` refuses a link with `ELOOP`.
                Err(Errno::LOOP) => Ok(None),
                Err(_) => Err(error.into()),
            },
        }
    }

    /// The most permission bits that a new file which replaces what is at
    /// `name` in this directory may have, or `None` if it may keep its own
    ///
    /// A regular file there allows its own bits. So does something whose
    /// attributes cannot be read even through a descriptor, which may be a
    /// file that its owner made private, so only the owner's bits are
    /// allowed then (#201). Nothing, a link or anything else that is not a
    /// regular file gives `None`.
    fn allowed_mode(&self, name: &Name) -> Option<Mode> {
        match self.stat_of(name) {
            Ok(Some(stat)) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {
                Some(Mode::from_raw_mode(stat.st_mode))
            }
            Ok(_) => None,
            Err(_) => Some(Mode::RWXU),
        }
    }

    /// Opens the directories along `dirs` below this one, creating those that
    /// are missing, one at a time, and returns the last one
    ///
    /// Each is opened through the one above it without following a link, so
    /// a symbolic link that someone placed below this directory is refused
    /// rather than followed, and cannot redirect writes outside it.
    /// `check` is called with each of them before anything is created in
    /// it.
    ///
    /// # Errors
    /// Returns an error if a directory is a link or not a directory, cannot
    /// be opened or created, or if `check` fails
    pub fn create_dirs(&self, dirs: &RelPath, check: impl Fn(&Self) -> Result<()>) -> Result<Self> {
        let mut current = Self {
            fd: self
                .fd
                .try_clone()
                .with_context(|| format!("Failed to open {}", self.path.display()))?,
            path: self.path.clone(),
        };
        for name in &dirs.names {
            current = current.create_dir(name)?;
            check(&current)?;
        }
        Ok(current)
    }

    /// Opens the directory `name` in this one, creating it if it is missing
    fn create_dir(&self, name: &Name) -> Result<Self> {
        let path = self.path_of(name);
        let opened = match self.open_subdir(name) {
            Err(Errno::NOENT) => {
                match mkdirat(&self.fd, name.as_str(), DIR_MODE) {
                    // Another run into the same output may have created it
                    // in the meantime.
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => {
                        return Err(io::Error::from(error)).with_context(|| {
                            format!("Failed to create directory: {}", path.display())
                        });
                    }
                }
                self.open_subdir(name)
            }
            result => result,
        };
        self.opened_subdir(OsStr::new(name.as_str()), opened)
    }

    /// Returns the directory `name` in this one, which `opened` opened
    /// without following a link, or the error for what is there instead
    fn opened_subdir(&self, name: &OsStr, opened: Result<OwnedFd, Errno>) -> Result<Self> {
        let path = self.path.join(name);
        match opened {
            Ok(fd) => Ok(Self { fd, path }),
            // `NOFOLLOW` refuses a link with `ELOOP`. Linux checks
            // `DIRECTORY` first, and refuses a link with `ENOTDIR`.
            Err(Errno::LOOP) => Err(refuse_link(&path)),
            Err(Errno::NOTDIR) => {
                let file_type = statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW)
                    .map(|stat| FileType::from_raw_mode(stat.st_mode));
                if file_type == Ok(FileType::Symlink) {
                    Err(refuse_link(&path))
                } else {
                    Err(anyhow::anyhow!("Not a directory: {}", path.display()))
                }
            }
            Err(error) => Err(io::Error::from(error))
                .with_context(|| format!("Failed to open directory: {}", path.display())),
        }
    }

    /// Opens the directory `name` in this one without following a link
    fn open_subdir(&self, name: &Name) -> Result<OwnedFd, Errno> {
        open_dir(&self.fd, name.as_str(), OFlags::NOFOLLOW)
    }
}

/// Returns `path`, or `.` if it is empty, as the parent of a relative name is
fn or_current(path: &Path) -> &Path {
    if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    }
}

/// The error for a symbolic link at `path`, where a directory is wanted
fn refuse_link(path: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "Refusing to follow a symbolic link in the output directory: {}",
        path.display()
    )
}

/// A new file that replaces the one at its name only once it is complete
///
/// It is created at a temporary name next to its destination, where nothing
/// is yet, so it never writes through a link or into a file that someone
/// placed there. [`AtomicFile::commit`] renames it into place: a link or
/// hard link at the destination is replaced, not written through, and until
/// then an earlier copy is kept. A file that is not committed is removed,
/// unless something else has taken its name (#188). One being written when
/// idig is stopped is still left behind (#139).
#[derive(Debug)]
pub struct AtomicFile<'dir> {
    dir: &'dir Root,
    name: Name,
    temp: Name,
    file: File,
    /// Whether it was committed or discarded, so that dropping it leaves it
    finished: bool,
}

impl<'dir> AtomicFile<'dir> {
    /// Creates a new file at a temporary name in `dir`, to replace the file
    /// at `name` there
    ///
    /// `mode` gives its permission bits, less those that the umask removes,
    /// and less those that a regular file at `name` does not have. Such a
    /// file's owner may have made it private, and the new file is then
    /// private from the start, so that no one can open it while it is
    /// written and keep reading it once it is in place (#201). Where the
    /// permissions of what is at `name` cannot be read, only its owner's
    /// bits are kept.
    /// A temporary name that something already has, such as a link that
    /// someone placed, is passed over, and so is `name` itself, even if it is
    /// named like a temporary file.
    ///
    /// # Errors
    /// Returns an error if no temporary name is free, or the file cannot be
    /// created
    pub fn create(dir: &'dir Root, name: &Name, mode: Mode) -> Result<Self> {
        // `commit` narrows it again, as the file at `name` may change.
        let mode = dir
            .allowed_mode(name)
            .map_or(mode, |earlier| mode.intersection(earlier));
        let pid = process::id();
        for attempt in 0..TEMP_NAME_ATTEMPTS {
            let temp = Name(partial_name(pid, attempt));
            if temp == *name {
                continue;
            }
            let fd = match openat(&dir.fd, temp.as_str(), CREATE_FLAGS, mode) {
                Ok(fd) => fd,
                Err(Errno::EXIST) => continue,
                Err(error) => {
                    return Err(io::Error::from(error)).with_context(|| {
                        format!(
                            "Failed to create a temporary file next to {}",
                            dir.path_of(name).display()
                        )
                    });
                }
            };
            return Ok(Self {
                dir,
                name: name.clone(),
                temp,
                file: File::from(fd),
                finished: false,
            });
        }
        Err(anyhow::anyhow!(
            "Failed to find a free temporary name next to {}",
            dir.path_of(name).display()
        ))
    }

    /// The new file, open for reading and writing
    pub const fn file(&mut self) -> &mut File {
        &mut self.file
    }

    /// Renames the new file into place, at its name
    ///
    /// If a regular file is there, the new file gets at most its
    /// permissions: an earlier copy that its owner made private stays
    /// private. They are read and narrowed through the descriptor that wrote
    /// the file, which works whatever the new file's own permissions are
    /// (#187). If the attributes of what is there cannot be read even
    /// through a descriptor, it may be such a copy, and the new file keeps
    /// only its owner's permissions (#201).
    ///
    /// The temporary name must still lead to this file. Something else that
    /// someone swapped in, where they can write to the directory, is refused
    /// rather than moved into place. If the attributes at the temporary name
    /// cannot be read at all, for example because an access control list
    /// denies them and the file's permissions deny reading it, it is moved
    /// unchecked, as before. The rename itself is done by name, so something
    /// swapped in just before it is still moved (#198).
    ///
    /// # Errors
    /// Returns an error if the permissions cannot be narrowed, the temporary
    /// name leads to something else, or the rename fails. The new file is
    /// then removed, as with [`AtomicFile::discard`].
    pub fn commit(mut self) -> Result<()> {
        let committed = self
            .narrow_permissions()
            .and_then(|()| self.ensure_unreplaced())
            .and_then(|()| {
                renameat(
                    &self.dir.fd,
                    self.temp.as_str(),
                    &self.dir.fd,
                    self.name.as_str(),
                )
                .map_err(io::Error::from)
                .with_context(|| {
                    format!(
                        "Failed to move {} into place",
                        self.dir.path_of(&self.name).display()
                    )
                })
            });
        match committed {
            Ok(()) => {
                self.finished = true;
                Ok(())
            }
            Err(error) => Err(self.finish_discarding(error)),
        }
    }

    /// Removes the new file after writing it failed with `error`, and
    /// returns `error`
    ///
    /// The file may hold part of the data, decrypted, so a file that cannot
    /// be removed is added to the error rather than left behind silently. So
    /// is something else that has taken its name, which is left as it is,
    /// since it is not this run's (#188).
    pub fn discard(mut self, error: anyhow::Error) -> anyhow::Error {
        self.finish_discarding(error)
    }

    /// Removes the bits of the new file's permissions that the file at its
    /// name, if a regular file is there, does not have
    fn narrow_permissions(&self) -> Result<()> {
        let Some(earlier) = self.dir.allowed_mode(&self.name) else {
            return Ok(());
        };
        let context = || {
            format!(
                "Failed to set the permissions of {}",
                self.dir.path_of(&self.temp).display()
            )
        };
        let mode = Mode::from_raw_mode(
            fstat(&self.file)
                .map_err(io::Error::from)
                .with_context(context)?
                .st_mode,
        );
        let narrowed = mode.intersection(earlier);
        if narrowed != mode {
            fchmod(&self.file, narrowed)
                .map_err(io::Error::from)
                .with_context(context)?;
        }
        Ok(())
    }

    /// The identity of the new file, read through the descriptor that wrote
    /// it
    ///
    /// It is read each time it is compared with what is at the temporary
    /// name, not once when the file is created. FAT and exFAT give a new
    /// file a placeholder inode number until data is written to it, and its
    /// first cluster after that, so an identity read at creation never
    /// matches a file that holds data there (#207). Read through the
    /// descriptor, which always leads to the file this run created, just
    /// before what is at the temporary name, both are read for the file as
    /// it is then.
    fn identity(&self) -> io::Result<FileIdentity> {
        fstat(&self.file)
            .map(|stat| FileIdentity::from_stat(&stat))
            .map_err(io::Error::from)
    }

    /// Fails if the temporary name is known to lead to something else than
    /// the new file, or the new file cannot be identified
    fn ensure_unreplaced(&self) -> Result<()> {
        self.ensure_temp_leads_to(self.identity())
    }

    /// Fails if the temporary name is known to lead to something else than
    /// the file whose identity is `written`, or that identity is not known
    fn ensure_temp_leads_to(&self, written: io::Result<FileIdentity>) -> Result<()> {
        let written = written.with_context(|| {
            format!(
                "Failed to check the new file {}",
                self.dir.path_of(&self.temp).display()
            )
        })?;
        match self.dir.stat_of(&self.temp) {
            Ok(Some(stat)) if FileIdentity::from_stat(&stat) == written => Ok(()),
            // Cannot be checked, so moved as before
            Err(_) => Ok(()),
            Ok(_) => Err(anyhow::anyhow!(
                "{} is no longer the file that was written",
                self.dir.path_of(&self.temp).display()
            )),
        }
    }

    /// Removes the new file, and adds to `error` what could not be removed
    fn finish_discarding(&mut self, error: anyhow::Error) -> anyhow::Error {
        self.finished = true;
        match self.remove() {
            Ok(()) => error,
            Err(left) => anyhow::anyhow!("{error:#}; {left}"),
        }
    }

    /// Removes the new file if it is still at its temporary name, or what is
    /// there if that cannot be checked, as before
    ///
    /// # Errors
    /// Returns what was left behind, and why
    fn remove(&self) -> Result<(), String> {
        self.remove_if_at_temp(|| self.identity())
    }

    /// Removes the file whose identity `written` reads if it is still at
    /// the temporary name, or what is there if that cannot be checked
    ///
    /// # Errors
    /// Returns what was left behind, and why
    fn remove_if_at_temp(
        &self,
        written: impl FnOnce() -> io::Result<FileIdentity>,
    ) -> Result<(), String> {
        let path = self.dir.path_of(&self.temp);
        match self.dir.stat_of(&self.temp) {
            Ok(None) => return Ok(()),
            // Without its identity, the new file could not be told from
            // something that replaced it, so what is there is left.
            Ok(Some(stat)) => match written() {
                Ok(written) if FileIdentity::from_stat(&stat) == written => {}
                Ok(_) => {
                    return Err(format!(
                        "the temporary file {} was replaced by something else, which is left there",
                        path.display()
                    ));
                }
                Err(error) => {
                    return Err(format!(
                        "the temporary file {} could not be checked, and is left there: {error}",
                        path.display()
                    ));
                }
            },
            Err(_) => {}
        }
        match unlinkat(&self.dir.fd, self.temp.as_str(), AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(format!(
                "the temporary file {} could not be removed: {}",
                path.display(),
                io::Error::from(error)
            )),
        }
    }

    /// The path of the temporary file, for tests to swap something in
    #[cfg(test)]
    fn temp_path(&self) -> PathBuf {
        self.dir.path_of(&self.temp)
    }
}

impl Drop for AtomicFile<'_> {
    /// Removes the new file if it was neither committed nor discarded, as
    /// when writing it panicked or the task writing it was cancelled
    fn drop(&mut self) {
        if !self.finished {
            drop(self.remove());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_fs::TempDir;
    use pretty_assertions::assert_eq;
    use std::cell::RefCell;
    use std::fs;
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    #[cfg(target_os = "macos")]
    use std::process::Command;

    /// The permissions that `AtomicFile` is created with in these tests,
    /// which set the permissions they want through the file afterwards
    const PRIVATE: Mode = Mode::RUSR.union(Mode::WUSR);

    fn name(text: &str) -> Name {
        Name(text.to_owned())
    }

    fn message<T>(result: Result<T>) -> Option<String> {
        result.err().map(|error| format!("{error:#}"))
    }

    fn mode_of(path: &Path) -> Result<u32> {
        Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o7777)
    }

    /// Writes `contents` with the permissions `permissions` to `name` in
    /// `dir` through an `AtomicFile`, and commits it
    fn write_file(dir: &Root, file_name: &str, contents: &str, permissions: u32) -> Result<()> {
        let mut file = AtomicFile::create(dir, &name(file_name), PRIVATE)?;
        file.file().write_all(contents.as_bytes())?;
        file.file()
            .set_permissions(fs::Permissions::from_mode(permissions))?;
        file.commit()
    }

    #[test]
    fn test_rel_path_holds_names_only() -> Result<()> {
        let names = |path: &str| -> Result<Vec<String>> {
            Ok(RelPath::parse(path)?
                .names
                .iter()
                .map(|name| name.0.clone())
                .collect())
        };
        assert_eq!(names("")?, Vec::<String>::new());
        assert_eq!(names(".")?, Vec::<String>::new());
        assert_eq!(names("./a//b/./c/")?, ["a", "b", "c"]);
        assert_eq!(names("a\\b/...")?, ["a\\b", "..."]);
        for path in ["/a", "/", "..", "a/..", "a/../b", "./.."] {
            assert_eq!(
                message(RelPath::parse(path)),
                Some(format!(
                    "Refusing a path that leaves the directory it is in: {path}"
                )),
                "{path:?}"
            );
        }
        assert_eq!(
            message(RelPath::parse("a\0b")),
            Some("Refusing a path with a NUL character: a\0b".to_owned())
        );
        Ok(())
    }

    /// A file's path must end in a name. With a trailing `.` or separator,
    /// macOS would look up the last name as a directory, through a link if
    /// it is one. Names and `.` along the way are fine.
    #[test]
    fn test_rel_path_of_a_file_ends_in_a_name() -> Result<()> {
        for path in ["Library/.", "Library/", "Library//", "a/./.", ".", "./", ""] {
            assert_eq!(
                message(RelPath::parse_file(path)),
                Some(format!(
                    "Refusing a path that does not end in a name: {path}"
                )),
                "{path:?}"
            );
        }
        assert!(RelPath::parse_file("a/../b").is_err());
        let (dir, file_name) = RelPath::parse_file("./Library//Preferences/./x.plist")?;
        assert_eq!(dir, RelPath::parse("Library/Preferences")?);
        assert_eq!(file_name, name("x.plist"));
        let (top, top_name) = RelPath::parse_file("x")?;
        assert_eq!(top, RelPath::default());
        assert_eq!(top_name, name("x"));
        Ok(())
    }

    /// A file's identity is its device and inode as the system reports them
    /// elsewhere, so that files on different volumes are told apart
    #[test]
    fn test_identity_is_device_and_inode() -> Result<()> {
        use std::os::unix::fs::MetadataExt as _;
        let temp = TempDir::new()?;
        fs::write(temp.path().join("file"), "")?;
        let root = Root::open_ambient(temp.path())?;

        let identity = root.identity_of(&name("file"))?;

        let metadata = fs::metadata(temp.path().join("file"))?;
        assert_eq!(
            identity,
            Some(FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        );
        Ok(())
    }

    /// An empty path is the current directory, as for any other relative
    /// path
    #[test]
    fn test_open_ambient_takes_an_empty_path_for_the_current_directory() -> Result<()> {
        let empty = Root::open_ambient(Path::new(""))?;
        let current = Root::open_ambient(Path::new("."))?;

        assert_eq!(empty.identity()?, current.identity()?);
        assert_eq!(empty.path(), Path::new(""));
        Ok(())
    }

    /// Directories are created where they are missing and opened where they
    /// exist, and the last one is returned
    #[test]
    fn test_create_dirs_creates_what_is_missing() -> Result<()> {
        let temp = TempDir::new()?;
        fs::create_dir(temp.path().join("a"))?;
        let root = Root::open_ambient(temp.path())?;

        let created = root.create_dirs(&RelPath::parse("a/b/c")?, |_| Ok(()))?;
        let same = root.create_dirs(&RelPath::parse("a/b/c")?, |_| Ok(()))?;
        let itself = root.create_dirs(&RelPath::default(), |_| Ok(()))?;

        assert_eq!(created.path(), temp.path().join("a/b/c"));
        assert!(temp.path().join("a/b/c").is_dir());
        assert_eq!(same.identity()?, created.identity()?);
        assert_eq!(itself.identity()?, root.identity()?);
        Ok(())
    }

    /// A symbolic link below the directory is refused rather than followed,
    /// even one to a directory, and so is a file where a directory goes
    #[test]
    fn test_create_dirs_refuses_links_and_files() -> Result<()> {
        let temp = TempDir::new()?;
        let outside = temp.path().join("outside");
        fs::create_dir(&outside)?;
        let output = temp.path().join("out");
        fs::create_dir(&output)?;
        symlink(&outside, output.join("link"))?;
        symlink(outside.join("missing"), output.join("broken"))?;
        fs::write(output.join("file"), "")?;
        let root = Root::open_ambient(&output)?;

        for (path, expected) in [
            (
                "link/new",
                format!(
                    "Refusing to follow a symbolic link in the output directory: {}",
                    output.join("link").display()
                ),
            ),
            (
                "broken",
                format!(
                    "Refusing to follow a symbolic link in the output directory: {}",
                    output.join("broken").display()
                ),
            ),
            (
                "file/new",
                format!("Not a directory: {}", output.join("file").display()),
            ),
        ] {
            let result = root.create_dirs(&RelPath::parse(path)?, |_| Ok(()));

            assert_eq!(message(result), Some(expected), "{path}");
        }
        assert_eq!(fs::read_dir(&outside)?.count(), 0);
        Ok(())
    }

    /// Each directory is checked before anything is created in it
    #[test]
    fn test_create_dirs_checks_each_directory_before_creating_in_it() -> Result<()> {
        use std::cell::RefCell;
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let checked = RefCell::new(Vec::new());

        let result = root.create_dirs(&RelPath::parse("a/b/c")?, |dir| {
            checked.borrow_mut().push(dir.path().to_path_buf());
            anyhow::ensure!(!dir.path().ends_with("b"), "refused");
            Ok(())
        });

        assert_eq!(message(result), Some("refused".to_owned()));
        assert_eq!(
            checked.into_inner(),
            [temp.path().join("a"), temp.path().join("a/b")]
        );
        assert!(!temp.path().join("a/b/c").exists());
        Ok(())
    }

    /// A directory whose attributes an access control list denies reading by
    /// its name, or that cannot be listed either, is still entered: opening
    /// it without following a link tells that it is no link
    #[cfg(target_os = "macos")]
    #[test]
    fn test_create_dirs_enters_directories_whose_attributes_are_denied() -> Result<()> {
        use crate::application::test_acl::{Denials, deny};
        let temp = TempDir::new()?;
        fs::create_dir(temp.path().join("denied"))?;
        fs::create_dir(temp.path().join("hidden"))?;
        let root = Root::open_ambient(temp.path())?;
        let denials = Denials(temp.path());
        deny(&temp.path().join("denied"), "readattr")?;
        deny(&temp.path().join("hidden"), "list,readattr")?;

        let below_denied = root.create_dirs(&RelPath::parse("denied/new")?, |_| Ok(()));
        let below_hidden = root.create_dirs(&RelPath::parse("hidden/new")?, |_| Ok(()));
        drop(denials);

        assert!(below_denied.is_ok(), "{below_denied:?}");
        assert!(below_hidden.is_ok(), "{below_hidden:?}");
        assert!(temp.path().join("denied/new").is_dir());
        assert!(temp.path().join("hidden/new").is_dir());
        Ok(())
    }

    /// Errors other than the expected "not found" and "already exists" are
    /// reported, each saying which step failed
    #[test]
    fn test_create_dirs_reports_which_step_failed() -> Result<()> {
        let temp = TempDir::new()?;
        // Without search permission, nothing in it can be opened.
        let unsearchable = temp.path().join("unsearchable");
        fs::create_dir(&unsearchable)?;
        fs::set_permissions(&unsearchable, fs::Permissions::from_mode(0o600))?;
        // Without write permission, nothing can be created in it.
        let read_only = temp.path().join("read-only");
        fs::create_dir(&read_only)?;
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o500))?;
        let root = Root::open_ambient(temp.path())?;

        let opened = root.create_dirs(&RelPath::parse("unsearchable/a")?, |_| Ok(()));
        let created = root.create_dirs(&RelPath::parse("read-only/a")?, |_| Ok(()));
        let file = Root::open_ambient(&read_only)
            .and_then(|dir| AtomicFile::create(&dir, &name("file"), PRIVATE).map(|_| ()));
        for dir in [&unsearchable, &read_only] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }

        assert_eq!(
            message(opened),
            Some(format!(
                "Failed to open directory: {}: Permission denied (os error 13)",
                unsearchable.join("a").display()
            ))
        );
        assert_eq!(
            message(created),
            Some(format!(
                "Failed to create directory: {}: Permission denied (os error 13)",
                read_only.join("a").display()
            ))
        );
        assert_eq!(
            message(file),
            Some(format!(
                "Failed to create a temporary file next to {}: Permission denied (os error 13)",
                read_only.join("file").display()
            ))
        );
        Ok(())
    }

    /// The directories missing on the way to an output directory are created
    /// through the one above each, which was checked. So a directory on the
    /// way that is swapped for a link once it is checked does not make them
    /// be created where the link leads (#200).
    #[test]
    fn test_create_ambient_creates_through_what_it_checked() -> Result<()> {
        let temp = TempDir::new()?;
        let relay = temp.path().join("relay");
        let moved = temp.path().join("moved");
        let elsewhere = temp.path().join("elsewhere");
        fs::create_dir(&relay)?;
        fs::create_dir(&elsewhere)?;
        let checked = RefCell::new(Vec::new());

        let root = Root::create_ambient(&relay.join("new/sub"), |dir| {
            checked.borrow_mut().push(dir.path().to_path_buf());
            if dir.path() == relay {
                fs::rename(&relay, &moved)?;
                symlink(&elsewhere, &relay)?;
            }
            Ok(())
        })?;

        assert!(moved.join("new/sub").is_dir());
        assert_eq!(fs::read_dir(&elsewhere)?.count(), 0);
        assert_eq!(root.path(), relay.join("new/sub"));
        let created = Root::open_ambient(&moved.join("new/sub"))?;
        assert_eq!(root.identity()?, created.identity()?);
        assert_eq!(
            checked.into_inner(),
            [relay.clone(), relay.join("new"), relay.join("new/sub")]
        );
        Ok(())
    }

    /// The part of the path that exists is opened as given, following
    /// links, as the output directory is your choice. So is `..` in the part
    /// that is created, as the system would, and `.` is passed over.
    #[test]
    fn test_create_ambient_follows_the_path_as_given() -> Result<()> {
        let temp = TempDir::new()?;
        let real = temp.path().join("real");
        fs::create_dir(&real)?;
        symlink(&real, temp.path().join("link"))?;

        let root = Root::create_ambient(&temp.path().join("link/a/./../b"), |_| Ok(()))?;

        assert!(real.join("a").is_dir());
        assert!(real.join("b").is_dir());
        assert_eq!(root.path(), temp.path().join("link/a/./../b"));
        assert_eq!(
            root.identity()?,
            Root::open_ambient(&real.join("b"))?.identity()?
        );
        let existing = Root::create_ambient(&temp.path().join("link"), |_| Ok(()))?;
        assert_eq!(existing.identity()?, Root::open_ambient(&real)?.identity()?);
        Ok(())
    }

    /// A directory that this run has just created, and that is a link by
    /// the time it is opened, was swapped by someone else, and is refused
    /// rather than followed (#200)
    #[test]
    fn test_open_new_dir_refuses_what_replaced_it() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        fs::create_dir(temp.path().join("elsewhere"))?;
        symlink(temp.path().join("elsewhere"), temp.path().join("link"))?;
        fs::write(temp.path().join("file"), "")?;

        assert_eq!(
            message(root.open_new_dir(OsStr::new("link"))),
            Some(format!(
                "Refusing to follow a symbolic link in the output directory: {}",
                temp.path().join("link").display()
            ))
        );
        assert_eq!(
            message(root.open_new_dir(OsStr::new("file"))),
            Some(format!(
                "Not a directory: {}",
                temp.path().join("file").display()
            ))
        );
        Ok(())
    }

    /// Two runs into the same output may create the same new directory at
    /// once; neither may fail because the other got there first
    #[test]
    fn test_create_dirs_tolerates_a_concurrent_creator() -> Result<()> {
        use std::sync::Barrier;
        use std::thread;
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        for round in 0..200 {
            let dirs = RelPath::parse(&format!("round-{round}/DCIM/100APPLE"))?;
            let barrier = Barrier::new(2);
            let created: Vec<_> = thread::scope(|scope| {
                let workers: Vec<_> = (0..2)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            message(root.create_dirs(&dirs, |_| Ok(())))
                        })
                    })
                    .collect();
                workers
                    .into_iter()
                    .map(thread::ScopedJoinHandle::join)
                    .collect()
            });
            for result in created {
                let result = result.map_err(|_| anyhow::anyhow!("worker panicked"))?;
                assert_eq!(result, None, "round {round}");
            }
        }
        Ok(())
    }

    /// Nothing is reached by its path, so files are written, checked and
    /// replaced however long their paths are, even beyond what the system
    /// allows for a path (#142)
    #[test]
    fn test_paths_longer_than_the_system_allows() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        // 30 levels of 201 bytes each are longer than the 1024 bytes that
        // macOS allows, and the 4096 bytes that Linux allows.
        let level = "a".repeat(200);
        let dirs = RelPath::parse(&vec![level.as_str(); 30].join("/"))?;

        let deep = root.create_dirs(&dirs, |_| Ok(()))?;
        write_file(&deep, "file.txt", "earlier", 0o600)?;
        let again = root.create_dirs(&dirs, |_| Ok(()))?;
        write_file(&again, "file.txt", "deep", 0o644)?;

        let path = again.path_of(&name("file.txt"));
        assert!(path.as_os_str().len() > 6000);
        assert!(fs::symlink_metadata(&path).is_err());
        assert!(again.identity_of(&name("file.txt"))?.is_some());
        let mut contents = String::new();
        File::from(openat(&again, "file.txt", OFlags::RDONLY, Mode::empty())?)
            .read_to_string(&mut contents)?;
        assert_eq!(contents, "deep");
        let stat = statat(&again, "file.txt", AtFlags::SYMLINK_NOFOLLOW)?;
        assert_eq!(Mode::from_raw_mode(stat.st_mode), PRIVATE);
        Ok(())
    }

    /// A file whose attributes cannot be read is identified through a
    /// descriptor, and a link whose attributes cannot be read is not
    /// followed: it is not the file it leads to, and this run never writes a
    /// link. A file that can be neither checked nor opened may be one from
    /// this run, so it is an error, while nothing at all is not.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_identity_of_files_whose_attributes_are_denied() -> Result<()> {
        use crate::application::test_acl::{Denials, deny};
        use std::io::ErrorKind;
        let dir = TempDir::new()?;
        let root = Root::open_ambient(dir.path())?;
        let file = dir.path().join("file.txt");
        fs::write(&file, "data")?;
        let expected = root.identity_of(&name("file.txt"))?;
        let unreadable = dir.path().join("unreadable.txt");
        fs::write(&unreadable, "data")?;
        let link = dir.path().join("link.txt");
        symlink(&file, &link)?;
        let denials = Denials(dir.path());
        deny(&file, "readattr")?;
        deny(&unreadable, "read,readattr")?;
        deny(&link, "readattr")?;

        let of_file = root.identity_of(&name("file.txt"));
        let of_unreadable = root.identity_of(&name("unreadable.txt"));
        let of_link = root.identity_of(&name("link.txt"));
        let of_missing = root.identity_of(&name("missing.txt"));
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

    /// Opening a pipe to identify it does not wait for a writer
    #[cfg(target_os = "macos")]
    #[test]
    fn test_identity_of_a_pipe_does_not_block() -> Result<()> {
        use crate::application::test_acl::Denials;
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
        let root = Root::open_ambient(dir.path())?;

        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(root.identity_of(&name("pipe"))));
        let identity = receiver.recv_timeout(Duration::from_secs(10));
        drop(denials);

        assert!(matches!(identity, Ok(Ok(Some(_)))), "{identity:?}");
        Ok(())
    }

    /// A temporary name that something already has, such as a link that
    /// someone placed, even one that leads nowhere, is passed over rather
    /// than written through
    #[test]
    fn test_atomic_file_passes_over_taken_names() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let pid = process::id();
        let taken = |attempt| temp.path().join(partial_name(pid, attempt));
        let missing = temp.path().join("missing");
        symlink(&missing, taken(0))?;
        fs::create_dir(taken(1))?;
        fs::write(taken(2), "someone else's")?;

        let mut file = AtomicFile::create(&root, &name("x"), PRIVATE)?;
        file.file().write_all(b"new")?;
        let temp_path = file.temp_path();
        file.commit()?;

        assert_eq!(temp_path, taken(3));
        assert!(!missing.exists());
        assert_eq!(fs::read_to_string(taken(2))?, "someone else's");
        assert_eq!(fs::read_to_string(temp.path().join("x"))?, "new");
        Ok(())
    }

    /// A file may be named like a temporary file; its temporary file must
    /// still be another one
    #[test]
    fn test_atomic_file_is_never_at_its_own_name() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let own_name = partial_name(process::id(), 0);

        let file = AtomicFile::create(&root, &name(&own_name), PRIVATE)?;

        assert_ne!(file.temp_path(), temp.path().join(&own_name));
        Ok(())
    }

    /// Where every temporary name is taken, creating the file fails
    #[test]
    fn test_atomic_file_gives_up_when_every_name_is_taken() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        for attempt in 0..TEMP_NAME_ATTEMPTS {
            fs::write(temp.path().join(partial_name(process::id(), attempt)), "")?;
        }

        let result = AtomicFile::create(&root, &name("x"), PRIVATE);

        assert_eq!(
            message(result.map(|_| ())),
            Some(format!(
                "Failed to find a free temporary name next to {}",
                temp.path().join("x").display()
            ))
        );
        Ok(())
    }

    /// A new file that is to replace a regular file has at most its
    /// permissions from the start, not only once it is moved into place.
    /// Otherwise someone could open it while it is written, and keep reading
    /// it after it is narrowed (#201).
    #[test]
    fn test_create_is_no_wider_than_the_file_it_replaces() -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let private = temp.path().join("private");
        fs::write(&private, "earlier")?;
        fs::set_permissions(&private, fs::Permissions::from_mode(0o600))?;
        symlink(&private, temp.path().join("link"))?;
        let mode_when_created = |file_name: &str| -> Result<u32> {
            let file = AtomicFile::create(&root, &name(file_name), Mode::from_raw_mode(0o666))?;
            mode_of(&file.temp_path())
        };

        // Compared with a file created the same way, so that the test holds
        // under any umask. Under one that already takes every bit from group
        // and others, only the earlier file without any permissions below
        // still tells whether the new file was narrowed.
        let reference = temp.path().join("reference");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o666)
            .open(&reference)?;
        let unnarrowed = mode_of(&reference)?;

        assert_eq!(mode_when_created("private")?, unnarrowed & 0o600);
        // A link's own permissions say nothing about the file, and the file
        // it points to is not the one being replaced.
        assert_eq!(mode_when_created("link")?, unnarrowed);
        assert_eq!(mode_when_created("absent")?, unnarrowed);

        // A file whose owner cannot open it is still replaced, as the new
        // file is written through the descriptor that created it.
        let closed = temp.path().join("closed");
        fs::write(&closed, "earlier")?;
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000))?;
        let mut file = AtomicFile::create(&root, &name("closed"), Mode::from_raw_mode(0o666))?;
        assert_eq!(mode_of(&file.temp_path())?, 0o000);
        file.file().write_all(b"new")?;
        file.commit()?;
        assert_eq!(mode_of(&closed)?, 0o000);
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o600))?;
        assert_eq!(fs::read_to_string(&closed)?, "new");
        Ok(())
    }

    /// An earlier file whose permissions cannot be read at all, as when an
    /// access control list denies reading both its attributes and its data,
    /// may be private, so the new file that replaces it is only for its
    /// owner, from the start and once in place
    #[cfg(target_os = "macos")]
    #[test]
    fn test_create_is_private_when_the_earlier_file_cannot_be_read() -> Result<()> {
        use crate::application::test_acl::{Denials, allow_attributes, deny};
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let _denials = Denials(temp.path());
        let hidden = temp.path().join("hidden");
        fs::write(&hidden, "earlier")?;
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o600))?;
        deny(&hidden, "read,readattr")?;

        let mut file = AtomicFile::create(&root, &name("hidden"), Mode::from_raw_mode(0o666))?;
        let created = mode_of(&file.temp_path())?;
        file.file().write_all(b"new")?;
        file.file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
        let result = file.commit();
        allow_attributes(temp.path())?;

        assert_eq!(created & 0o077, 0);
        result?;
        assert_eq!(mode_of(&hidden)?, 0o600);
        assert_eq!(fs::read_to_string(&hidden)?, "new");
        Ok(())
    }

    /// Replacing an earlier file never lets more people read or write it
    #[test]
    fn test_commit_keeps_narrower_permissions() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let earlier = |file_name: &str, permissions: u32| -> Result<PathBuf> {
            let path = temp.path().join(file_name);
            fs::write(&path, "earlier")?;
            fs::set_permissions(&path, fs::Permissions::from_mode(permissions))?;
            Ok(path)
        };

        // An earlier copy that its owner made private stays private.
        let private = earlier("private", 0o600)?;
        write_file(&root, "private", "new", 0o644)?;
        assert_eq!(mode_of(&private)?, 0o600);
        assert_eq!(fs::read_to_string(&private)?, "new");

        // Otherwise the new file keeps its own permissions.
        let open = earlier("open", 0o644)?;
        write_file(&root, "open", "new", 0o640)?;
        assert_eq!(mode_of(&open)?, 0o640);
        write_file(&root, "absent", "new", 0o644)?;
        assert_eq!(mode_of(&temp.path().join("absent"))?, 0o644);

        // A link's own permissions say nothing about the file, and the file
        // it points to is not the one being replaced.
        let link = temp.path().join("link");
        symlink(&private, &link)?;
        write_file(&root, "link", "new", 0o666)?;
        assert_eq!(mode_of(&link)?, 0o666);
        assert_eq!(mode_of(&private)?, 0o600);

        // The new file is narrowed through the descriptor that wrote it, so
        // whatever its own permissions, even none for its owner (#187).
        for (file_name, permissions, expected) in [
            ("write-only", 0o244, 0o200),
            ("unopenable", 0o044, 0o000),
            ("closed", 0o000, 0o000),
        ] {
            let path = earlier(file_name, 0o600)?;
            write_file(&root, file_name, "new", permissions)?;
            assert_eq!(mode_of(&path)?, expected, "{file_name}");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            assert_eq!(fs::read_to_string(&path)?, "new", "{file_name}");
        }
        Ok(())
    }

    /// Something that replaced the temporary file, where someone can write
    /// to the directory, is neither moved into place nor removed (#188). Nor
    /// are the permissions of what a link leads to changed (#183).
    #[test]
    fn test_commit_refuses_what_replaced_the_new_file() -> Result<()> {
        use std::process::Command;
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let yours = temp.path().join("yours");
        fs::write(&yours, "yours")?;
        fs::set_permissions(&yours, fs::Permissions::from_mode(0o644))?;
        let destination = temp.path().join("destination");
        fs::write(&destination, "earlier")?;
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o600))?;

        for kind in ["link", "pipe", "file"] {
            let mut file = AtomicFile::create(&root, &name("destination"), PRIVATE)?;
            file.file().write_all(b"new")?;
            file.file()
                .set_permissions(fs::Permissions::from_mode(0o644))?;
            let temp_path = file.temp_path();
            fs::remove_file(&temp_path)?;
            match kind {
                "link" => symlink(&yours, &temp_path)?,
                "pipe" => {
                    anyhow::ensure!(Command::new("mkfifo").arg(&temp_path).status()?.success());
                }
                _ => fs::write(&temp_path, "someone else's")?,
            }

            let result = file.commit();

            assert_eq!(
                message(result),
                Some(format!(
                    "{0} is no longer the file that was written; the temporary file {0} was \
                     replaced by something else, which is left there",
                    temp_path.display()
                )),
                "{kind}"
            );
            assert_eq!(fs::read_to_string(&destination)?, "earlier", "{kind}");
            assert_eq!(mode_of(&yours)?, 0o644, "{kind}");
            fs::remove_file(&temp_path)?;
        }
        Ok(())
    }

    /// A new file whose attributes cannot be read by its name, for example
    /// because an access control list denies it, is still narrowed through
    /// its own descriptor (#187). It is checked through another descriptor
    /// where it can be opened, and moved unchecked where it cannot, as
    /// before.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_commit_narrows_a_file_whose_attributes_are_denied() -> Result<()> {
        use crate::application::test_acl::{Denials, allow_attributes};
        use std::process::Command;
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let _denials = Denials(temp.path());

        for (file_name, permissions, expected) in [
            // Readable, so it can be checked through a descriptor.
            ("readable", 0o644, 0o600),
            // Only writable, so it cannot be checked, and is moved unchecked.
            ("writable", 0o200, 0o200),
            // Neither readable nor writable, so it cannot be checked either.
            ("closed", 0o000, 0o000),
        ] {
            let destination = temp.path().join(file_name);
            fs::write(&destination, "earlier")?;
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o600))?;
            let mut file = AtomicFile::create(&root, &name(file_name), PRIVATE)?;
            file.file().write_all(b"new")?;
            file.file()
                .set_permissions(fs::Permissions::from_mode(permissions))?;
            let denied = Command::new("chmod")
                .args(["+a", "everyone deny readattr"])
                .arg(file.temp_path())
                .status()?;
            anyhow::ensure!(denied.success(), "chmod failed");
            anyhow::ensure!(
                fs::symlink_metadata(file.temp_path()).is_err(),
                "still readable"
            );

            let result = file.commit();
            allow_attributes(temp.path())?;

            result?;
            assert_eq!(mode_of(&destination)?, expected, "{file_name}");
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o600))?;
            assert_eq!(fs::read_to_string(&destination)?, "new", "{file_name}");
        }
        Ok(())
    }

    /// A link whose own attributes cannot be read, swapped in for the new
    /// file, is not taken for a file whose attributes are unknown: opening
    /// it refuses it, and it is neither moved nor removed
    #[cfg(target_os = "macos")]
    #[test]
    fn test_commit_refuses_a_link_whose_attributes_are_denied() -> Result<()> {
        use crate::application::test_acl::{Denials, deny};
        use std::process::Command;
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let yours = temp.path().join("yours");
        fs::write(&yours, "yours")?;
        let destination = temp.path().join("destination");
        fs::write(&destination, "earlier")?;
        let file = AtomicFile::create(&root, &name("destination"), PRIVATE)?;
        let temp_path = file.temp_path();
        fs::remove_file(&temp_path)?;
        symlink(&yours, &temp_path)?;
        let denials = Denials(temp.path());
        deny(&temp_path, "readattr")?;

        let result = file.commit();
        // `chmod -R` does not reach a link's own access control list.
        let allowed = Command::new("chmod")
            .args(["-h", "-N"])
            .arg(&temp_path)
            .status()?;
        anyhow::ensure!(allowed.success(), "chmod failed");
        drop(denials);

        assert_eq!(
            message(result),
            Some(format!(
                "{} is no longer the file that was written",
                temp_path.display()
            ))
        );
        assert_eq!(fs::read_to_string(&destination)?, "earlier");
        assert!(fs::symlink_metadata(&temp_path)?.is_symlink());
        Ok(())
    }

    /// A new file that is discarded is removed, and the error returned as it
    /// is. Something that replaced it is left, and said so (#188).
    #[test]
    fn test_discard_removes_only_the_new_file() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;

        let mut written = AtomicFile::create(&root, &name("x"), PRIVATE)?;
        written.file().write_all(b"part of the data")?;
        let written_path = written.temp_path();
        let removed = written.discard(anyhow::anyhow!("copy failed"));
        assert_eq!(format!("{removed:#}"), "copy failed");
        assert!(fs::symlink_metadata(&written_path).is_err());

        let replaced = AtomicFile::create(&root, &name("x"), PRIVATE)?;
        let replaced_path = replaced.temp_path();
        fs::remove_file(&replaced_path)?;
        fs::write(&replaced_path, "someone else's")?;
        let left = replaced.discard(anyhow::anyhow!("copy failed"));
        assert_eq!(
            format!("{left:#}"),
            format!(
                "copy failed; the temporary file {} was replaced by something else, which is \
                 left there",
                replaced_path.display()
            )
        );
        assert_eq!(fs::read_to_string(&replaced_path)?, "someone else's");

        // One that is already gone needs no mention.
        fs::remove_file(&replaced_path)?;
        let removed_already = AtomicFile::create(&root, &name("x"), PRIVATE)?;
        fs::remove_file(removed_already.temp_path())?;
        let gone = removed_already.discard(anyhow::anyhow!("copy failed"));
        assert_eq!(format!("{gone:#}"), "copy failed");
        assert!(!temp.path().join("x").exists());
        Ok(())
    }

    /// A temporary file that cannot be removed is reported, as it may hold
    /// part of a file, for example decrypted data
    #[test]
    fn test_discard_reports_a_file_it_cannot_remove() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let mut file = AtomicFile::create(&root, &name("x"), PRIVATE)?;
        file.file().write_all(b"part of the data")?;
        let temp_path = file.temp_path();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o500))?;

        let kept = file.discard(anyhow::anyhow!("copy failed"));
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;

        assert_eq!(
            format!("{kept:#}"),
            format!(
                "copy failed; the temporary file {} could not be removed: Permission denied (os \
                 error 13)",
                temp_path.display()
            )
        );
        assert!(temp_path.exists());
        Ok(())
    }

    /// A new file that is dropped, as when writing it panicked or the task
    /// writing it was cancelled, is removed, but not what replaced it
    #[test]
    fn test_dropping_removes_only_the_new_file() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;

        let dropped = AtomicFile::create(&root, &name("x"), PRIVATE)?;
        let removed = dropped.temp_path();
        drop(dropped);
        assert!(fs::symlink_metadata(&removed).is_err());

        let swapped = AtomicFile::create(&root, &name("x"), PRIVATE)?;
        let replaced = swapped.temp_path();
        fs::remove_file(&replaced)?;
        fs::write(&replaced, "someone else's")?;
        drop(swapped);

        assert_eq!(fs::read_to_string(&replaced)?, "someone else's");
        assert!(!temp.path().join("x").exists());
        Ok(())
    }

    /// A new file that cannot be identified through its descriptor is not
    /// moved into place, and is left rather than removed, as it cannot be
    /// told from something that replaced it
    #[test]
    fn test_atomic_file_that_cannot_be_identified() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let mut file = AtomicFile::create(&root, &name("file"), PRIVATE)?;
        file.file().write_all(b"new")?;
        let temp_path = file.temp_path();
        let unknown = || -> io::Result<FileIdentity> { Err(io::Error::other("unknown")) };

        assert_eq!(
            message(file.ensure_temp_leads_to(unknown())),
            Some(format!(
                "Failed to check the new file {}: unknown",
                temp_path.display()
            ))
        );
        assert_eq!(
            file.remove_if_at_temp(unknown),
            Err(format!(
                "the temporary file {} could not be checked, and is left there: unknown",
                temp_path.display()
            ))
        );
        assert_eq!(fs::read_to_string(&temp_path)?, "new");

        // With nothing at the temporary name, there is nothing to identify
        fs::remove_file(&temp_path)?;
        assert_eq!(file.remove_if_at_temp(unknown), Ok(()));
        Ok(())
    }

    /// A disk image with the file system `fs`, such as `MS-DOS` or `ExFAT`,
    /// attached at a temporary mount point, and detached when dropped
    #[cfg(target_os = "macos")]
    struct DiskImage {
        mount: PathBuf,
        _temp: TempDir,
    }

    #[cfg(target_os = "macos")]
    impl DiskImage {
        fn attach(fs: &str) -> Result<Self> {
            let temp = TempDir::new()?;
            let image = temp.path().join("volume.dmg");
            let mount = temp.path().join("mount");
            let created = Command::new("hdiutil")
                .args([
                    "create", "-quiet", "-size", "16m", "-fs", fs, "-volname", "IDIGTEST",
                ])
                .arg(&image)
                .status()?;
            anyhow::ensure!(created.success(), "hdiutil create failed for {fs}");
            let attached = Command::new("hdiutil")
                .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
                .arg(&mount)
                .arg(&image)
                .status()?;
            anyhow::ensure!(attached.success(), "hdiutil attach failed for {fs}");
            Ok(Self { mount, _temp: temp })
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for DiskImage {
        fn drop(&mut self) {
            let detached = Command::new("hdiutil")
                .args(["detach", "-quiet", "-force"])
                .arg(&self.mount)
                .status();
            if !detached.is_ok_and(|status| status.success()) {
                eprintln!("{}: hdiutil detach failed", self.mount.display());
            }
        }
    }

    /// On FAT and exFAT, a new file's inode number changes once data is
    /// written to it, so a new file is still recognized when it is moved
    /// into place or removed (#207)
    #[cfg(target_os = "macos")]
    #[test]
    fn test_atomic_file_where_inode_numbers_change_once_written() -> Result<()> {
        for fs in ["MS-DOS", "ExFAT"] {
            let volume = DiskImage::attach(fs)?;
            // Not the volume itself, where macOS may add files of its own
            let dir = volume.mount.join("out");
            fs::create_dir(&dir)?;
            let root = Root::open_ambient(&dir)?;

            let mut committed = AtomicFile::create(&root, &name("committed"), PRIVATE)?;
            committed.file().write_all(b"new")?;
            committed.commit()?;
            assert_eq!(fs::read_to_string(dir.join("committed"))?, "new", "{fs}");
            AtomicFile::create(&root, &name("empty"), PRIVATE)?.commit()?;
            assert_eq!(fs::read_to_string(dir.join("empty"))?, "", "{fs}");

            let mut discarded = AtomicFile::create(&root, &name("discarded"), PRIVATE)?;
            discarded.file().write_all(b"part")?;
            let discarded_path = discarded.temp_path();
            let error = discarded.discard(anyhow::anyhow!("failed"));
            assert_eq!(format!("{error:#}"), "failed", "{fs}");
            assert!(!discarded_path.exists(), "{fs}");

            let mut dropped = AtomicFile::create(&root, &name("dropped"), PRIVATE)?;
            dropped.file().write_all(b"part")?;
            let dropped_path = dropped.temp_path();
            drop(dropped);
            assert!(!dropped_path.exists(), "{fs}");

            // Nor is anything that macOS keeps beside a temporary file left
            let mut names = fs::read_dir(&dir)?
                .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
                .collect::<Result<Vec<_>>>()?;
            names.retain(|name| !name.starts_with("._") || name.contains("idig-partial"));
            names.sort();
            assert_eq!(names, ["committed", "empty"], "{fs}");
        }
        Ok(())
    }

    /// A committed file is not removed when it is dropped
    #[test]
    fn test_commit_keeps_the_file() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;

        write_file(&root, "x", "new", 0o600)?;

        assert_eq!(fs::read_to_string(temp.path().join("x"))?, "new");
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }
}
