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
//! - A [`Refusal`] is an error for something refused on purpose, such as a
//!   link where none is followed, rather than an operation that failed.
//!
//! Paths are kept only to name things in messages, so a path of any length
//! works, even one longer than the system allows for a path (#142).

use anyhow::{Context as _, Result};
#[cfg(target_os = "macos")]
use rustix::fs::fstatfs;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat, chmodat, fstat, mkdirat, openat, renameat,
    statat, unlinkat,
};
use rustix::io::Errno;
use rustix::path::Arg;
use rustix::process::geteuid;
use std::error::Error as StdError;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::MetadataExt as _;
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

/// What `Root::stores_extended_attributes` asks a volume for: its
/// capabilities, which `fgetattrlist` gives only with `ATTR_VOL_INFO`
#[cfg(target_os = "macos")]
const VOLUME_CAPABILITIES: libc::attrgroup_t = libc::ATTR_VOL_INFO | libc::ATTR_VOL_CAPABILITIES;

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

/// The permission bits of every file that `AtomicFile` writes, less those
/// the umask removes: reading and writing for its owner, nothing for anyone
/// else
///
/// Files come from a backup or a device and are often private, so their
/// bits give no one else access, whatever the backup stored (#146) or an
/// earlier copy allowed. Before 0.5.0, a new copy kept no more bits than the
/// earlier copy it replaced (#137, #199, #202). That still let others read
/// it where the earlier copy was made private only by an access control list
/// (#203). A file with these bits needs no such matching. The cost is that a
/// file you shared by its permissions must be shared again after it is
/// replaced.
///
/// Only the bits are set here. A new file also gets the access control
/// entries that its directory passes on to new files, which can still let
/// others read it. A new output directory, the default, passes on none
/// (#200, #203). One written into with `--into-existing` passes on its own.
const FILE_MODE: Mode = Mode::RUSR.union(Mode::WUSR);

/// The permission bits of a new output directory, whatever the umask: open
/// only to you, on a volume that keeps them (#200, #212)
const NEW_OUTPUT_MODE: Mode = Mode::RWXU;

/// The permission bits of a new directory, less those the umask removes
const DIR_MODE: Mode = Mode::RWXU.union(Mode::RWXG).union(Mode::RWXO);

/// How `Root::create_new_file` creates a file: for writing, only where
/// nothing is, not even a link
const NEW_FILE_FLAGS: OFlags = OFlags::WRONLY
    .union(OFlags::CREATE)
    .union(OFlags::EXCL)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// The permission bits of a file that `Root::create_new_file` creates, less
/// those the umask removes, as `File::create` gives
const NEW_FILE_MODE: Mode = Mode::RUSR
    .union(Mode::WUSR)
    .union(Mode::RGRP)
    .union(Mode::WGRP)
    .union(Mode::ROTH)
    .union(Mode::WOTH);

/// An error for something refused on purpose, such as a symbolic link
/// where none is followed or a path that leaves its directory, rather than
/// an operation that failed
///
/// `device backup` fails a backup in which it refused a request from the
/// device, even if the device then reports success, as a refusal means
/// that the device, or someone else, asked for what a backup never needs.
#[derive(Debug)]
pub struct Refusal(String);

impl Refusal {
    /// The error for refusing what `message` says
    pub fn error(message: impl Into<String>) -> anyhow::Error {
        anyhow::Error::new(Self(message.into()))
    }

