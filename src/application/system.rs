//! The version of macOS that idig needs, checked when it starts
//!
//! idig asks the kernel not to follow a symbolic link anywhere in a path
//! below a backup (#198). An older kernel ignores a flag of `open` that it
//! does not know, so it would follow links where idig relies on it not to.
//! idig therefore checks, before any command, that the kernel refuses links
//! when asked to, and stops otherwise.

use anyhow::{Result, bail};
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, openat, statat};
use rustix::io::Errno;

/// A symbolic link that every supported Mac has, on the system volume,
/// which is sealed since macOS 11: `/tmp`, which leads to `private/tmp`
const LINK: &str = "/tmp";

/// A path through `LINK`, so that the link is not the last part of it
///
/// `fstatat` with `AT_SYMLINK_NOFOLLOW_ANY` reports a link at the end of a
/// path as `lstat` does, rather than refuse it, and so succeeds for `/tmp`.
/// Through `/tmp/`, it fails with `ELOOP`.
const THROUGH_LINK: &str = "/tmp/";

/// `AT_SYMLINK_NOFOLLOW_ANY` from `<sys/fcntl.h>`, which neither rustix nor
/// libc defines: fail if any part of the path is a symbolic link
///
/// macOS enforces it since macOS 12.3, and refuses it with `EINVAL` before.
const AT_SYMLINK_NOFOLLOW_ANY: AtFlags = AtFlags::from_bits_retain(0x0800);

/// What the kernel answered when asked not to follow links
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Answers {
    /// Whether `LINK` is a symbolic link, as the check needs
    is_link: Result<bool, Errno>,
    /// Opening `THROUGH_LINK` with `O_NOFOLLOW_ANY`, enforced since
    /// macOS 11 and ignored before
    opened: Result<(), Errno>,
    /// `fstatat` of `THROUGH_LINK` with `AT_SYMLINK_NOFOLLOW_ANY`, enforced
    /// since macOS 12.3
    stated: Result<(), Errno>,
}

/// Fails unless the kernel refuses symbolic links where idig asks it to,
/// as macOS 12.3 and later do
///
/// # Errors
/// Returns an error if the kernel follows a link where it was asked not to,
/// or does not know how to be asked, or if `/tmp` cannot be checked
#[inline]
pub fn ensure_supported() -> Result<()> {
    check(ask())
}

/// Asks the kernel to look up `/tmp/` without following links, both ways
fn ask() -> Answers {
    Answers {
        is_link: statat(CWD, LINK, AtFlags::SYMLINK_NOFOLLOW)
            .map(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Symlink),
        opened: openat(
            CWD,
            THROUGH_LINK,
            OFlags::RDONLY
                .union(OFlags::DIRECTORY)
                .union(OFlags::NOFOLLOW_ANY)
                .union(OFlags::CLOEXEC),
            Mode::empty(),
        )
        .map(drop),
        stated: statat(CWD, THROUGH_LINK, AT_SYMLINK_NOFOLLOW_ANY).map(drop),
    }
}

/// Fails unless both lookups through the link failed with `ELOOP`
fn check(answers: Answers) -> Result<()> {
    match answers.is_link {
        Ok(true) => {}
        Ok(false) => bail!(
            "Cannot check that this system refuses symbolic links when asked to: {LINK} is \
             not a symbolic link, as it is on every Mac"
        ),
        Err(error) => bail!(
            "Cannot check that this system refuses symbolic links when asked to: failed to \
             check {LINK}: {error}"
        ),
    }
    if answers.opened == Err(Errno::LOOP) && answers.stated == Err(Errno::LOOP) {
        return Ok(());
    }
    // What an older kernel answers: `open` ignores the flag and follows the
    // link, and `fstatat` refuses the flag it does not know. Anything else,
    // such as a sandbox's denial, tells nothing of the version.
    let older =
        answers.opened == Ok(()) || answers.stated == Ok(()) || answers.stated == Err(Errno::INVAL);
    if !older {
        bail!(
            "Cannot check that this system refuses symbolic links when asked to: asked not to \
             follow {LINK}, opening {THROUGH_LINK} {} and checking it {}",
            describe(answers.opened),
            describe(answers.stated)
        );
    }
    bail!(
        "idig needs macOS 12.3 or later, which can be told not to follow a symbolic link \
         anywhere in a path, so that a backup cannot lead idig to other files. Asked not to \
         follow {LINK}, opening {THROUGH_LINK} {} and checking it {}.",
        describe(answers.opened),
        describe(answers.stated)
    )
}

