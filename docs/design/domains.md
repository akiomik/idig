# Design: list the domains of a backup

This file is for the review of the design. It is removed before the pull
request that carries it is merged.

## Problem

`search` and `extract` need a domain or a path. Someone who knows only an app's
name has no way in idig to learn its domain.

## Policy

- List **domains**, not apps, and name the app where the backup says it. An app
  list alone would leave out `CameraRollDomain`, `HomeDomain` and the like, and
  a list of bundle IDs adds nothing, as `AppDomain-<bundle ID>` holds them.
- Never guess a name. A domain whose app the backup does not state gets none.
- Out of scope: `search --app <name>`, filter options (`grep` does it for now),
  machine-readable output, and sizes.

Three pull requests, each useful alone:

1. `idig domains`, with each domain and its number of files
2. the `App` column, from `Info.plist`
3. app names in the `Info.plist` that `idig device backup` writes

## 1. `idig domains`

```
$ idig domains --backup-dir <DIR>
Found 3 domain(s):
╭────────────────────────┬───────╮
│ Domain                 │ Files │
├────────────────────────┼───────┤
│ AppDomain-com.example  │ 412   │
│ AppDomainGroup-group.… │ 38    │
│ CameraRollDomain       │ 9120  │
╰────────────────────────┴───────╯
```

- **Interface.** `-b, --backup-dir`, as `search` and `extract` have, and nothing
  else. It is a command of its own rather than an option of `search`, since it
  returns other rows and needs no condition. `list` already lists backups.
- **Layout.** The rounded table that every other command prints, names shown
  with `Shown`, sorted by domain byte by byte, as `search` sorts. No domains
  gives `No domains found.` and exit status 0.
- **Count.** `Files` is the number that `search --domain-exact <domain>` finds:
  every valid row, directories and links included. The `--help` text says so.
- **Invalid rows.** Warned about on stderr after the table, as `search` does,
  with the same exit status, and not counted.
- **Any error of the query** fails the command, so a partial list is never
  taken for a complete one.
- **Encrypted backups** ask for the password, through the same `open_backup`.

### Implementation

- `FileRepository::domains() -> DomainListing { domains, failures }`, with
  `DomainSummary { domain, file_count }`; a `DomainService`; display functions.
