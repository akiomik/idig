idig
====

[![CI](https://github.com/akiomik/idig/actions/workflows/ci.yml/badge.svg)](https://github.com/akiomik/idig/actions/workflows/ci.yml)
[![codecov](https://codecov.io/github/akiomik/idig/graph/badge.svg?token=SM1JLEVKQ6)](https://codecov.io/github/akiomik/idig)

A tool for extracting files from iPhone backups.

## Limitations

* macOS 12.3 or later. idig asks macOS not to follow a symbolic link anywhere
  in a path below a backup, which older versions cannot do, so it checks this
  when it starts and stops on an older version.
* In a terminal that lays out text read from right to left, such letters at
  the end of one cell of a table and the start of the next can change places
  across the border between them. Escaping them would make names in those
  scripts unreadable.

## Installation

Pre-built binaries are available for download from [the release page](https://github.com/akiomik/idig/releases/latest).

Releases after v0.5.1 come with a signed record of the workflow and commit that
built them. To check a downloaded archive against it with the
[GitHub CLI](https://cli.github.com/):

```bash
gh attestation verify idig-macOS-arm64.tar.gz --repo akiomik/idig
```

## Usage

### Prerequisites

1. Grant Full Disk Access to your terminal application:
   - Open System Settings → Privacy & Security → Full Disk Access
   - Add and enable your terminal application (Terminal.app, iTerm2, etc.)

![Grant Full Disk Access](./docs/grant-full-disk-access.png)

### Basic Usage

1. Locate your iPhone backup directory:

```bash
ls ~/Library/Application\ Support/MobileSync/Backup
```

2. List the domains in the backup using `idig domains`, to find the one to
   search. An app's files are in `AppDomain-<bundle ID>`, and other files in
   domains such as `CameraRollDomain`:

```bash
idig domains --backup-dir ~/Library/Application\ Support/MobileSync/Backup/XXXXXXXX-XXXXXXXXXXXXXXXX
```

   `App` is the app's name in the App Store, where the backup gives it, or in a
   backup that `idig device backup` made, its name on the device. It is empty
   for other domains, such as those of app groups, and in Finder's backups can be
   for apps that came with the device or from elsewhere. `Files` counts what `idig search --domain-exact` finds for the domain,
   directories and links included.

3. Search for files in the backup using `idig search`:

```bash
idig search --backup-dir ~/Library/Application\ Support/MobileSync/Backup/XXXXXXXX-XXXXXXXXXXXXXXXX \
            --domain-contains com.apple.news \
            --path-contains Documents
```

4. Extract files from the backup using `idig extract`:

```bash
idig extract --backup-dir ~/Library/Application\ Support/MobileSync/Backup/XXXXXXXX-XXXXXXXXXXXXXXXX \
             --domain-contains com.apple.news \
             --path-contains Documents \
             --output extracted-files
```

   Each file is written at its path within its domain, below a directory
   named after the domain, such as
   `extracted-files/AppDomain-com.apple.news/Documents/...`. So files with the
   same path in two domains are kept apart.

   idig creates the output directory itself, with the permissions `0700` and
   without the access control entries that the directory above it passes on,
   and refuses one that already exists. So nothing that was there before is
   replaced, and nothing that someone else put there is followed. Extracted
   files are created with the permissions `0600`, less your umask, whatever
   the backup stored. To share a file, change its permissions afterwards.

   idig also refuses to create the output directory on a volume that someone
   else mounted, such as a disk image that they attached, as they could read
   what is written there. A drive that someone else attached counts as
   theirs too. To write there anyway, create the directory yourself and pass
   `--into-existing`. On a volume that keeps no
   permissions, such as a FAT or exFAT drive, anyone who can reach the volume
   can read the output directory, whoever attached it.

   While it runs, idig shows a progress bar on stderr, if that is a terminal,
   with about how much time is left.

   To add files to an earlier extraction, pass `--into-existing`. Files with
   the same names are then replaced, also by files with the permissions
   `0600`. Use it only for a directory that no one else can write to, nor to
   any directory on the way to it. Someone who can could put a link there and
   make files go elsewhere. New files also get the access control entries
   that the existing directory passes on, which can let others read them.

idig reads a backup without changing it. Nothing else may write the backup
while idig reads it, such as Finder backing up the device into it. idig refuses
a backup that it sees change, and may otherwise show files that do not match
what it holds.

Finder leaves nothing beside a backup's `Manifest.db`. When a `-wal` or
`-journal` file is there, as an interrupted backup or another tool can leave
it, idig reads a copy of both, which it makes in a folder of its own in the
temporary directory and removes afterwards. That needs room for both there,
and a temporary directory that no one else can change, nor any directory on
the way to it, as the one that macOS gives each user is. Set `TMPDIR` to
choose another. In an encrypted backup, idig reads `Manifest.db` alone, and
warns that the list of files may be wrong when either file is there and not
empty.

### How Names Are Shown

Names from a backup or a device may have been crafted, so idig does not print
every character in them as it is:

- Characters that could control the terminal, and those that Unicode says may
  print as nothing (its default-ignorable characters), are shown as escapes:
  `\n`, `\r`, `\t`, or `\u{…}` with the code point, such as `\u{200b}` for a
  zero width space. So are line and paragraph separators, and the marks that
  change the direction of text.
- A backslash is shown as `\\`. So a name reads back to exactly one name: undo
  `\\`, `\n`, `\r`, `\t` and `\u{…}`.
- Joiners and selectors, which are among them, are kept only where emoji and
  some scripts need them. A joiner is kept between two pictographs of an emoji
  sequence, or between two letters of Arabic, Syriac, the scripts of India and
  Sri Lanka, Myanmar or Khmer. A selector is kept after the pictograph,
  ideograph or Mongolian letter that it chooses a form of, as in `❤️.jpg`.
  Tag characters are kept only in the flags of England, Scotland and Wales.

So no default-ignorable character is kept at the start of a name or right
after ASCII, and no joiner right before ASCII. A name can still hide one
inside an emoji sequence or a word in those scripts, or right after one of
those characters, from a terminal that does not show it. Some marks that are
not default-ignorable may print as nothing too, such as the invisible stackers
of Myanmar and Khmer; they are shown as they are
([#226](https://github.com/akiomik/idig/issues/226)). And characters that look
alike are shown as they are, such as U+00A0 and a space, or Cyrillic and Latin
letters.

`--domain-exact` and `--path-exact` match names as they are stored, not as they
are shown.

### Encrypted Backups

If a backup is encrypted ("Encrypt local backup" in Finder), `domains`,
`search` and `extract` ask for the backup password. Unlocking the backup takes a few
seconds.

- idig decrypts the backup's file list (`Manifest.db`) into a file with mode
  `0600` in your temporary directory (`$TMPDIR`, which macOS makes private to
  you unless you set it yourself). It deletes the file when it exits, also when
  it is stopped with `Ctrl-C`, `Ctrl-\`, `kill`, or by closing the terminal. If
  idig is killed with `kill -9` or crashes, the file can be left in `$TMPDIR`
  as `idig-manifest-*.db`.
- `extract` writes the files decrypted.
- For scripts, idig reads the password from the `IDIG_BACKUP_PASSWORD`
  environment variable instead of asking. Other programs you run can read
  your environment variables, so prefer the prompt where you can.

### Working with Connected Devices

idig can also work with an iPhone connected to this Mac over USB or Wi-Fi.
The device must trust this computer.

1. List connected devices with `idig device ls`. A device connected over both
   USB and Wi-Fi is listed once for each connection.

```bash
idig device ls
```

2. Copy files from the device with `idig device pull`. Without `--app`, paths
   are in the device's media directory, which holds the camera roll (`/DCIM`),
   `/Downloads`, `/Books`, and similar. Each file keeps its device path under
   the output directory, so the example below writes
   `pulled-files/DCIM/100APPLE/...`. idig does not follow symbolic links inside
   the output directory. Two device files whose names differ only in case, or
   only in Unicode form (such as a composed and a decomposed `é`), cannot both
   be kept on a volume that does not tell such names apart, as macOS volumes
   by default do not. idig keeps the first and reports the second as an error.
   As with `extract`, idig creates the output directory, refuses one that
   already exists unless you pass `--into-existing`, and creates files with
   the permissions `0600`.

```bash
idig device pull /DCIM/100APPLE --output pulled-files
```

   With `--app`, idig copies from an app's `/Documents` directory instead.
   This works only for apps that enable file sharing.

   If some files cannot be copied, idig copies the rest, lists the failures,
   and exits with an error. A file that fails part way does not replace an
   earlier copy of it.

```bash
idig device pull /Documents --app com.example.app --output pulled-files
```

3. Back up the device with `idig device backup`. The backup is written to
   `<OUTPUT>/<UDID>`. Running the command again with the same output directory
   updates that backup incrementally, as Finder does.

```bash
idig device backup --output ~/idig-backups
```

   - idig refuses to write into Finder's backup directory
     (`~/Library/Application Support/MobileSync/Backup`), so that Finder's
     backups stay untouched, also when it is linked into the output
     directory. It also refuses any request the device makes outside
     `<OUTPUT>/<UDID>`, reads included, or through a symbolic link inside it,
     and the backup then fails. A link at `<UDID>` itself is followed, for
     example to keep the backup on another volume.
   - Only one backup of a device can run at a time. If Finder or another tool
     is backing up or syncing the device, idig stops with an error.
   - idig reports success only after the device confirms that the backup
     finished. If the device disconnects first, idig exits with an error, and
     the backup in that directory may be incomplete until a later run
     succeeds. If a request from the device failed, idig names the first one
     that did: in the error, or in a warning if the device reported the
     backup as complete all the same.
   - idig sets the permissions of the `<UDID>` directory to owner-only
     (`0700`). It does not change access control lists (ACLs), so check that
     the output directory is not shared through one.
   - idig writes the names of the device's apps into the backup's `Info.plist`,
     for `idig domains` to show. That file is not encrypted, also when the
     backup is. If the device does not list its apps, idig warns and backs it up
     without their names.
   - If backup encryption is turned on for the device, the backup is
     encrypted, and `domains`, `search` and `extract` ask for its password.
   - This command gets you a backup to dig into with idig. It is not a
     replacement for Finder's backups. It asks the device for a backup the
     same way Finder does, but the part that receives and stores the backup is
     a separate, third-party implementation
     ([idevice](https://github.com/jkcoxson/idevice)). Restoring a device from
     these backups has not been tested.

### Command Options

```
A tool for extracting files from iPhone backups

Usage: idig <COMMAND>

Commands:
  list     List all available backups [alias: ls]
  domains  List the domains in a backup, to search or extract by
  search   Search for files based on various criteria
  extract  Extract files based on search criteria
  device   Work with devices connected over USB or Wi-Fi
  help     Print this message or the help of the given subcommand(s)

Options:
  -h, --help     Print help
  -V, --version  Print version
```

#### List Command

```
List all available backups

Usage: idig list [OPTIONS]

Options:
      --backups-root <BACKUPS_ROOT>  Root directory containing multiple backup folders [default: "~/Library/Application Support/MobileSync/Backup"]
  -h, --help                         Print help
```

#### Domains Command

```
List the domains in a backup, to search or extract by

Usage: idig domains --backup-dir <BACKUP_DIR>

Options:
  -b, --backup-dir <BACKUP_DIR>  iPhone backup directory path (containing Manifest.db)
  -h, --help                     Print help
```

#### Search Command

```
Search for files based on various criteria

Usage: idig search [OPTIONS] --backup-dir <BACKUP_DIR>

Options:
  -b, --backup-dir <BACKUP_DIR>            iPhone backup directory path (containing Manifest.db)
      --domain-exact <DOMAIN_EXACT>        Exact domain match
      --domain-contains <DOMAIN_CONTAINS>  Partial domain match
      --path-exact <PATH_EXACT>            Exact path match
      --path-contains <PATH_CONTAINS>      Partial path match
      --or                                 Use OR logic instead of AND (default is AND)
  -h, --help                               Print help
```

#### Extract Command

```
Extract files based on search criteria

Usage: idig extract [OPTIONS] --backup-dir <BACKUP_DIR> --output <OUTPUT>

Options:
  -b, --backup-dir <BACKUP_DIR>            iPhone backup directory path (containing Manifest.db)
  -o, --output <OUTPUT>                    Output directory to create for extracted files
      --into-existing                      Write into an existing output directory, replacing files
      --domain-exact <DOMAIN_EXACT>        Exact domain match
      --domain-contains <DOMAIN_CONTAINS>  Partial domain match
      --path-exact <PATH_EXACT>            Exact path match
      --path-contains <PATH_CONTAINS>      Partial path match
      --or                                 Use OR logic instead of AND (default is AND)
  -h, --help                               Print help
```

#### Device Commands

```
Work with devices connected over USB or Wi-Fi

Usage: idig device <COMMAND>

Commands:
  list    List connected devices [alias: ls]
  pull    Copy files from a device's media directory or an app's documents
  backup  Create a backup of a device
  help    Print this message or the help of the given subcommand(s)

Options:
  -h, --help  Print help
```

```
List connected devices

Usage: idig device list

Options:
  -h, --help  Print help
```

```
Copy files from a device's media directory or an app's documents

Usage: idig device pull [OPTIONS] --output <OUTPUT> <PATH>

Arguments:
  <PATH>  Path on the device, such as /DCIM or /Downloads (with --app, such as /Documents)

Options:
  -o, --output <OUTPUT>  Output directory to create for pulled files
      --into-existing    Write into an existing output directory, replacing files
      --app <APP>        Pull from the documents of the app with this bundle ID instead of the media directory
  -u, --udid <UDID>      UDID of the device (required when several devices are connected)
  -h, --help             Print help
```

```
Create a backup of a device

Usage: idig device backup [OPTIONS] --output <OUTPUT>

Options:
  -o, --output <OUTPUT>  Directory to store backups in; each device gets a subdirectory named after its UDID
  -u, --udid <UDID>      UDID of the device (required when several devices are connected)
  -h, --help             Print help
```
