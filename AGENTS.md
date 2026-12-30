# AGENTS.md

Only what the README, the code and CI do not say. Where this file and the code
disagree, follow the code and report the difference.

## Working in this repository

- Judge a change by the decisions in [DESIGN.md](DESIGN.md). When a change
  makes a new one that later changes are to be judged by, or alters one, update
  that file in the same pull request. Leave out what the code shows, such as
  which crate is used.
- On Linux, mutation testing and a plain `cargo clippy` skip the macOS-only
  code. Run Clippy for macOS, as ci.yml does, and before you call a change
  checked, wait for the macOS jobs of CI.
- Never read a real backup, or anything under
  `~/Library/Application Support/MobileSync`.
- Keep personal data out of commits, issues, pull requests and logs: device
  identifiers (UDIDs), device names, user names and email addresses. Use
  placeholders such as `<UDID>`.
- Put temporary files under the worktree, not in `/tmp`, and delete them when
  you are done. A fixture with a long path, left in `/tmp`, once made every
  Time Machine backup fail.

## Code Review Rules

A backup, and a connected device, may come from someone else. Treat each of
these as P1:

- A crafted backup or device makes idig read outside the backup, write outside
  the output directory, change the backup, or use far more memory, disk or
  time than the backup's size warrants.
- A backup that Finder made is refused or misread.
- A failure exits with status 0.
- Personal data appears in code, tests, fixtures or messages.
