idig
====

[![CI](https://github.com/akiomik/idig/actions/workflows/ci.yml/badge.svg)](https://github.com/akiomik/idig/actions/workflows/ci.yml)
[![codecov](https://codecov.io/github/akiomik/idig/graph/badge.svg?token=SM1JLEVKQ6)](https://codecov.io/github/akiomik/idig)

A tool for extracting files from iPhone backups.

- Finds files in a backup by domain (such as one app's data) and path, and
  extracts them.
- Reads the backups that Finder makes, encrypted ones included, without
  changing them.
- Copies files from a connected iPhone, and backs it up.

## Installation

idig needs macOS 12.3 or later.

Pre-built binaries are available for download from [the release page](https://github.com/akiomik/idig/releases/latest).

Releases after v0.5.1 come with a signed record of the workflow and commit that
built them. To check a downloaded archive against it with the
[GitHub CLI](https://cli.github.com/):

```bash
gh attestation verify idig-macOS-arm64.tar.gz --repo akiomik/idig
```

## Usage

### Prerequisites

To read Finder's backups, grant Full Disk Access to your terminal application:

1. Open System Settings → Privacy & Security → Full Disk Access
2. Add and enable your terminal application (Terminal.app, iTerm2, etc.)

![Grant Full Disk Access](./docs/grant-full-disk-access.png)

### Extracting Files from a Backup

1. List your backups. Each one is in
   `~/Library/Application Support/MobileSync/Backup/<ID>`:

```bash
idig list
```

2. List the domains in the backup, to find the one to search. An app's files are
   in `AppDomain-<bundle ID>`, and other files in domains such as
   `CameraRollDomain`:

```bash
idig domains --backup-dir ~/Library/Application\ Support/MobileSync/Backup/XXXXXXXX-XXXXXXXXXXXXXXXX
```

   `App` is the app's name, where the backup gives it.

3. Search for files:

```bash
idig search --backup-dir ~/Library/Application\ Support/MobileSync/Backup/XXXXXXXX-XXXXXXXXXXXXXXXX \
            --domain-contains com.apple.news \
            --path-contains Documents
```

4. Extract them, with the same conditions:

```bash
idig extract --backup-dir ~/Library/Application\ Support/MobileSync/Backup/XXXXXXXX-XXXXXXXXXXXXXXXX \
             --domain-contains com.apple.news \
             --path-contains Documents \
             --output extracted-files
```

   Each file is written at its path within its domain, below a directory named
   after the domain, such as
   `extracted-files/AppDomain-com.apple.news/Documents/...`.

Do not let anything write the backup while idig reads it, such as Finder backing
up the device into it.

Names from a backup or a device may have been crafted to mislead you, so idig
shows characters that could control the terminal or not be seen as escapes, such
as `\n` or `\u{200b}`, and a backslash as `\\`. Some can still go unnoticed:
characters that look alike are shown as they are, and letters read from right to
left can change places with the text beside them. `--domain-exact` and
`--path-exact` match names as they are stored, not as they are shown.

### The Output Directory

`idig extract` and `idig device pull` create the output directory, open only to
you, and refuse one that already exists. The files in it are readable only by
you too. A drive that keeps no permissions, such as a FAT or exFAT one, cannot
keep others out.

To add files to an existing directory, pass `--into-existing`. Files with the
same names are then replaced. Use it only for a directory that no one else can
write to, nor to any directory on the way to it: they could put a link there and
make files go elsewhere. New files also get the access control entries that the
directory passes on, which can let others read them.

### Encrypted Backups

If a backup is encrypted ("Encrypt local backup" in Finder), `domains`,
`search` and `extract` ask for the backup password. `extract` writes the files
decrypted.

- For scripts, idig reads the password from the `IDIG_BACKUP_PASSWORD`
  environment variable instead of asking. Other programs you run can read
  your environment variables, so prefer the prompt where you can.
- While it runs, idig keeps the decrypted list of the backup's files in your
  temporary directory (`$TMPDIR`), in a file that only you can read. If idig
  crashes or is killed with `kill -9`, delete the `idig-manifest-*.db` that it
  leaves there.

### Working with Connected Devices

idig can also work with an iPhone connected to this Mac over USB or Wi-Fi.
The device must trust this computer.

1. List connected devices:

```bash
idig device ls
```

2. Copy files from the device. Paths are in its media directory, which holds the
   camera roll (`/DCIM`), `/Downloads`, `/Books`, and similar. The example below
   writes `pulled-files/DCIM/100APPLE/...`:

```bash
idig device pull /DCIM/100APPLE --output pulled-files
```

   With `--app`, idig copies from an app's `/Documents` directory instead.
   This works only for apps that enable file sharing:

```bash
idig device pull /Documents --app com.example.app --output pulled-files
```

3. Back up the device. The backup is written to `<OUTPUT>/<UDID>`, and running
   the command again updates it incrementally, as Finder does:

```bash
idig device backup --output ~/idig-backups
```

   - This command gets you a backup to dig into with idig. It is not a
     replacement for Finder's backups: restoring a device from it has not been
     tested. idig refuses to write into Finder's backup directory.
   - The backup is encrypted only if backup encryption is turned on for the
     device. Even then, the names of its apps, which idig writes into the
     backup's `Info.plist` for `idig domains` to show, are not.
   - idig makes the `<UDID>` directory accessible only to its owner (`0700`),
     but does not change access control lists (ACLs), so check that the output
     directory is not shared through one.
   - If the command fails, the backup may be incomplete until a later run
     succeeds.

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
