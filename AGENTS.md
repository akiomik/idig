# AGENTS.md

idig reads iPhone backups made by Finder, and works with a connected iPhone.
It supports only macOS 12.3 and later. CI also runs the tests on Linux, but
clippy runs only on macOS, so a check on Linux skips macOS-only code.

## Working in this repository

- Check a change with what CI runs:
  - `cargo test --all-features --workspace`
  - `cargo clippy --all-targets --all-features --workspace -- -D warnings`
  - `cargo fmt --all --check`
  - `RUSTDOCFLAGS='-D warnings' cargo doc --no-deps --document-private-items --all-features --workspace`,
    which fails on a broken link in a doc comment
  - `typos`
  - `python3 -m unittest discover -s .github/scripts -p 'test_release_notes.py'`,
    which reads `CHANGELOG.md`
- Also run these when they apply:
  - `zizmor --collect=all --strict-collection .github/workflows` and
    `gh actions-lock --verify` after changing a workflow;
  - `cargo audit` after changing `Cargo.lock`.
- CI runs cargo-mutants on the lines that a pull request changes, with the
  settings in `.cargo/mutants.toml`. An exclusion there needs its reason.
- Never read a real backup, or anything under
  `~/Library/Application Support/MobileSync`. Tests build their own backups
  in temporary directories, and replace the device with mocks. #234 plans a
  fake device.
- Keep personal data out of commits, issues, pull requests and logs: device
  identifiers (UDIDs), device names, user names and email addresses. Use
  placeholders such as `<UDID>` or `00008140-001234567890801E`.
- Put temporary files under the worktree, not in `/tmp`. Keep their paths
  short, and delete them when you are done. A fixture left in `/tmp`, with a
  path near the 1024-byte limit, made every Time Machine backup fail after
  macOS moved it to `/private/var/dirs_cleaner`.
- Every fix has tradeoffs. Write its intent in the pull request or in a code
  comment.
- Add an entry to `CHANGELOG.md` under `[Unreleased]` for every change that
  users can see.

## Code Review Rules

A backup, and a connected device, may come from someone else. Treat each of
these as P1:

- **A crafted backup or device can change what idig does.** For example, it
  makes idig:
  - read outside the backup;
  - write outside the output directory;
  - follow a symbolic link inside the backup or below the output directory;
  - change the backup;
  - use far more memory, disk or time than the backup's size warrants.

  Files of a backup are read through `BackupDir`
  (`src/application/stored_files.rs`). So is `Manifest.db`: SQLite reads it
  through a descriptor that `BackupDir` opened, or from a private copy made
  from such descriptors (`src/infrastructure/database/`). The exception,
  until #258, is an encrypted backup's `Manifest.db`. The check of whether
  it is encrypted, and its decrypted copy, open it by its path, after
  `open_backup_file` checks it. Any other backup file read by its path is a
  finding.

  Output is written through `Root`, `RelPath` and `AtomicFile`
  (`src/application/confined.rs`). Tests are exempt from
  `clippy::disallowed_methods` (`src/lib.rs`). In production code, a new
  `#[expect]` or `#[allow]` of that lint on a path that a backup or device
  supplies is a finding.
- **A backup that Finder made is refused or misread.** This includes a change
  in what a command prints, or in the status it exits with, that the change
  does not mean to make.
- **Output or a message bypasses `src/application/display_service.rs`.**
  Results go to `display_service::stdout` and messages to
  `display_service::print_message`, which show text from a backup or device
  escaped.
- **A failure exits with status 0.**
- **Personal data appears in code, tests, fixtures or messages.**
