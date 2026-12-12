# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `search` and `extract` read encrypted backups. They ask for the backup
  password, or read it from `IDIG_BACKUP_PASSWORD`
  ([#116](https://github.com/akiomik/idig/pull/116)).

### Fixed

- `device backup` refuses any change the device asks for outside its own
  directory, `<OUTPUT>/<UDID>`, or through a symbolic link or special file
  inside it, which a backup never holds. `Info.plist` is checked the same way.
  The device reports its UDID itself, so one that is not made of hex digits
  and dashes is refused.
  Before, it only refused changes inside Finder's backup directory. Instead, it
  now does not start if Finder's backup directory or `<OUTPUT>/<UDID>` leads
  through a link inside `<OUTPUT>/<UDID>`, because the backup could then
  change where they lead, or if `<OUTPUT>/<UDID>` leads into Finder's backup
  directory ([#124](https://github.com/akiomik/idig/pull/124)).
- `device backup` replaces a directory when the device moves an item onto it,
  as libimobiledevice does, instead of failing the backup when the directory
  is not empty ([#124](https://github.com/akiomik/idig/pull/124)).

## [0.3.0] - 2026-12-13

### Added

- `idig device ls` lists devices connected over USB or Wi-Fi
  ([#107](https://github.com/akiomik/idig/pull/107)).
- `idig device pull` copies files from a connected device's media directory,
  such as the camera roll, or from the documents of an app that enables file
  sharing ([#107](https://github.com/akiomik/idig/pull/107)).
- `idig device backup` backs up a connected device into a directory of your
  choice and updates that backup incrementally on later runs. It refuses
  Finder's backup directory, and stops if another backup or sync of the device
  is in progress ([#107](https://github.com/akiomik/idig/pull/107)).

### Changed

- `search` and `extract` now say that a backup is encrypted, instead of failing
  with "file is not a database"
  ([#109](https://github.com/akiomik/idig/pull/109)).

### Fixed

- `list` shows each backup's folder name as its ID, instead of the device's
  UDID, so several backups of the same device can be told apart. The name keeps
  its case and matches the folder on disk
  ([#114](https://github.com/akiomik/idig/pull/114)).
- `list` shows backups of devices with 40-character UDIDs, and warns about
  backups it cannot read instead of omitting them silently
  ([#114](https://github.com/akiomik/idig/pull/114)).

## [0.2.1] - 2026-10-22

### Fixed

- Restore macOS x86_64 release archives alongside arm64 archives, and publish
  the GitHub Release only after both have been packaged
  ([#78](https://github.com/akiomik/idig/pull/78),
  [#79](https://github.com/akiomik/idig/pull/79)).
- Publish release notes for the tagged version only, instead of the entire
  changelog ([#78](https://github.com/akiomik/idig/pull/78)).

### Security

- Update TLS certificate trust dependencies following the eMudhra CA compromise
  ([#73](https://github.com/akiomik/idig/pull/73)).
- Address RustSec advisories by updating `plist` and removing unused SeaORM
  default features and their MySQL, RSA, and rkyv dependency paths
  ([#77](https://github.com/akiomik/idig/pull/77)).

## [0.2.0] - 2025-11-28

### Added

- Add the `list` (`ls`) command to enumerate local iPhone backups
  ([#35](https://github.com/akiomik/idig/pull/35)).

### Changed

- Move `--backup-dir` from a global option to the `search` and `extract`
  subcommands. Existing commands must place it after the subcommand
  ([#24](https://github.com/akiomik/idig/pull/24)).
- Improve command output for search and extraction
  ([#4](https://github.com/akiomik/idig/pull/4)).

## [0.1.0] - 2025-07-18

### Added

- Initial release with `search` and `extract` commands for unencrypted iPhone
  backups.

[Unreleased]: https://github.com/akiomik/idig/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/akiomik/idig/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/akiomik/idig/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/akiomik/idig/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/akiomik/idig/releases/tag/v0.1.0