/// Says how a lookup ended, for the message of `check`
fn describe(result: Result<(), Errno>) -> String {
    match result {
        Ok(()) => "succeeded".to_owned(),
        Err(error) => format!("failed with \"{error}\""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    /// What macOS 12.3 and later answer
    const SUPPORTED: Answers = Answers {
        is_link: Ok(true),
        opened: Err(Errno::LOOP),
        stated: Err(Errno::LOOP),
    };

    fn message(result: Result<()>) -> Option<String> {
        result.err().map(|error| error.to_string())
    }

    /// The Mac that runs the tests refuses links when asked to, as CI's
    /// runners have macOS 12.3 or later
    #[test]
    fn test_this_system_is_supported() -> Result<()> {
        assert_eq!(ask(), SUPPORTED);
        ensure_supported()
    }

    /// The answers of older kernels stop idig: before macOS 11, `open`
    /// ignores `O_NOFOLLOW_ANY` and follows the link, and before macOS 12.3,
    /// `fstatat` refuses the flag it does not know
    #[test]
    fn test_older_systems_are_refused() {
        let before_11 = Answers {
            opened: Ok(()),
            stated: Err(Errno::INVAL),
            ..SUPPORTED
        };
        let before_12_3 = Answers {
            stated: Err(Errno::INVAL),
            ..SUPPORTED
        };
        let following_the_link = Answers {
            stated: Ok(()),
            ..SUPPORTED
        };
        let opening_through_it = Answers {
            opened: Ok(()),
            ..SUPPORTED
        };

        assert_eq!(check(SUPPORTED).ok(), Some(()));
        assert_eq!(
            message(check(before_11)),
            Some(
                "idig needs macOS 12.3 or later, which can be told not to follow a symbolic \
                 link anywhere in a path, so that a backup cannot lead idig to other files. \
                 Asked not to follow /tmp, opening /tmp/ succeeded and checking it failed with \
                 \"Invalid argument (os error 22)\"."
                    .to_owned()
            )
        );
        for answers in [before_12_3, following_the_link, opening_through_it] {
            assert!(
                message(check(answers))
                    .is_some_and(|text| text.starts_with("idig needs macOS 12.3")),
                "{answers:?}"
            );
        }
    }

    /// Answers that no kernel gives for a link, such as a sandbox's denial,
    /// tell nothing of the version, and are reported as they are
    #[test]
    fn test_reports_answers_that_tell_nothing() {
        let denied = Answers {
            opened: Err(Errno::PERM),
            ..SUPPORTED
        };
        let denied_both = Answers {
            opened: Err(Errno::ACCESS),
            stated: Err(Errno::ACCESS),
            ..SUPPORTED
        };

        assert_eq!(
            message(check(denied)),
            Some(
                "Cannot check that this system refuses symbolic links when asked to: asked not \
                 to follow /tmp, opening /tmp/ failed with \"Operation not permitted (os error \
                 1)\" and checking it failed with \"Too many levels of symbolic links (os error \
                 62)\""
                    .to_owned()
            )
        );
        assert!(
            message(check(denied_both))
                .is_some_and(|text| text.starts_with("Cannot check that this system")),
        );
    }

    /// Without a link at `/tmp`, the answers would mean nothing
    #[test]
    fn test_refuses_to_check_without_the_link() {
        let not_a_link = Answers {
            is_link: Ok(false),
            ..SUPPORTED
        };
        let missing = Answers {
            is_link: Err(Errno::NOENT),
            ..SUPPORTED
        };

        assert_eq!(
            message(check(not_a_link)),
            Some(
                "Cannot check that this system refuses symbolic links when asked to: /tmp is \
                 not a symbolic link, as it is on every Mac"
                    .to_owned()
            )
        );
        assert_eq!(
            message(check(missing)),
            Some(
                "Cannot check that this system refuses symbolic links when asked to: failed to \
                 check /tmp: No such file or directory (os error 2)"
                    .to_owned()
            )
        );
    }
}