    /// Whether `error`, or an error that caused it, is a refusal
    pub fn is_in(error: &anyhow::Error) -> bool {
        error.chain().any(<dyn StdError>::is::<Self>)
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl StdError for Refusal {}

/// One name in a directory: not empty, `.` or `..`, and without `/` or NUL
///
/// Only [`Name::parse`], [`RelPath`] and [`AtomicFile`] make one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Name(String);

impl Name {
    /// Returns `text` as one name in a directory
    ///
    /// # Errors
    /// Returns an error if `text` is empty, `.` or `..`, or holds `/` or NUL
    pub fn parse(text: &str) -> Result<Self> {
        anyhow::ensure!(
            !matches!(text, "" | "." | ".."),
            "Refusing \"{text}\" as a name in a directory"
        );
        anyhow::ensure!(
            !text.contains(['/', '\0']),
            "Refusing a name with / or a NUL character: {text}"
        );
        Ok(Self(text.to_owned()))
    }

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
        if path.starts_with('/') || path.split('/').any(|part| part == "..") {
            return Err(Refusal::error(format!(
                "Refusing a path that leaves the directory it is in: {path}"
            )));
        }
        if path.contains('\0') {
            return Err(Refusal::error(format!(
                "Refusing a path with a NUL character: {path}"
            )));
        }
        let names = path
            .split('/')
            .filter(|part| !matches!(*part, "" | "."))
            .map(|part| Name(part.to_owned()))
            .collect();
        Ok(Self { names })
    }

    /// This path, below the directory `name` instead
    #[must_use]
    pub fn below(mut self, name: Name) -> Self {
        self.names.insert(0, name);
        self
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
            _ => Err(Refusal::error(format!(
                "Refusing a path that does not end in a name: {path}"
            ))),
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

    /// The identity of the file whose attributes are `metadata`
    pub fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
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
    /// This is what `--into-existing` does. It keeps a known gap: a link
    /// that someone who can write to a directory on the way puts there
    /// before it is opened, or before a missing directory is created at its
    /// name, is followed, as before (#200). [`Root::create_new_ambient`],
    /// the default, closes it.
    ///
    /// # Errors
    /// Returns an error if something other than a directory is at `path`, a
    /// directory cannot be created, opened or checked, or `check` fails
    pub fn create_ambient(path: &Path, check: impl Fn(&Self) -> Result<()>) -> Result<Self> {
        let (existing, missing) = split_existing(path);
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

    /// Creates the output directory at `path`, which must not exist yet,
    /// and the directories on the way to it that are missing, and opens it
    ///
    /// This is the default for `extract` and `device pull` from 0.5.0
    /// (#200). Nothing that was there before is reached below the output
    /// directory, so no earlier file can be replaced, and nothing that
    /// someone else put there is followed. The access control entries that
    /// the output directory inherited from the directory above are removed
    /// before anything is created in it, and it is given the permission
    /// bits `0700`, whatever the umask. So nothing created in it inherits
    /// any entries, and only its permission bits decide who else can reach
    /// in (#203), on a volume that keeps them (#212).
    ///
    /// Until they are removed, those entries may let others in for an
    /// instant, and someone who can write to the directory above can put
    /// something else at its name before it is opened. So the directory
    /// must still be empty afterwards, and yours. Its permission bits are
    /// set afterwards, so whatever they were changed to in that instant does
    /// not stay, and neither do those of an empty directory of yours that
    /// was put in its place. Known gap: a descriptor that someone opened in
    /// that instant may still list the names in it (#209).
    ///
    /// The part of `path` that exists is opened as with
    /// [`Root::open_ambient`], following links, as it is your choice. A link
    /// that someone who can write to a directory on the way put there can
    /// still decide where the new directory is made, but not what it
    /// replaces. Each missing directory is created through the one above it
    /// and opened without following a link, also one that someone else
    /// created in the meantime. Anything at the output directory's own name
    /// is refused, even if it appears only after `path` was looked at.
    /// `check` is called with each directory before anything is created in
    /// it, and with the last.
    ///
    /// Such a link could also lead to a volume that someone else mounted,
    /// such as a disk image that they attached, where they can read whatever
    /// is written. So each directory's volume is checked before anything is
    /// created in it, and so is that of the new directory itself, which
    /// covers a volume mounted at its name (#212). See [`Volume`] for what
    /// passes.
    ///
    /// # Errors
    /// Returns an error if anything is at `path`, `path` ends in `..`, a
    /// directory cannot be created, opened or checked, a directory is on a
    /// volume that someone else mounted, its inherited access control
    /// entries cannot be removed, or `check` fails
    pub fn create_new_ambient(path: &Path, check: impl Fn(&Self) -> Result<()>) -> Result<Self> {
        Self::create_new_ambient_for(geteuid().as_raw(), path, check)
    }

    /// [`Root::create_new_ambient`] for the user `you`, which tests vary
    fn create_new_ambient_for(
        you: u32,
        path: &Path,
        check: impl Fn(&Self) -> Result<()>,
    ) -> Result<Self> {
        let already_exists = || {
            anyhow::anyhow!(
                "Output directory already exists: {}; name a new one, or pass \
                 --into-existing to write into it",
                path.display()
            )
        };
        let (existing, mut missing) = split_existing(path);
        // `missing` is from the end of `path`, so its first entry is the
        // output directory's own name. A path that ends in `..` names a
        // directory that exists.
        let Some(Component::Normal(name)) = (!missing.is_empty()).then(|| missing.remove(0)) else {
            return Err(already_exists());
        };
        let mut current = Self::open_ambient(existing)?;
        current.ensure_on_a_volume_of(you)?;
        check(&current)?;
        for component in missing.into_iter().rev() {
            current = match component {
                Component::Normal(on_the_way) => match mkdirat(&current.fd, on_the_way, DIR_MODE) {
                    // Created in the meantime: opened only if it is a
                    // directory, not followed if it is a link
                    Ok(()) | Err(Errno::EXIST) => current.open_new_dir(on_the_way)?,
                    Err(error) => {
                        return Err(io::Error::from(error)).with_context(|| {
                            format!("Failed to create output directory: {}", path.display())
                        });
                    }
                },
                // `..`, which the system resolves from where the directory
                // really is
                other => current.open_ambient_dir(other.as_os_str())?,
            };
            current.ensure_on_a_volume_of(you)?;
            check(&current)?;
        }
        match mkdirat(&current.fd, name, NEW_OUTPUT_MODE) {
            Ok(()) => {}
            Err(Errno::EXIST) => return Err(already_exists()),
            Err(error) => {
                return Err(io::Error::from(error)).with_context(|| {
                    format!("Failed to create output directory: {}", path.display())
                });
            }
        }
        let output = current.open_new_dir(name)?;
        output.ensure_on_a_volume_of(you).with_context(|| {
            format!(
                "Refusing the new output directory {}, which is left there",
                path.display()
            )
        })?;
        // Then, as an inherited entry may deny you reading the directory's
        // attributes, or listing it, which the checks after need
        clear_access_control_list(output.fd.as_fd()).with_context(|| {
            format!(
                "Failed to remove the access control entries that {} inherited, which is left \
                 there, empty",
                path.display()
            )
        })?;
        output.make_private()?;
        output.ensure_empty()?;
        check(&output)?;
        Ok(Self {
            fd: output.fd,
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

    /// Fails if this directory is on a volume that someone other than root
    /// or `you` mounted (#212)
    fn ensure_on_a_volume_of(&self, you: u32) -> Result<()> {
        let volume = Volume::of(self.fd.as_fd())
            .with_context(|| format!("Failed to check the volume of {}", self.path.display()))?;
        volume.map_or(Ok(()), |volume| volume.ensure_mounted_by(you, &self.path))
    }

    /// Gives this directory, which this run has just created, the
    /// permission bits `0700`, unless it has them, and fails if it is not
    /// yours
    ///
    /// They are set whatever the umask, so that you can list the directory
    /// even where the umask removes that, and whatever someone who could
    /// change them before the inherited entries were removed set (#209). A
    /// directory that is not yours was put in its place by someone else,
    /// and is refused. Its access control entries may have been removed
    /// already, where its owner let you do that. On a volume that ignores
    /// ownership, everything is reported as yours, so this check finds
    /// nothing there (#212).
    fn make_private(&self) -> Result<()> {
        let context = || format!("Failed to make {} private", self.path.display());
        let stat = fstat(&self.fd)
            .map_err(io::Error::from)
            .with_context(context)?;
        if stat.st_uid != geteuid().as_raw() {
            return Err(anyhow::anyhow!(
                "Someone else put a directory of theirs at {} in place of the new output \
                 directory; it is left there",
                self.path.display()
            ));
        }
        // Through `.`, as `fchmod` refuses a descriptor that is open only
        // for searching on Linux, where tests run too
        if Mode::from_raw_mode(stat.st_mode) != NEW_OUTPUT_MODE {
            chmodat(&self.fd, ".", NEW_OUTPUT_MODE, AtFlags::empty())
                .map_err(io::Error::from)
                .with_context(context)?;
        }
        Ok(())
    }

    /// Fails if anything is in this directory, which this run has just
    /// created, so that someone else put it there
    ///
    /// It is listed through a descriptor opened for reading it now. The one
    /// this run holds may be open only for searching it, where an inherited
    /// entry denied listing it when it was opened (`open_dir`).
    fn ensure_empty(&self) -> Result<()> {
        let context = || {
            format!(
                "Failed to check that the new output directory {} is empty",
                self.path.display()
            )
        };
        let entries = openat(&self.fd, ".", READ_DIR_FLAGS, Mode::empty())
            .and_then(Dir::new)
            .map_err(io::Error::from)
            .with_context(context)?;
        for entry in entries {
            let entry = entry.map_err(io::Error::from).with_context(context)?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                return Err(anyhow::anyhow!(
                    "Someone else put {} in the new output directory {} before the access \
                     control entries it inherited were removed; both are left there",
                    String::from_utf8_lossy(name),
                    self.path.display()
                ));
            }
        }
        Ok(())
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

    /// Whether the volume of this directory stores a file's extended
    /// attributes with the file
    ///
    /// On one that cannot, such as exFAT, FAT or some SMB shares, macOS keeps
    /// them in a file named `._name` beside the file `name`, and moves that
    /// file along when the file is moved or renamed (#154). The volume says
    /// which it is through `VOL_CAP_INT_EXTENDED_ATTR`. One that does not say
    /// is taken to be one that cannot.
    ///
    /// # Errors
    /// Returns the error from reading the volume's capabilities
    pub fn stores_extended_attributes(&self) -> io::Result<bool> {
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd as _;
            /// What `fgetattrlist` writes for `ATTR_VOL_CAPABILITIES`: the
            /// length of what it wrote, then the capabilities
            #[repr(C)]
            struct Capabilities {
                length: u32,
                capabilities: libc::vol_capabilities_attr_t,
            }
            let mut list = libc::attrlist {
                bitmapcount: libc::ATTR_BIT_MAP_COUNT,
                reserved: 0,
                commonattr: 0,
                volattr: VOLUME_CAPABILITIES,
                dirattr: 0,
                fileattr: 0,
                forkattr: 0,
            };
            let mut buffer = Capabilities {
                length: 0,
                capabilities: libc::vol_capabilities_attr_t {
                    capabilities: [0; 4],
                    valid: [0; 4],
                },
            };
            // SAFETY: `list` and `buffer` live for the call, the size given
            // is that of `buffer`, and `fgetattrlist` writes no more than
            // that. Both are plain integers, for which any bits are valid.
            let result = unsafe {
                libc::fgetattrlist(
                    self.fd.as_raw_fd(),
                    (&raw mut list).cast(),
                    (&raw mut buffer).cast(),
                    size_of::<Capabilities>(),
                    0,
                )
            };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
            // The bit counts only where the volume says that it is valid.
            let interfaces = |set: [u32; 4]| {
                set.get(libc::VOL_CAPABILITIES_INTERFACES)
                    .copied()
                    .unwrap_or_default()
            };
            let capabilities = buffer.capabilities;
            Ok(interfaces(capabilities.capabilities)
                & interfaces(capabilities.valid)
                & libc::VOL_CAP_INT_EXTENDED_ATTR
                != 0)
        }
        // Linux, where only the tests run, keeps no `._name` files.
        #[cfg(not(target_os = "macos"))]
        Ok(true)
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
    pub fn stat_of(&self, name: &Name) -> io::Result<Option<Stat>> {
        self.stat_at(name.as_str())
    }

    /// [`Root::stat_of`] for any name in this directory, such as one listed
    /// by [`Root::entries`]
    fn stat_at<P: Arg + Copy>(&self, name: P) -> io::Result<Option<Stat>> {
        match statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(stat)),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => match openat(&self.fd, name, PEEK_FLAGS, Mode::empty()) {
                Ok(opened) => Ok(Some(fstat(opened)?)),
                // `NOFOLLOW` refuses a link with `ELOOP`.
                Err(Errno::LOOP) => Ok(None),
                Err(_) => Err(error.into()),
            },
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
        let mut current = self.duplicate()?;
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

    /// Another descriptor for this directory
    fn duplicate(&self) -> Result<Self> {
        Ok(Self {
            fd: self
                .fd
                .try_clone()
                .with_context(|| format!("Failed to open {}", self.path.display()))?,
            path: self.path.clone(),
        })
    }

    /// Opens the directories along `dirs` below this one, one at a time,
    /// without creating any, and returns the last one with the identities of
    /// those opened on the way, or `None` if one is missing
    ///
    /// Each is opened through the one above it without following a link, as
    /// in [`Root::create_dirs`]. The identities are of the directories below
    /// this one, the last included, for a caller to tell whether something
    /// lies on the way. A directory whose attributes cannot be read even
    /// through its descriptor is left out of them.
    ///
    /// # Errors
    /// Returns an error if a directory on the way is a link or not a
    /// directory, or cannot be opened or checked
    pub fn open_dirs(&self, dirs: &RelPath) -> Result<Option<(Self, Vec<FileIdentity>)>> {
        let mut current = self.duplicate()?;
        let mut identities = Vec::new();
        for name in &dirs.names {
            let opened = current.open_subdir(name);
            if matches!(opened, Err(Errno::NOENT)) {
                return Ok(None);
            }
            current = current.opened_subdir(OsStr::new(name.as_str()), opened)?;
            if let Some(identity) = current
                .identity()
                .with_context(|| format!("Failed to check {}", current.path.display()))?
            {
                identities.push(identity);
            }
        }
        Ok(Some((current, identities)))
    }

    /// The names in this directory, other than `.` and `..`
    ///
    /// # Errors
    /// Returns an error if the directory cannot be listed
    pub fn entries(&self) -> Result<Vec<OsString>> {
        let context = || format!("Failed to list {}", self.path.display());
        let listing = openat(&self.fd, ".", READ_DIR_FLAGS, Mode::empty())
            .and_then(Dir::new)
            .map_err(io::Error::from)
            .with_context(context)?;
        let mut names = Vec::new();
        for entry in listing {
            let entry = entry.map_err(io::Error::from).with_context(context)?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push(OsStr::from_bytes(name).to_owned());
            }
        }
        Ok(names)
    }

    /// The attributes of what is at `name` in this directory, a name that
    /// [`Root::entries`] listed, as [`Root::stat_of`] reads them
    ///
    /// # Errors
    /// Returns the error from [`Root::stat_of`]
    pub fn stat_of_entry(&self, name: &OsStr) -> io::Result<Option<Stat>> {
        self.stat_at(name)
    }

    /// Removes what is at `name` in this directory, without following a
    /// link: a file or a link, or a directory with everything in it, and
    /// returns whether something was there
    ///
    /// A link in the directory is removed, not followed. Directories are
    /// opened one at a time through the one above, so no path has to fit
    /// the system's limit.
    ///
    /// # Errors
    /// Returns an error if something cannot be checked, opened or removed.
    /// What was removed before then stays removed.
    pub fn remove(&self, name: &Name) -> Result<bool> {
        let name = OsStr::new(name.as_str());
        let Some(stat) = self
            .stat_at(name)
            .with_context(|| format!("Failed to check {}", self.path.join(name).display()))?
        else {
            return Ok(false);
        };
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            self.unlink(name, AtFlags::empty())?;
            return Ok(true);
        }
        // The directories being emptied, each with its name in the one above
        // and what is left to remove in it, deepest last. A tree of any depth
        // takes no more than a descriptor for each level.
        let mut pending = vec![self.removing(name)?];
        while let Some((dir, _, left)) = pending.last_mut() {
            let Some(entry) = left.pop() else {
                if let Some((_, emptied, _)) = pending.pop() {
                    let parent = pending.last().map_or(self, |(parent, _, _)| parent);
                    parent.unlink(&emptied, AtFlags::REMOVEDIR)?;
                }
                continue;
            };
            let is_dir = dir
                .stat_at(entry.as_os_str())
                .with_context(|| format!("Failed to check {}", dir.path.join(&entry).display()))?
                .is_some_and(|found| FileType::from_raw_mode(found.st_mode) == FileType::Directory);
            if is_dir {
                let inner = dir.removing(&entry)?;
                pending.push(inner);
            } else {
                dir.unlink(&entry, AtFlags::empty())?;
            }
        }
        Ok(true)
    }

    /// Opens the directory `name` in this one, without following a link, to
    /// remove what is in it
    fn removing(&self, name: &OsStr) -> Result<(Self, OsString, Vec<OsString>)> {
        let dir = self.opened_subdir(name, open_dir(&self.fd, name, OFlags::NOFOLLOW))?;
        let entries = dir.entries()?;
        Ok((dir, name.to_owned(), entries))
    }

    /// Removes the entry `name` in this directory, with `flags` such as
    /// `REMOVEDIR`
    fn unlink(&self, name: &OsStr, flags: AtFlags) -> Result<()> {
        unlinkat(&self.fd, name, flags)
            .map_err(io::Error::from)
            .with_context(|| format!("Failed to remove {}", self.path.join(name).display()))
    }

    /// Moves `from` in this directory to `to` in `to_dir`, by name, replacing
    /// a file or an empty directory there as the system does
    ///
    /// # Errors
    /// Returns an error if the system refuses the move
    pub fn rename(&self, from: &Name, to_dir: &Self, to: &Name) -> Result<()> {
        renameat(&self.fd, from.as_str(), &to_dir.fd, to.as_str())
            .map_err(io::Error::from)
            .with_context(|| {
                format!(
                    "Failed to move {} to {}",
                    self.path_of(from).display(),
                    to_dir.path_of(to).display()
                )
            })
    }

    /// Creates a new file at `name` in this directory, where nothing is, not
    /// even a link, with the permission bits that `File::create` gives
    ///
    /// # Errors
    /// Returns an error if something is at `name`, or the file cannot be
    /// created
    pub fn create_new_file(&self, name: &Name) -> Result<File> {
        openat(&self.fd, name.as_str(), NEW_FILE_FLAGS, NEW_FILE_MODE)
            .map(File::from)
            .map_err(io::Error::from)
            .with_context(|| format!("Failed to create {}", self.path_of(name).display()))
    }
}

/// Splits `path` into the longest part of it that exists, following links,
/// and the components after it, last first
///
/// Something whose attributes cannot be read, for example because an access
/// control list denies it, is taken to be there.
fn split_existing(path: &Path) -> (&Path, Vec<Component<'_>>) {
    let mut existing = path;
    let mut missing = Vec::new();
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
    (existing, missing)
}

/// The volume that a directory is on, as `fstatfs` reports it (#212)
///
/// A new output directory is refused on a volume that someone other than
/// root or you mounted, such as a disk image that they attached: they can
/// read whatever is written there, through the image file or by attaching
/// it again with ownership ignored. A volume that root or you mounted
/// passes: the system's own, and the drives that you attach. That does not
/// make such a volume keep the directory private:
///
/// - A FAT or exFAT volume keeps no permissions or access control lists.
/// - A volume that ignores ownership, as external drives often do, reports
///   everything on it as yours. It is not refused for that, as that would
///   refuse most of them.
/// - The server of a network share can read whatever is written to it.
/// - Root's volumes pass because root can read everything anyway. That
///   says nothing of who can read the image, drive or share behind such a
///   volume, such as a network share that the automounter mounted.
///
/// A drive that someone else attached is refused too. `--into-existing`
/// can still write there.
///
/// The check is made while the output directory is created, not later. A
/// volume mounted below the output directory afterwards is not checked:
/// mounting one there takes reaching into the output directory, which its
/// permissions refuse to others on a volume that keeps them. Where they do
/// not, as above, whoever can mount there can read the output anyway.
#[derive(Debug)]
struct Volume {
    /// The user who mounted it: root for the system's own volumes
    owner: u32,
    /// Where it is mounted, for messages
    mount_point: PathBuf,
}

impl Volume {
    /// The volume of the directory open as `fd`, or `None` on a system that
    /// does not say who mounted a volume, as Linux, where only tests run
    #[cfg(target_os = "macos")]
    fn of(fd: BorrowedFd<'_>) -> io::Result<Option<Self>> {
        let stat = fstatfs(fd)?;
        let mount_point = stat
            .f_mntonname
            .iter()
            .map(|&byte| u8::from_ne_bytes(byte.to_ne_bytes()))
            .take_while(|&byte| byte != 0)
            .collect();
        Ok(Some(Self {
            owner: stat.f_owner,
            mount_point: PathBuf::from(OsString::from_vec(mount_point)),
        }))
    }

    /// The volume of the directory open as `fd`, or `None` on a system that
    /// does not say who mounted a volume, as Linux, where only tests run
    #[cfg(not(target_os = "macos"))]
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the same signature as on macOS, where it can fail"
    )]
    fn of(_fd: BorrowedFd<'_>) -> io::Result<Option<Self>> {
        Ok(None)
    }

    /// Fails unless root or `you` mounted this volume, which `dir` is on
    fn ensure_mounted_by(&self, you: u32, dir: &Path) -> Result<()> {
        if self.owner == 0 || self.owner == you {
            return Ok(());
        }
        Err(anyhow::anyhow!(
            "{} is on a volume that someone else (user ID {}) mounted at {}, who could read \
             whatever is written there; name an output directory on a volume that you or the \
             system mounted",
            dir.display(),
            self.owner,
            self.mount_point.display()
        ))
    }
}

/// Removes every entry from the access control list of the file or
/// directory open as `fd`, such as those it inherited when it was created
///
/// Lookups through a directory are checked against its list as it is then,
/// so someone who opened the directory before the entries were removed
/// cannot use them to reach into it afterwards.
///
/// # Errors
/// Returns the error from setting the list, unless the volume has no access
/// control lists, and so nothing to remove
fn clear_access_control_list(fd: BorrowedFd<'_>) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{c_int, c_void};
        use std::os::fd::AsRawFd as _;
        // From `<sys/acl.h>`, in the system library, which the `libc`
        // crate does not declare for macOS
        unsafe extern "C" {
            fn acl_init(count: c_int) -> *mut c_void;
            fn acl_set_fd(fd: c_int, acl: *mut c_void) -> c_int;
            fn acl_free(object: *mut c_void) -> c_int;
        }
        // SAFETY: `acl_init` takes no pointer, and returns a new, empty list
        // or null.
        let acl = unsafe { acl_init(0) };
        if acl.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `acl` is the list just made, and `fd` stays open for the
        // call.
        let set = unsafe { acl_set_fd(fd.as_raw_fd(), acl) };
        let error = (set != 0).then(io::Error::last_os_error);
        // SAFETY: `acl` came from `acl_init`, and is freed once, after its
        // last use.
        unsafe { acl_free(acl) };
        if let Some(error) = error.filter(|error| !has_no_access_control_lists(error)) {
            return Err(error);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = fd;
    Ok(())
}

/// Whether `error`, from setting an access control list, means that the
/// volume has none
///
/// Only for macOS, where the two codes differ, and the lists are removed.
#[cfg(target_os = "macos")]
fn has_no_access_control_lists(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::EOPNOTSUPP))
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
    Refusal::error(format!(
        "Refusing to follow a symbolic link in the output directory: {}",
        path.display()
    ))
}

/// A new file that replaces the one at its name only once it is complete
///
/// It is created at a temporary name next to its destination, where nothing
/// is yet, so it never writes through a link or into a file that someone
/// placed there. From the start, its permission bits ([`FILE_MODE`]) give no
/// one but its owner access, so that no one else can open it while it is
/// written, unless its directory passes on an access control list that
/// allows them. [`AtomicFile::commit`] renames it into place: a link or hard
/// link at the destination is replaced, not written through, and until then
/// an earlier copy is kept. A file that is not committed is removed, unless
/// something else has taken its name (#188). One being written when idig is
/// stopped is still left behind (#139).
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
    /// at `name` there, with the permission bits of [`FILE_MODE`] whatever is
    /// at `name`
    ///
    /// A temporary name that something already has, such as a link that
    /// someone placed, is passed over, and so is `name` itself, even if it is
    /// named like a temporary file.
    ///
    /// On a volume that keeps extended attributes in `._name` files, macOS
    /// writes those of the temporary file at its name with `._` in front, over
    /// any file there, such as one that this run wrote (#154). So on such a
    /// volume, a temporary name is also passed over if that name is taken, or
    /// is `name`. Where the volume cannot be checked, it is taken to be one.
    ///
    /// # Errors
    /// Returns an error if no temporary name is free, or the file cannot be
    /// created
    pub fn create(dir: &'dir Root, name: &Name) -> Result<Self> {
        let pid = process::id();
        for attempt in 0..TEMP_NAME_ATTEMPTS {
            let temp = Name(partial_name(pid, attempt));
            if temp == *name {
                continue;
            }
            // Something there that cannot even be checked counts as taken.
            // Such volumes may not tell apart names that differ in case.
            let attributes = Name(format!("._{}", temp.0));
            let in_the_way = attributes.0.eq_ignore_ascii_case(&name.0)
                || !matches!(dir.stat_of(&attributes), Ok(None));
            if in_the_way && !dir.stores_extended_attributes().unwrap_or(false) {
                continue;
            }
            let fd = match openat(&dir.fd, temp.as_str(), CREATE_FLAGS, FILE_MODE) {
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
    /// The temporary name must still lead to this file. Something else that
    /// someone swapped in, where they can write to the directory, is refused
    /// rather than moved into place. If the attributes at the temporary name
    /// cannot be read at all, for example because an access control list
    /// denies them and the file's permissions deny reading it, it is moved
    /// unchecked, as before. The rename itself is done by name, so something
    /// swapped in just before it is still moved (#198).
    ///
    /// # Errors
    /// Returns an error if the temporary name leads to something else, or
    /// the rename fails. The new file is then removed, as with
    /// [`AtomicFile::discard`].
    pub fn commit(mut self) -> Result<()> {
        let committed = self.ensure_unreplaced().and_then(|()| {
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
    #[cfg(target_os = "macos")]
    use crate::application::test_disk_image::DiskImage;
    use assert_fs::TempDir;
    use pretty_assertions::assert_eq;
    use std::cell::RefCell;
    use std::fs;
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    fn name(text: &str) -> Name {
        Name(text.to_owned())
    }

    fn message<T>(result: Result<T>) -> Option<String> {
        result.err().map(|error| format!("{error:#}"))
    }

    fn mode_of(path: &Path) -> Result<u32> {
        Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o7777)
    }

    /// Writes `contents` to `name` in `dir` through an `AtomicFile`, and
    /// commits it
    fn write_file(dir: &Root, file_name: &str, contents: &str) -> Result<()> {
        let mut file = AtomicFile::create(dir, &name(file_name))?;
        file.file().write_all(contents.as_bytes())?;
        file.commit()
    }

    /// The permission bits of a file created with `0600` under the current
    /// umask, from a file created that way by the standard library, so that
    /// tests hold under any umask. It does not use `FILE_MODE`, so that a
    /// wider `FILE_MODE` fails the tests.
    fn private_mode(dir: &Path) -> Result<u32> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let reference = dir.join("reference");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&reference)?;
        let mode = mode_of(&reference)?;
        fs::remove_file(&reference)?;
        Ok(mode)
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

    /// A name such as a domain's is taken as it is, with spaces, dots or
    /// backslashes, but only if it is one name in a directory (#152)
    #[test]
    fn test_name_parse_takes_one_name_only() -> Result<()> {
        for text in [
            "HomeDomain",
            "AppDomain-com.example",
            "with space",
            " ",
            "...",
            ".hidden",
            "a\\b",
            "\u{e9}",
        ] {
            assert_eq!(Name::parse(text)?, name(text), "{text:?}");
        }
        for text in ["", ".", ".."] {
            assert_eq!(
                message(Name::parse(text)),
                Some(format!("Refusing \"{text}\" as a name in a directory")),
                "{text:?}"
            );
        }
        for text in ["a/b", "/", "/a", "a/", "../a", "a\0b", "\0"] {
            assert_eq!(
                message(Name::parse(text)),
                Some(format!("Refusing a name with / or a NUL character: {text}")),
                "{text:?}"
            );
        }
        Ok(())
    }

    /// `below` puts a path below a directory, as the first of its names, and
    /// keeps the rest in order (#152)
    #[test]
    fn test_rel_path_below_a_name() -> Result<()> {
        assert_eq!(
            RelPath::parse("Library/Preferences")?.below(name("HomeDomain")),
            RelPath::parse("HomeDomain/Library/Preferences")?
        );
        assert_eq!(
            RelPath::default().below(name("HomeDomain")),
            RelPath::parse("HomeDomain")?
        );
        assert_eq!(
            RelPath::parse("b")?.below(name("a")).below(name("top")),
            RelPath::parse("top/a/b")?
        );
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

    /// Refusals are told apart from operations that failed, also once
    /// context is added
    #[test]
    fn test_refusals_are_told_apart() -> Result<()> {
        let temp = TempDir::new()?;
        symlink(temp.path(), temp.path().join("link"))?;
        let root = Root::open_ambient(temp.path())?;

        let leaving = RelPath::parse("a/../b").err();
        let not_a_name = RelPath::parse_file("a/").err();
        let link = root
            .create_dirs(&RelPath::parse("link/inner")?, |_| Ok(()))
            .err()
            .map(|error| error.context("Failed to back up"));
        let failed = root.rename(&name("missing"), &root, &name("moved")).err();

        for refused in [&leaving, &not_a_name, &link] {
            assert!(refused.as_ref().is_some_and(Refusal::is_in), "{refused:?}");
        }
        assert!(
            failed.as_ref().is_some_and(|error| !Refusal::is_in(error)),
            "{failed:?}"
        );
        Ok(())
    }

    /// Existing directories are opened without creating any, and the
    /// identities of those on the way are given
    #[test]
    fn test_open_dirs_opens_what_exists() -> Result<()> {
        let temp = TempDir::new()?;
        fs::create_dir_all(temp.path().join("a/b"))?;
        fs::write(temp.path().join("a/file"), "data")?;
        symlink(temp.path().join("a"), temp.path().join("link"))?;
        let root = Root::open_ambient(temp.path())?;
        let identity = |path: &str| -> Result<FileIdentity> {
            Ok(FileIdentity::from_metadata(&fs::metadata(
                temp.path().join(path),
            )?))
        };

        let opened = root.open_dirs(&RelPath::parse("a/b")?)?;
        let itself = root.open_dirs(&RelPath::default())?;
        let missing = root.open_dirs(&RelPath::parse("a/missing/c")?)?;

        let (below, on_the_way) = opened.context("a/b is there")?;
        assert_eq!(below.path(), temp.path().join("a/b"));
        assert_eq!(on_the_way, [identity("a")?, identity("a/b")?]);
        let (same, none_on_the_way) = itself.context("the directory is there")?;
        assert_eq!(same.identity()?, root.identity()?);
        assert_eq!(none_on_the_way, []);
        assert!(missing.is_none());
        assert!(!temp.path().join("a/missing").exists());
        for path in ["link/b", "a/file/c"] {
            assert!(root.open_dirs(&RelPath::parse(path)?).is_err(), "{path}");
        }
        Ok(())
    }

    /// A directory is listed by its names, without `.` and `..`
    #[test]
    fn test_entries_lists_names() -> Result<()> {
        let temp = TempDir::new()?;
        fs::create_dir(temp.path().join("dir"))?;
        fs::write(temp.path().join("file"), "data")?;
        symlink("nowhere", temp.path().join("link"))?;
        let root = Root::open_ambient(temp.path())?;

        let mut names = root.entries()?;
        names.sort();

        assert_eq!(names, ["dir", "file", "link"]);
        let link = root.stat_of_entry(OsStr::new("link"))?.context("missing")?;
        assert_eq!(FileType::from_raw_mode(link.st_mode), FileType::Symlink);
        Ok(())
    }

    /// Removing a directory removes what is in it, and a link in it rather
    /// than what it leads to
    #[test]
    fn test_remove_removes_trees_without_following_links() -> Result<()> {
        let temp = TempDir::new()?;
        let outside = temp.path().join("outside");
        fs::create_dir_all(outside.join("kept"))?;
        fs::write(outside.join("kept/file"), "kept")?;
        let dir = temp.path().join("dir");
        fs::create_dir_all(dir.join("tree/a/b"))?;
        fs::write(dir.join("tree/a/b/file"), "data")?;
        fs::write(dir.join("tree/file"), "data")?;
        symlink(&outside, dir.join("tree/a/link"))?;
        symlink(&outside, dir.join("link"))?;
        fs::write(dir.join("file"), "data")?;
        let root = Root::open_ambient(&dir)?;

        let tree = root.remove(&name("tree"))?;
        let link = root.remove(&name("link"))?;
        let file = root.remove(&name("file"))?;
        let missing = root.remove(&name("missing"))?;

        assert_eq!([tree, link, file, missing], [true, true, true, false]);
        assert_eq!(fs::read_dir(&dir)?.count(), 0);
        assert_eq!(fs::read_to_string(outside.join("kept/file"))?, "kept");
        Ok(())
    }

    /// A tree deeper than a path can be long is removed, as each directory
    /// is reached through the one above it
    #[test]
    fn test_remove_removes_deep_trees() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let deep = vec!["deep"; 300].join("/");
        let last = root.create_dirs(&RelPath::parse(&deep)?, |_| Ok(()))?;
        drop(last.create_new_file(&name("file"))?);

        assert!(root.remove(&name("deep"))?);

        assert_eq!(fs::read_dir(temp.path())?.count(), 0);
        Ok(())
    }

    /// Moving replaces a file at the destination, in this directory or
    /// another one
    #[test]
    fn test_rename_moves_between_directories() -> Result<()> {
        let temp = TempDir::new()?;
        fs::create_dir(temp.path().join("other"))?;
        fs::write(temp.path().join("file"), "new")?;
        fs::write(temp.path().join("other/earlier"), "earlier")?;
        let root = Root::open_ambient(temp.path())?;
        let other = root.create_dirs(&RelPath::parse("other")?, |_| Ok(()))?;

        root.rename(&name("file"), &other, &name("earlier"))?;
        let missing = root.rename(&name("file"), &other, &name("again"));

        assert_eq!(
            fs::read_to_string(temp.path().join("other/earlier"))?,
            "new"
        );
        assert!(!temp.path().join("file").exists());
        assert!(missing.is_err());
        Ok(())
    }

    /// A new file is created only where nothing is, not even a link
    #[test]
    fn test_create_new_file_creates_only_where_nothing_is() -> Result<()> {
        let temp = TempDir::new()?;
        fs::write(temp.path().join("earlier"), "earlier")?;
        symlink(temp.path().join("target"), temp.path().join("link"))?;
        let root = Root::open_ambient(temp.path())?;

        let mut file = root.create_new_file(&name("new"))?;
        file.write_all(b"data")?;
        drop(file);
        let earlier = root.create_new_file(&name("earlier"));
        let link = root.create_new_file(&name("link"));

        assert_eq!(fs::read_to_string(temp.path().join("new"))?, "data");
        assert!(earlier.is_err());
        assert!(link.is_err());
        assert_eq!(fs::read_to_string(temp.path().join("earlier"))?, "earlier");
        assert!(!temp.path().join("target").exists());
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
            .and_then(|dir| AtomicFile::create(&dir, &name("file")).map(|_| ()));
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

    /// A new output directory is created with the missing directories on
    /// the way to it, open only to you, and each is checked before anything
    /// is created in it
    #[test]
    fn test_create_new_ambient_makes_a_private_directory() -> Result<()> {
        let temp = TempDir::new()?;
        let output = temp.path().join("a/b/out");
        let checked = RefCell::new(Vec::new());

        let root = Root::create_new_ambient(&output, |dir| {
            checked.borrow_mut().push(dir.path().to_path_buf());
            Ok(())
        })?;

        assert_eq!(root.path(), output);
        assert_eq!(mode_of(&output)?, 0o700);
        assert_eq!(fs::read_dir(&output)?.count(), 0);
        assert_eq!(root.identity()?, Root::open_ambient(&output)?.identity()?);
        assert_eq!(
            checked.into_inner(),
            [
                temp.path().to_path_buf(),
                temp.path().join("a"),
                temp.path().join("a/b"),
                output
            ]
        );
        Ok(())
    }

    /// Anything already at the output directory's name is refused, a
    /// directory, a link to one, a link that leads nowhere or a file, and so
    /// is a path that ends in `..`, so nothing that was there before is
    /// reached (#200)
    #[test]
    fn test_create_new_ambient_refuses_what_is_there() -> Result<()> {
        let temp = TempDir::new()?;
        let dir = temp.path().join("dir");
        fs::create_dir(&dir)?;
        symlink(&dir, temp.path().join("link"))?;
        symlink(temp.path().join("nowhere"), temp.path().join("dangling"))?;
        fs::write(temp.path().join("file"), "")?;

        for name in ["dir", "link", "dangling", "file", "dir/..", "new/.."] {
            let path = temp.path().join(name);
            assert_eq!(
                message(Root::create_new_ambient(&path, |_| Ok(()))),
                Some(format!(
                    "Output directory already exists: {}; name a new one, or pass \
                 --into-existing to write into it",
                    path.display()
                )),
                "{name}"
            );
        }
        assert_eq!(fs::read_dir(&dir)?.count(), 0);
        assert!(!temp.path().join("nowhere").exists());
        assert!(!temp.path().join("new").exists());
        Ok(())
    }

    /// A name that something takes after the path was looked at is refused
    /// too: a directory or link at the output directory's name, and a link
    /// at a missing directory on the way, which is not followed (#200)
    #[test]
    fn test_create_new_ambient_refuses_names_taken_in_the_meantime() -> Result<()> {
        let temp = TempDir::new()?;
        let elsewhere = temp.path().join("elsewhere");
        fs::create_dir(&elsewhere)?;
        // Puts a link at `name` once the directory above it is checked
        let take = |name: &str| {
            let taken = temp.path().join(name);
            let target = elsewhere.clone();
            move |dir: &Root| -> Result<()> {
                if Some(dir.path()) == taken.parent() && !taken.exists() {
                    symlink(&target, &taken)?;
                }
                Ok(())
            }
        };

        let output = temp.path().join("out");
        assert_eq!(
            message(Root::create_new_ambient(&output, take("out"))),
            Some(format!(
                "Output directory already exists: {}; name a new one, or pass \
                 --into-existing to write into it",
                output.display()
            ))
        );
        let on_the_way = temp.path().join("way/out");
        assert_eq!(
            message(Root::create_new_ambient(&on_the_way, take("way"))),
            Some(format!(
                "Refusing to follow a symbolic link in the output directory: {}",
                temp.path().join("way").display()
            ))
        );
        assert_eq!(fs::read_dir(&elsewhere)?.count(), 0);
        Ok(())
    }

    /// A new output directory gets the permission bits `0700`, whatever
    /// they were, such as without reading it where the umask removes that
    #[test]
    fn test_make_private_sets_the_permission_bits() -> Result<()> {
        let temp = TempDir::new()?;
        for mode in [0o300, 0o755, 0o700] {
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(mode))?;
            let root = Root::open_ambient(temp.path())?;
            root.make_private()?;
            assert_eq!(mode_of(temp.path())?, 0o700, "{mode:o}");
            root.ensure_empty()?;
        }
        Ok(())
    }

    /// A new output directory that is not yours is refused: someone else
    /// put theirs in its place
    #[test]
    fn test_make_private_refuses_a_directory_of_someone_else() -> Result<()> {
        // The root directory is the system's, unless the tests run as root,
        // when it is not to be changed
        if geteuid().is_root() {
            return Ok(());
        }
        assert_eq!(
            message(Root::open_ambient(Path::new("/"))?.make_private()),
            Some(
                "Someone else put a directory of theirs at / in place of the new output \
                 directory; it is left there"
                    .to_owned()
            )
        );
        Ok(())
    }

    /// A volume that root or you mounted passes, and one that someone else
    /// mounted is refused (#212)
    #[test]
    fn test_ensure_mounted_by_refuses_a_volume_of_someone_else() {
        let volume = |owner| Volume {
            owner,
            mount_point: PathBuf::from("/Volumes/Theirs"),
        };
        let dir = Path::new("/Volumes/Theirs/way");

        assert!(volume(0).ensure_mounted_by(501, dir).is_ok());
        assert!(volume(501).ensure_mounted_by(501, dir).is_ok());
        assert_eq!(
            message(volume(502).ensure_mounted_by(501, dir)),
            Some(
                "/Volumes/Theirs/way is on a volume that someone else (user ID 502) mounted at \
                 /Volumes/Theirs, who could read whatever is written there; name an output \
                 directory on a volume that you or the system mounted"
                    .to_owned()
            )
        );
    }

    /// The system's own volumes, which root mounted, pass whoever asks (#212)
    #[test]
    fn test_ensure_on_a_volume_of_passes_the_systems_volumes() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;

        root.ensure_on_a_volume_of(geteuid().as_raw().saturating_add(1))
    }

    /// A new output directory is not made on a volume that someone else
    /// mounted, such as a disk image that they attached, even through a
    /// link, and nothing is created there. On one that you mounted, it is
    /// (#212).
    ///
    /// The images are attached by you, so someone else is a user ID one
    /// more than yours.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_create_new_ambient_refuses_a_volume_someone_else_mounted() -> Result<()> {
        let you = geteuid().as_raw();
        // The images would be root's, which pass whoever asks
        if you == 0 {
            return Ok(());
        }
        let someone_else = you.saturating_add(1);
        for file_system in ["APFS", "MS-DOS"] {
            let image = DiskImage::attach(file_system)?;
            let temp = TempDir::new()?;
            let link = temp.path().join("link");
            symlink(&image.mount, &link)?;
            let output = link.join("way").join("out");

            let refused = Root::create_new_ambient_for(someone_else, &output, |_| Ok(()));

            assert_eq!(
                message(refused),
                Some(format!(
                    "{} is on a volume that someone else (user ID {you}) mounted at {}, who \
                     could read whatever is written there; name an output directory on a \
                     volume that you or the system mounted",
                    link.display(),
                    fs::canonicalize(&image.mount)?.display()
                )),
                "{file_system}"
            );
            assert!(!image.mount.join("way").try_exists()?, "{file_system}");
            // A volume mounted at a directory's own name is found through
            // the directory, as for the new output directory itself
            assert!(
                Root::open_ambient(&image.mount)?
                    .ensure_on_a_volume_of(someone_else)
                    .is_err(),
                "{file_system}"
            );
            Root::create_new_ambient_for(you, &output, |_| Ok(()))?;
            assert!(
                fs::symlink_metadata(image.mount.join("way").join("out"))?.is_dir(),
                "{file_system}"
            );
        }
        Ok(())
    }

    /// A volume that someone else mounts, while the run goes on, where a
    /// missing directory on the way is to be made is refused once that
    /// directory is opened, and nothing is created on it (#212)
    ///
    /// `check` attaches the image when it is called with the directory
    /// above, which comes before the missing one is made. The image is
    /// attached by you, so someone else is a user ID one more than yours.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_create_new_ambient_refuses_a_volume_mounted_on_the_way() -> Result<()> {
        let you = geteuid().as_raw();
        // The image would be root's, which passes whoever asks
        if you == 0 {
            return Ok(());
        }
        let temp = TempDir::new()?;
        let way = temp.path().join("way");
        let image = RefCell::new(None);
        let attach_on_the_way = |dir: &Root| {
            if dir.path() == temp.path() && image.borrow().is_none() {
                image.replace(Some(DiskImage::attach_at(
                    "APFS",
                    way.clone(),
                    TempDir::new()?,
                )?));
            }
            Ok(())
        };

        let refused = Root::create_new_ambient_for(
            you.saturating_add(1),
            &way.join("out"),
            attach_on_the_way,
        );

        assert_eq!(
            message(refused),
            Some(format!(
                "{} is on a volume that someone else (user ID {you}) mounted at {}, who could \
                 read whatever is written there; name an output directory on a volume that you \
                 or the system mounted",
                way.display(),
                fs::canonicalize(&way)?.display()
            ))
        );
        assert!(image.borrow().is_some(), "the image was attached");
        assert!(!way.join("out").try_exists()?);
        Ok(())
    }

    /// A new output directory that is not empty once its inherited access
    /// control entries are removed is refused: someone else put something
    /// in it
    #[test]
    fn test_ensure_empty_refuses_what_someone_else_put_there() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        root.ensure_empty()?;

        for (planted, is_dir) in [(".hidden", false), ("dir", true)] {
            let path = temp.path().join(planted);
            if is_dir {
                fs::create_dir(&path)?;
            } else {
                fs::write(&path, "")?;
            }
            assert_eq!(
                message(Root::open_ambient(temp.path())?.ensure_empty()),
                Some(format!(
                    "Someone else put {planted} in the new output directory {} before the \
                     access control entries it inherited were removed; both are left there",
                    temp.path().display()
                ))
            );
            if is_dir {
                fs::remove_dir(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
        Ok(())
    }

    /// The new output directory gets none of the access control entries
    /// that the directory above it passes on, so neither does anything
    /// created in it, and only its permission bits decide who can reach it
    #[cfg(target_os = "macos")]
    #[test]
    fn test_create_new_ambient_removes_inherited_access_controls() -> Result<()> {
        use std::process::Command;
        let entries = |path: &Path| -> Result<usize> {
            let listed = Command::new("ls").arg("-led").arg(path).output()?;
            anyhow::ensure!(listed.status.success(), "ls failed");
            Ok(String::from_utf8(listed.stdout)?.lines().skip(1).count())
        };
        let temp = TempDir::new()?;
        let shared = temp.path().join("shared");
        fs::create_dir(&shared)?;
        let allowed = Command::new("chmod")
            .args([
                "+a",
                "everyone allow list,search,read,file_inherit,directory_inherit",
            ])
            .arg(&shared)
            .status()?;
        anyhow::ensure!(allowed.success(), "chmod failed");
        fs::create_dir(shared.join("plain"))?;
        anyhow::ensure!(entries(&shared.join("plain"))? == 1, "not inherited");

        let output = shared.join("out");
        let root = Root::create_new_ambient(&output, |_| Ok(()))?;
        let dir = root.create_dirs(&RelPath::parse("sub")?, |_| Ok(()))?;
        write_file(&dir, "file", "new")?;

        assert_eq!(entries(&output)?, 0);
        assert_eq!(entries(&output.join("sub"))?, 0);
        assert_eq!(entries(&output.join("sub/file"))?, 0);
        Ok(())
    }

    /// An inherited entry that denies listing the new output directory, and
    /// reading its attributes, even to you, is removed before the directory
    /// is checked, which needs both
    #[cfg(target_os = "macos")]
    #[test]
    fn test_create_new_ambient_where_listing_it_is_denied() -> Result<()> {
        use std::process::Command;
        let temp = TempDir::new()?;
        let shared = temp.path().join("shared");
        fs::create_dir(&shared)?;
        let denied = Command::new("chmod")
            .args([
                "+a",
                "everyone deny list,readattr,directory_inherit,only_inherit",
            ])
            .arg(&shared)
            .status()?;
        anyhow::ensure!(denied.success(), "chmod failed");
        fs::create_dir(shared.join("plain"))?;
        anyhow::ensure!(
            fs::read_dir(shared.join("plain")).is_err(),
            "listing is not denied"
        );
        fs::remove_dir(shared.join("plain"))?;

        let output = shared.join("out");
        let root = Root::create_new_ambient(&output, |_| Ok(()))?;
        write_file(&root, "file", "new")?;

        assert_eq!(
            fs::read_dir(&output)?
                .map(|entry| Ok(entry?.file_name()))
                .collect::<Result<Vec<_>>>()?,
            ["file"]
        );
        Ok(())
    }

    /// Other errors from removing access control entries are reported, such
    /// as for a directory on the system volume, which is read-only and not
    /// yours, so nothing is changed there
    #[cfg(target_os = "macos")]
    #[test]
    fn test_clear_access_control_list_reports_other_errors() -> Result<()> {
        let system = File::open("/System")?;
        let error = clear_access_control_list(system.as_fd()).err();
        assert!(
            error
                .as_ref()
                .is_some_and(|error| !has_no_access_control_lists(error)),
            "{error:?}"
        );
        Ok(())
    }

    /// Only a volume without access control lists may fail to have one
    /// removed, as it has nothing to remove
    #[cfg(target_os = "macos")]
    #[test]
    fn test_only_a_volume_without_access_control_lists_has_none_to_remove() {
        for (errno, none) in [
            (libc::ENOTSUP, true),
            (libc::EOPNOTSUPP, true),
            (libc::EPERM, false),
            (libc::EACCES, false),
        ] {
            assert_eq!(
                has_no_access_control_lists(&io::Error::from_raw_os_error(errno)),
                none,
                "{errno}"
            );
        }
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
        write_file(&deep, "file.txt", "earlier")?;
        let again = root.create_dirs(&dirs, |_| Ok(()))?;
        write_file(&again, "file.txt", "deep")?;

        let path = again.path_of(&name("file.txt"));
        assert!(path.as_os_str().len() > 6000);
        assert!(fs::symlink_metadata(&path).is_err());
        assert!(again.identity_of(&name("file.txt"))?.is_some());
        let mut contents = String::new();
        File::from(openat(&again, "file.txt", OFlags::RDONLY, Mode::empty())?)
            .read_to_string(&mut contents)?;
        assert_eq!(contents, "deep");
        let stat = statat(&again, "file.txt", AtFlags::SYMLINK_NOFOLLOW)?;
        assert_eq!(
            u32::from(Mode::from_raw_mode(stat.st_mode).bits()),
            private_mode(temp.path())?
        );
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

        let mut file = AtomicFile::create(&root, &name("x"))?;
        file.file().write_all(b"new")?;
        let temp_path = file.temp_path();
        file.commit()?;

        assert_eq!(temp_path, taken(3));
        assert!(!missing.exists());
        assert_eq!(fs::read_to_string(taken(2))?, "someone else's");
        assert_eq!(fs::read_to_string(temp.path().join("x"))?, "new");
        Ok(())
    }

    /// On a volume such as exFAT, a temporary name is passed over if its name
    /// with `._` in front, where macOS would write the temporary file's
    /// extended attributes, is taken, at any attempt, or is the name of the
    /// file. On APFS neither is passed over (#154).
    #[test]
    fn test_atomic_file_passes_over_names_whose_attribute_file_is_taken() -> Result<()> {
        let pid = process::id();
        let attributes = |attempt| format!("._{}", partial_name(pid, attempt));
        #[cfg(target_os = "macos")]
        {
            let volume = DiskImage::attach("ExFAT")?;
            let dir = volume.mount.join("out");
            fs::create_dir(&dir)?;
            let root = Root::open_ambient(&dir)?;
            for (name, contents) in [
                (attributes(0), "first"),
                (partial_name(pid, 1), "second"),
                (attributes(2), "third"),
            ] {
                fs::write(dir.join(name), contents)?;
            }

            let mut file = AtomicFile::create(&root, &name("x"))?;
            file.file().write_all(b"new")?;
            let temp_path = file.temp_path();
            file.commit()?;

            // exFAT does not tell apart names that differ only in case.
            let own = AtomicFile::create(&root, &name(&attributes(3).to_uppercase()))?;

            assert_eq!(temp_path, dir.join(partial_name(pid, 3)));
            assert_eq!(fs::read_to_string(dir.join(attributes(0)))?, "first");
            assert_eq!(fs::read_to_string(dir.join(attributes(2)))?, "third");
            assert_eq!(own.temp_path(), dir.join(partial_name(pid, 4)));
        }
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        fs::write(temp.path().join(attributes(0)), "first")?;

        let file = AtomicFile::create(&root, &name("x"))?;
        let own = AtomicFile::create(&root, &name(&attributes(1)))?;

        assert_eq!(file.temp_path(), temp.path().join(partial_name(pid, 0)));
        assert_eq!(own.temp_path(), temp.path().join(partial_name(pid, 1)));
        Ok(())
    }

    /// A file may be named like a temporary file; its temporary file must
    /// still be another one
    #[test]
    fn test_atomic_file_is_never_at_its_own_name() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let own_name = partial_name(process::id(), 0);

        let file = AtomicFile::create(&root, &name(&own_name))?;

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

        let result = AtomicFile::create(&root, &name("x"));

        assert_eq!(
            message(result.map(|_| ())),
            Some(format!(
                "Failed to find a free temporary name next to {}",
                temp.path().join("x").display()
            ))
        );
        Ok(())
    }

    /// Every new file has the permission bits `0600`, less the umask, from
    /// when it is created and once it is in place, whatever it replaces: an
    /// earlier copy's permission bits are not carried over, not even
    /// narrower ones, and neither are a link's
    #[test]
    fn test_new_files_get_0600_whatever_they_replace() -> Result<()> {
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let private = private_mode(temp.path())?;
        let yours = temp.path().join("yours");
        fs::write(&yours, "yours")?;
        fs::set_permissions(&yours, fs::Permissions::from_mode(0o644))?;
        symlink(&yours, temp.path().join("link"))?;
        for (file_name, permissions) in [("open", 0o644), ("narrower", 0o400), ("closed", 0o000)] {
            let path = temp.path().join(file_name);
            fs::write(&path, "earlier")?;
            fs::set_permissions(&path, fs::Permissions::from_mode(permissions))?;
        }

        for file_name in ["open", "narrower", "closed", "link", "absent"] {
            let mut file = AtomicFile::create(&root, &name(file_name))?;
            assert_eq!(mode_of(&file.temp_path())?, private, "{file_name}");
            file.file().write_all(b"new")?;
            file.commit()?;

            let path = temp.path().join(file_name);
            assert_eq!(mode_of(&path)?, private, "{file_name}");
            assert_eq!(fs::read_to_string(&path)?, "new", "{file_name}");
        }
        assert_eq!(mode_of(&yours)?, 0o644);
        assert_eq!(fs::read_to_string(&yours)?, "yours");
        Ok(())
    }

    /// An earlier file whose attributes an access control list denies is
    /// replaced like any other, by a file with the permission bits `0600`
    #[cfg(target_os = "macos")]
    #[test]
    fn test_replaces_a_file_whose_attributes_are_denied() -> Result<()> {
        use crate::application::test_acl::{Denials, allow_attributes, deny};
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let private = private_mode(temp.path())?;
        let _denials = Denials(temp.path());
        let hidden = temp.path().join("hidden");
        fs::write(&hidden, "earlier")?;
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o644))?;
        deny(&hidden, "read,readattr")?;

        let mut file = AtomicFile::create(&root, &name("hidden"))?;
        file.file().write_all(b"new")?;
        let result = file.commit();
        allow_attributes(temp.path())?;

        result?;
        assert_eq!(mode_of(&hidden)?, private);
        assert_eq!(fs::read_to_string(&hidden)?, "new");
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
            let mut file = AtomicFile::create(&root, &name("destination"))?;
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
    /// because an access control list denies it, is checked through another
    /// descriptor where it can be opened, and moved unchecked where it
    /// cannot, as before. It keeps the permissions it has.
    #[cfg(target_os = "macos")]
    #[test]
    fn test_commit_checks_a_file_whose_attributes_are_denied() -> Result<()> {
        use crate::application::test_acl::{Denials, allow_attributes};
        use std::process::Command;
        let temp = TempDir::new()?;
        let root = Root::open_ambient(temp.path())?;
        let _denials = Denials(temp.path());

        for (file_name, permissions) in [
            // Readable, so it can be checked through a descriptor.
            ("readable", 0o644),
            // Only writable, so it cannot be checked, and is moved unchecked.
            ("writable", 0o200),
            // Neither readable nor writable, so it cannot be checked either.
            ("closed", 0o000),
        ] {
            let destination = temp.path().join(file_name);
            fs::write(&destination, "earlier")?;
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o600))?;
            let mut file = AtomicFile::create(&root, &name(file_name))?;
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
            assert_eq!(mode_of(&destination)?, permissions, "{file_name}");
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
        let file = AtomicFile::create(&root, &name("destination"))?;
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

        let mut written = AtomicFile::create(&root, &name("x"))?;
        written.file().write_all(b"part of the data")?;
        let written_path = written.temp_path();
        let removed = written.discard(anyhow::anyhow!("copy failed"));
        assert_eq!(format!("{removed:#}"), "copy failed");
        assert!(fs::symlink_metadata(&written_path).is_err());

        let replaced = AtomicFile::create(&root, &name("x"))?;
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
        let removed_already = AtomicFile::create(&root, &name("x"))?;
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
        let mut file = AtomicFile::create(&root, &name("x"))?;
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

        let dropped = AtomicFile::create(&root, &name("x"))?;
        let removed = dropped.temp_path();
        drop(dropped);
        assert!(fs::symlink_metadata(&removed).is_err());

        let swapped = AtomicFile::create(&root, &name("x"))?;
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
        let mut file = AtomicFile::create(&root, &name("file"))?;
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

    /// exFAT and FAT keep extended attributes in `._name` files, and APFS
    /// with each file (#154)
    #[cfg(target_os = "macos")]
    #[test]
    fn test_stores_extended_attributes() -> Result<()> {
        let apfs = TempDir::new()?;
        assert!(Root::open_ambient(apfs.path())?.stores_extended_attributes()?);
        for fs in ["MS-DOS", "ExFAT"] {
            let volume = DiskImage::attach(fs)?;
            let root = Root::open_ambient(&volume.mount)?;
            assert!(!root.stores_extended_attributes()?, "{fs}");
        }
        Ok(())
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

            let mut committed = AtomicFile::create(&root, &name("committed"))?;
            committed.file().write_all(b"new")?;
            committed.commit()?;
            assert_eq!(fs::read_to_string(dir.join("committed"))?, "new", "{fs}");
            AtomicFile::create(&root, &name("empty"))?.commit()?;
            assert_eq!(fs::read_to_string(dir.join("empty"))?, "", "{fs}");

            let mut discarded = AtomicFile::create(&root, &name("discarded"))?;
            discarded.file().write_all(b"part")?;
            let discarded_path = discarded.temp_path();
            let error = discarded.discard(anyhow::anyhow!("failed"));
            assert_eq!(format!("{error:#}"), "failed", "{fs}");
            assert!(!discarded_path.exists(), "{fs}");

            let mut dropped = AtomicFile::create(&root, &name("dropped"))?;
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

        write_file(&root, "x", "new")?;

        assert_eq!(fs::read_to_string(temp.path().join("x"))?, "new");
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }
}