- `read_files` and `domains` share one loop over the rows, which holds the check
  against `stored_bytes` (#169) and turns each row into a `File` or a failure.
  `domains` keeps a map from domain to count and drops the `File`.
- It is not `SELECT domain, count(*) … GROUP BY domain`. That would count rows
  that `search` refuses, would sort inside SQLite under its 256 MiB heap limit,
  and would hide from the `stored_bytes` check what a crafted table returns.
  The cost is reading the `file` column too, as listing every file does today:
  about five seconds of processor time for a million files (`connection.rs`).
- The time limit (#157) covers it, since it goes through
  `DatabaseConnection::read`.

## 2. The `App` column

```
│ App   │ Domain                 │ Files │
│ Slack │ AppDomain-com.example  │ 412   │
│       │ AppDomainGroup-group.… │ 38    │
```

- **Source.** `Info.plist` → `Applications` → `<bundle ID>` → `iTunesMetadata`,
  which is data holding another property list → `itemName`.
- **Which domains.** Only `AppDomain-<bundle ID>` with exactly that bundle ID.
  `AppDomainGroup-` and `AppDomainPlugin-` stay empty: the backup does not state
  which app they belong to, and several apps can share a group.
- **Missing name.** An empty cell, without a warning, where `Info.plist`,
  `Applications`, the app's entry, its `iTunesMetadata` or `itemName` is absent.
  That is normal for built-in and sideloaded apps.
- **`Info.plist` that is there but cannot be read** (a link, too large, damaged)
  is a failure. The domains and their counts are still printed, as they are
  complete. The error then goes to stderr, and the exit status is 1, as when
  `extract` could not write some files. So a script can tell a listing without
  names from one whose names could not be read. The same goes for an app's
  `iTunesMetadata` that is there but cannot be read: one error gives the number
  of such apps.
- It reads through `BackupDir::open_file`, never following a link. `Info.plist`
  is not encrypted in an encrypted backup.

### Limits on a crafted `Info.plist`

`bounded::from_file` alone is not enough here, for three reasons:

- A binary list can refer to one data value from many apps. Keeping each
  `iTunesMetadata` could hold up to 16 times the file, 4 GiB. So each is decoded
  as it is read, and only the name is kept, and only for a bundle ID that a
  domain in the list has.
- Each nested list may expand to at least 64 MiB of content whatever its size,
  so many small ones would cost far more time than the file warrants. The bytes
  of nested lists decoded may add up to no more than the size of `Info.plist`,
  which holds for every list that stores them, and nested lists get the limit
  of 16 times their size without the floor of 64 MiB. Past that, reading names
  stops with the error above.
- A table pads every row to its widest cell, so one long name times many domains
  makes output that grows with their product. A name longer than 255 bytes, the
  limit that `Domain` has, counts as one that cannot be read.

## 3. Names in the backups that idig makes

`build_info_plist` writes no app information today, so `App` would be empty for
these backups.

- **Read** the installed apps over `installation_proxy`, before the transfer
  starts: a `Lookup` for the attributes `CFBundleIdentifier`,
  `CFBundleDisplayName` and `CFBundleName`, which the device answers in one
  reply. The name is the display name, else the bundle name.
- **A client of idig's own**, a small implementation of idevice's public
  `IdeviceService` trait. idevice's client sets aside as many bytes as the
  device says the reply has, up to 4 GiB, and decodes them without a limit on
  what they expand to. No timeout prevents either. idig's reads the four bytes
  of the length with `read_raw`, refuses more than 16 MiB before it reads on,
  and decodes with `bounded::from_bytes` into a type that keeps only the names.
- **What is kept.** A bundle ID or name longer than 255 bytes is left out.
  Together they may come to 1 MiB, counted as they are read, which also bounds
  what is written to `Info.plist`. Past that, no names are used.
- **Never fail a backup for it.** An error, a limit, or no answer within 30
  seconds gives a warning, and the backup is made without names.
- **Write** a key of idig's own at the top of `Info.plist`,
  `idig Application Names`, a dictionary from bundle ID to name. It does not
  write `Applications`: entries there hold the App Store's metadata, license and
  icon, which idig does not have, and other tools could take a partial or
  made-up entry for a real one.
- **Prefer** `Applications` when both name an app.
- Names of installed apps are then readable in an encrypted backup's
  `Info.plist`, as they are in Finder's. The directory is `0700`, and the README
  says so.
- **Dependencies.** None. idevice's `installation_proxy` feature, which adds
  `async_zip`, is not needed.
- **Not changed here.** The services that `device backup` uses already, such as
  lockdownd, still read replies through idevice, without these limits.

## Not verified

No real backup or device was read for this design (AGENTS.md forbids the first).

- That `Applications` holds `iTunesMetadata` as nested data, and that apps can
  lack it, is what the published source of
  [MVT](https://pypi.org/project/mvt/) 2026.12.28 reads
  (`ios/modules/mixed/applications.py`).
- That `itemName` is the app's name, and that sideloaded apps can be absent, is
  from [a forensic write-up of 2019](https://farleyforensics.com/2019/04/14/forensic-analysis-of-itunes-backups/).
- That built-in apps have no name there follows from this but no source says so.
  If they do have one, it is shown.
- `itemName` is the name in the App Store, which can be longer than the one on
  the home screen.
- That a device answers this `Lookup` with those attributes. Before 3 starts,
  this is checked, or the pull request says that it is not.

## Tests

- 1: counts match `search` for the same rows, order, invalid rows, no rows, a
  query that fails partway, the `stored_bytes` limit, an encrypted backup, escaped
  names, a closed pipe, and the README's help blocks.
- 2: each kind of missing name, a link at `Info.plist`, a damaged outer and
  inner list and their exit status, one data value shared by many apps, the budget for nested lists,
  and a name of 255 and of 256 bytes. All with synthetic lists.
- 3: `Info.plist` with and without names, that `list` still reads it, and that a
  failed or late reply leaves the backup complete. With a synthetic device: a
  length past the limit, which is refused before anything is set aside for it, a
  list that expands or nests too deep, and names past 1 MiB.
