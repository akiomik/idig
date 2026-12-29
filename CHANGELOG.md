# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- `device backup` shows its progress as a bar with the time so far and the
  time left, once the device says how far the backup has come. It is shown
  only if stderr is a terminal, so a log no longer gets a line redrawn over and
  over, and is erased at the end
  ([#279](https://github.com/akiomik/idig/pull/279)).
- While idig unlocks an encrypted backup, it shows the time so far on the
  terminal
  ([#279](https://github.com/akiomik/idig/pull/279)).

### Fixed

- `device backup` with a relative `--output` stops when the current directory
  cannot be read, such as one that was removed. Before, it could go on
  without its first check that the output is not in Finder's backup directory.

## [0.6.0] - 2026-12-29

### Added

- `idig domains` lists the domains in a backup, with how many files each has
  and the app's name where the backup gives it, to find the one to `search` or
  `extract`
  ([#272](https://github.com/akiomik/idig/pull/272),
  [#273](https://github.com/akiomik/idig/pull/273)).
- `extract` shows a progress bar on the terminal while it runs, with the files
  done, the time so far and the time left, once it has taken half a second. It
  is written to stderr, and only if that is a terminal, and is erased at the
  end ([#274](https://github.com/akiomik/idig/pull/274)).
- The release binaries come with a build provenance attestation, a signed
  record of the workflow and commit that built them.
  `gh attestation verify` checks an archive against it
  ([#265](https://github.com/akiomik/idig/pull/265)).

### Changed

- `idig device backup` writes the names of the device's apps into the backup's
  `Info.plist`, for `idig domains` to show. That file is not encrypted, also
  when the backup is
  ([#276](https://github.com/akiomik/idig/pull/276)).
- idig reads `Manifest.db` with rusqlite instead of sea-orm and sqlx, with the
  settings that SQLite advises for a database from someone else
  ([#198](https://github.com/akiomik/idig/issues/198),
  [#251](https://github.com/akiomik/idig/pull/251)).
- `search` and `extract` refuse a `Manifest.db` in which `Files` is a view,
  which a backup made by Finder never has. Before, a view was read like a
  table, so a crafted backup could make it return files without end, until
  the time limit stopped it, or end early
  ([#148](https://github.com/akiomik/idig/issues/148),
  [#194](https://github.com/akiomik/idig/pull/194)). They also refuse a
  schema of more than 1000 tables, indexes and triggers, a table of more than
  100 columns, a statement in it longer than 1 MiB or an expression nested
  more than 100 deep, and stop at a value longer than 16 MiB. Finder writes
  far less.
- A `Manifest.db` whose schema has names that are not valid UTF-8 is read as
  others are. Before, it was refused, as sqlx would have panicked on it
  ([#194](https://github.com/akiomik/idig/pull/194)).
- `search` and `extract` refuse a backup whose `Manifest.db` changes while
  they read it, or beside which a `-wal` or `-journal` file appears, as
  another program is then writing it. A `-wal`, `-journal` or `-shm` file
  beside it that is a hard link to a file that the backup's owner does not
  own is refused, as the backup's other files are
  ([#198](https://github.com/akiomik/idig/issues/198),
  [#234](https://github.com/akiomik/idig/issues/234)).
- `search` and `extract` read a `Manifest.db` whose `-journal` holds an
  unfinished change, as an interrupted backup can leave it. They read a
  private copy, in which SQLite rolls the change back, and the backup stays
  as it was. Before, they refused it
  ([#143](https://github.com/akiomik/idig/issues/143),
  [#198](https://github.com/akiomik/idig/issues/198)).
- `search` and `extract` refuse a `Manifest.db` with both a `-wal` and a
  `-journal` beside it, which neither Finder nor a device leaves, a
  `-journal` that names another file as part of a transaction across
  databases, and one that another program holds a lock on to write it. They
  also refuse to copy it, with a `-wal` or `-journal`, where the temporary
  directory has too little room for the copy, or where another user could
  change it or a directory on the way to it
  ([#198](https://github.com/akiomik/idig/issues/198),
  [#234](https://github.com/akiomik/idig/issues/234)).
- While `search` and `extract` read such a copy, SIGINT, SIGTERM, SIGHUP and
  SIGQUIT remove it before idig exits, with the status that a shell reports
  for the signal, as for an encrypted backup
  ([#198](https://github.com/akiomik/idig/issues/198)).
- On Macs with Apple silicon, an encrypted backup is decrypted with the
  processor's AES instructions, rather than in software. This comes with
  updating the RustCrypto crates `aes` to 0.9, `aes-kw` to 0.3 and `cbc` to
  0.2; what is decrypted does not change
  ([#250](https://github.com/akiomik/idig/pull/250)). Many blocks are
  decrypted at a time, which is faster on Intel Macs too
  ([#278](https://github.com/akiomik/idig/pull/278)).

### Fixed

- `extract --output=~/out` writes to `out` in your home directory, as
  `device pull` and `device backup` do. Before, it created a directory named
  `~` in the current one, as shells expand a `~` only at the start of a word
  ([#271](https://github.com/akiomik/idig/pull/271)).
- `search` and `extract` refuse a `Manifest.db` whose `Files` table lacks a
  column, with SQLite's "no such column". Before, they listed the column's
  name as each file's value, as SQLite reads a name in double quotes that
  matches no column as a string. Only a damaged or crafted file lacks one
  ([#252](https://github.com/akiomik/idig/issues/252)).
- `search` and `extract` warn when a `-wal` or `-journal` file that is not
  empty is beside the `Manifest.db` of an encrypted backup. idig does not
  read it there, and before, it listed the files of `Manifest.db` alone
  without a word
  ([#270](https://github.com/akiomik/idig/pull/270)).
- `device backup` refuses a device's request to move a directory into itself,
  and the backup then fails, as for a copy. Before, it removed what was at
  the destination, and the move failed after that
  ([#270](https://github.com/akiomik/idig/pull/270)).

### Security

- `search` and `extract` read a `Manifest.db` with neither a `-wal` nor a
  `-journal` file beside it, as Finder leaves a backup, through the backup's
  directory as idig opened it. Before, SQLite opened it again by its path,
  where another program could put a different file once idig had checked it.
  Nothing is added beside it any more: one in write-ahead log mode used to
  get an empty `-wal` and a `-shm` file. With either file beside it, SQLite
  reads a private copy of both, which idig makes from what it opened in the
  backup's directory, in a folder that only you can enter. Before, SQLite
  opened them by their path, and could add a `-shm` file beside them
  ([#143](https://github.com/akiomik/idig/issues/143),
  [#198](https://github.com/akiomik/idig/issues/198),
  [#234](https://github.com/akiomik/idig/issues/234)).
- `search` and `extract` now stop reading a crafted `Manifest.db` once the
  files it lists come to more than the data that it and its `-wal` file hold,
  which a real backup never does. Its pages can share their contents, and its
  columns can be computed, or take defaults that its rows do not store, so a
  small file could list many gigabytes. The holes of a sparse file do not
  count, where the volume shows them. This bounds memory only in part: idig
  holds several times what it counts, and a file that macOS, a volume or a
  disk image compresses, or one on a network share, counts at its full
  length, so it can still take far more memory than it costs to send. SQLite
  itself may hold at most 256 MiB, and keeps the tables it makes to answer a
  query in that memory rather than in temporary files, which a crafted file
  could make as large as it liked. The files are no longer sorted by SQLite
  ([#169](https://github.com/akiomik/idig/issues/169),
  [#251](https://github.com/akiomik/idig/pull/251)).
- A panic while reading `Manifest.db` ends idig. Before, it could end the
  query as if it had found no more files, which `search` and `extract`
  reported with exit status 0
  ([#196](https://github.com/akiomik/idig/issues/196)).

## [0.5.1] - 2026-12-17

### Fixed

- On a volume that cannot store extended attributes with a file, such as
  exFAT, FAT or some SMB shares, macOS keeps them in a `._name` file beside
  the file `name`, and moves that file along with it. `extract` and
  `device pull` wrote `report.pdf` over a `._report.pdf` written just
  before, as macOS attaches attributes to the files that idig writes, and
  counted both. On such a volume, they now refuse the second of a file and
  its `._` file in one directory. They write each file before its `._` file
  where the order lets them, so that the file is the one written. On a
  volume that says it stores attributes with each file, both are written,
  as before; one that cannot be asked counts as the other kind. As the
  order changes, of a file and a directory whose names a volume does not
  tell apart, the other one can now be the one reported, and a directory
  whose name appears in two spellings can now be created in the other
  one. Where macOS keeps attributes in `._` files, a temporary file no
  longer takes a name whose `._` name is a file
  ([#154](https://github.com/akiomik/idig/issues/154)).

### Security

- `extract` refuses the data of a file in a backup unless whoever owns the
  directory that holds it owns it too. Someone else with an account on the
  Mac who gave you a backup could link one of your files into it with a
  hard link, which needs no permission to read the file, and have `extract`
  copy it into your output. Their link stays when you delete the file or
  replace it, as many programs do when they save one. A copy of a backup
  made with hard links, as `cp -al` or `rsync --link-dest` makes, is still
  read if whoever made it owns the backup's files. Data in a directory
  whose attributes cannot be read is refused. Every command refuses a
  backup's own file, such as `Info.plist`, that has other links and that
  the owner of the backup's directory does not own. Not covered yet: a
  directory of yours in which someone else can create files, and an
  unencrypted backup's `Manifest.db`, which SQLite opens by its path
  ([#218](https://github.com/akiomik/idig/issues/218)).

## [0.5.0] - 2026-12-16

### Added

- `extract` and `device pull` take `--into-existing`, to write into an output
  directory that already exists, as they did before
  ([#210](https://github.com/akiomik/idig/pull/210)).

### Changed

- **Breaking:** `extract` and `device pull` create their output directory, and
  refuse one that already exists unless `--into-existing` is given. The new
  directory is given the permissions `0700`, whatever the umask, and none of
  the access control entries that the directory above it passes on, which
  keeps it private on volumes that keep permissions. `extract` does this also
  when no file matches. Before, they wrote into an existing directory, and
  created a missing one with the usual permissions, which `extract` did only
  when a file matched ([#210](https://github.com/akiomik/idig/pull/210)). They
  also refuse to create it on a volume that someone else mounted; there,
  create the directory yourself and pass `--into-existing`
  ([#215](https://github.com/akiomik/idig/pull/215)).
- **Breaking:** `extract` writes each file below a directory named after its
  domain, at `<output>/<domain>/<path>`. Before, it wrote every file at
  `<output>/<path>`, so files with the same path in two domains met, and only
  the first was kept ([#216](https://github.com/akiomik/idig/pull/216)).
- **Breaking:** `device pull` creates files with the permissions `0600`, less
  the umask, as `extract` does. Before, they got the usual permissions, such
  as `0644`. Neither command keeps an earlier copy's permission bits any more:
  a file that replaces an earlier copy is created the same way, even where the
  earlier copy allowed less. To share a file, change its permissions
  afterwards ([#206](https://github.com/akiomik/idig/pull/206)).
- **Breaking:** idig needs macOS 12.3 or later. It checks when it starts that
  macOS refuses a symbolic link anywhere in a path when asked to, and stops
  otherwise. Before, the release binaries ran on macOS 10.12 and later on
  Intel, and on macOS 11 and later on Apple silicon
  ([#217](https://github.com/akiomik/idig/pull/217)).
- **Breaking:** names from a backup or a device, and error messages, show a
  backslash as `\\`, so that every escape reads back to one name. Before, a
  name holding the text `\n` showed as one holding a newline. The warnings
  about rows of Manifest.db that `search` and `extract` skip show the file ID
  and path as other names are shown, with a double quote in them as `\u{22}`
  ([#163](https://github.com/akiomik/idig/issues/163),
  [#224](https://github.com/akiomik/idig/pull/224)).
- `device backup` creates a new `Info.plist` with the permissions `0600`, less
  the umask, as `extract` creates files. Before, it got the usual permissions,
  such as `0644`. An `Info.plist` that replaces an earlier one still keeps
  that one's permission bits. Only you can open `<UDID>` either way
  ([#219](https://github.com/akiomik/idig/pull/219)).

### Fixed

- `device backup` copies and moves files whose path is longer than macOS's
  limit of 1024 bytes, as only each name has to fit. Before, a copy failed
  within about 20 bytes of that limit, and so did writing `Info.plist` at the
  end, because of the temporary name next to it
  ([#142](https://github.com/akiomik/idig/issues/142),
  [#219](https://github.com/akiomik/idig/pull/219)).
- Results written to a stdout that is open only for reading, as with
  `1</dev/null`, are no longer lost while the command exits with 0. idig now
  stops with "Failed to write to stdout" and exits with 1, as it already did
  for other failures to write. `extract`, `device pull` and `device backup`
  still do their work first; only the summary is lost. A closed stdout, as
  with `>&-`, still throws the results away, as `>/dev/null` does: Rust opens
  `/dev/null` in its place before idig starts
  ([#172](https://github.com/akiomik/idig/issues/172),
  [#220](https://github.com/akiomik/idig/pull/220)).
- `extract` reports a file that the backup holds no data for as an error,
  unless the backup records the file as empty. Before, such a file was
  skipped like an empty file, so an extraction of a backup that lost the
  data, or was crafted, exited with 0 as if complete. A file whose recorded
  length cannot be read is reported too, and so is an entry whose flags name
  no kind of file, or several, which before could pass for a directory
  ([#178](https://github.com/akiomik/idig/issues/178),
  [#222](https://github.com/akiomik/idig/pull/222)).
- When a request from the device fails, `device backup` names the first one
  that failed, and why: in the error when the backup fails, and in a warning
  when the device reports the backup as complete all the same. Before, the
  reason was lost, as idevice does not pass it on
  ([#191](https://github.com/akiomik/idig/issues/191),
  [#219](https://github.com/akiomik/idig/pull/219)).

### Security

- `list`, `search` and `extract` open a backup's directory once, and read its
  files through it. macOS then refuses a symbolic link at any file, or at any
  directory on the way to it, in the same call that opens the file. Before,
  idig checked each path and then opened it again, so what it checked could be
  replaced in between. A link at the directory that holds a file's data, whose
  attributes could not be read, was also taken for a directory if `readlink`
  did not call it a link ([#149](https://github.com/akiomik/idig/issues/149),
  [#217](https://github.com/akiomik/idig/pull/217)).
- `device backup` opens the device's directory, `<OUTPUT>/<UDID>`, once, and
  carries out each request from the device below it, one directory at a time,
  without following a symbolic link. Before, it checked each path for links
  and then let idevice use the path again, so what it checked could be
  replaced in between. This includes the temporary files of copies, which are
  now created and removed in the directory held open
  ([#198](https://github.com/akiomik/idig/issues/198),
  [#219](https://github.com/akiomik/idig/pull/219)).
- The device can no longer read files outside its directory. Before, it could
  read, list and check any file under the output directory, such as another
  device's backup, and wherever a link there led
  ([#126](https://github.com/akiomik/idig/issues/126),
  [#219](https://github.com/akiomik/idig/pull/219)).
- An upload from the device no longer writes into a file that is already at
  its name, nor through a hard link into another file, also where idevice
  failed to remove that file first, which it ignores. Part of
  [#134](https://github.com/akiomik/idig/issues/134)
  ([#219](https://github.com/akiomik/idig/pull/219)).
- A path that spells the device's UDID in another case is taken as the
  device's directory, held open. Before, idig recognized that directory by its
  identity, which an SMB share may give to another directory too. Part of
  [#185](https://github.com/akiomik/idig/issues/185)
  ([#219](https://github.com/akiomik/idig/pull/219)).
- `extract` no longer keeps a file from an app's container in place of a
  system file with the same path. Files with the same path in two domains
  met, and the domains of apps were extracted first, so an app could choose
  its own file names to take the place of a system file, such as
  `Library/SMS/sms.db` ([#216](https://github.com/akiomik/idig/pull/216)).
- By default, `extract` and `device pull` no longer write into a directory
  that was there before them, so they no longer replace files that a link on
  the way to the output directory leads to. Someone who could write to a
  directory on the way could put a link there, and have files written, and
  files with the same names replaced, wherever it led. Such a link can now
  decide only where the new output directory is made, not what it replaces.
  With `--into-existing`, that gap stays
  ([#210](https://github.com/akiomik/idig/pull/210)).
- By default, files that `extract` and `device pull` write no longer get
  access control entries that the directory above the output directory
  passes on, which could let others read them despite their permissions
  ([#210](https://github.com/akiomik/idig/pull/210)).
- By default, `extract` and `device pull` refuse to create their output
  directory on a volume that someone else mounted, such as a disk image that
  they attached, where they could read what is written. A link on the way to
  the output directory could lead there. A volume that root or you mounted is
  accepted. That alone does not keep the directory private: a FAT or exFAT
  volume keeps no permissions. With `--into-existing`, the volume is not
  checked ([#215](https://github.com/akiomik/idig/pull/215)).
- A file that `device pull` writes in place of an earlier copy no longer
  takes that copy's permission bits. Where an access control list, not those
  bits, made the earlier copy private, others could read the new copy. An
  access control list that the output directory passes on to new files still
  applies to it ([#206](https://github.com/akiomik/idig/pull/206)).
- Names from a backup or a device are shown with the characters that Unicode
  says may print as nothing escaped too, its default-ignorable characters,
  such as U+200B, U+FEFF, the soft hyphen, the Hangul fillers and tag
  characters, so that they cannot hide in a name, as in `sms\u{200b}.db`,
  which looked like `sms.db`. Joiners and variation selectors stay only where
  emoji and some scripts need them, never at the start or right after ASCII,
  and tag characters only in the flags of England, Scotland and Wales. So a
  name can still hide one inside an emoji sequence or a word in those
  scripts; [the README of v0.6.0](https://github.com/akiomik/idig/blob/v0.6.0/README.md#how-names-are-shown)
  says where. Invisible stackers and characters that look
  alike are shown as they are
  ([#163](https://github.com/akiomik/idig/issues/163),
  [#224](https://github.com/akiomik/idig/pull/224),
  [#226](https://github.com/akiomik/idig/issues/226)).
- `Info.plist` and `Manifest.plist` are refused if they are larger than
  256 MiB. Before, they were read whatever their size, and an encrypted
  backup's `Manifest.plist` was kept whole while it was read, so a crafted
  list could make idig hold hundreds of times its size in memory. Only the
  parts that idig uses are kept now. Part of
  [#175](https://github.com/akiomik/idig/issues/175)
  ([#217](https://github.com/akiomik/idig/pull/217)).
- `device backup` refuses a `Status.plist` larger than 256 MiB, and keeps only
  the state it checks. Part of
  [#175](https://github.com/akiomik/idig/issues/175)
  ([#219](https://github.com/akiomik/idig/pull/219)).

## [0.4.2] - 2026-12-14

### Fixed

- `extract` and `device pull` write files to FAT and exFAT volumes again,
  such as many USB drives and SD cards. Since 0.4.1, every file that held
  data failed there with "is no longer the file that was written", and its
  temporary file was left behind
  ([#208](https://github.com/akiomik/idig/pull/208)).

## [0.4.1] - 2026-12-14

### Fixed

- `extract` and `device pull` write files below the output directory however
  long their paths are, instead of failing once the path of a file, or of the
  temporary file next to it, is longer than the 1024 bytes that macOS allows
  ([#199](https://github.com/akiomik/idig/pull/199)).
- `extract` and `device pull` replace an earlier copy that lacks some of the
  new file's permission bits even when the new file's own permissions give you
  no access to it, as an unusual umask can, instead of failing. The new file
  still gets no permission bits that the earlier copy lacks
  ([#199](https://github.com/akiomik/idig/pull/199)).
- `extract` and `device pull` write into a directory below the output
  directory whose attributes an access control list denies reading, instead of
  refusing it because it could not be checked for a link
  ([#199](https://github.com/akiomik/idig/pull/199)).
- `device pull` writes into an existing output directory whose attributes an
  access control list denies reading, instead of failing with "File exists"
  ([#204](https://github.com/akiomik/idig/pull/204)).

### Security

- `extract` and `device pull` open each directory below the output directory
  through the one above it, refusing a symbolic link, and create, check,
  replace and remove files through it by name. Before, they checked a path and
  then used the path again, so someone who can write to the output directory
  could swap in a link in between to redirect a write outside it. Where idig
  can read what is at a temporary file's name, a temporary file that something
  else has replaced by the time idig checks it is neither moved into place nor
  removed, but reported. The move and the removal are still by name, so a swap
  in the moment after the check goes unnoticed; a link swapped in then is
  moved or removed, not followed. `extract` also checks the output directory
  that it opens, rather than the path to it, against the backup it reads
  ([#199](https://github.com/akiomik/idig/pull/199)).
- `extract` and `device pull` create the output directory, and any
  directories missing on the way to it, through the one above each, and open
  each one they created without following a link. Before, they created them by
  path, so someone who could swap a directory on the way for a link at that
  moment could make them create directories where the link led, and `extract`
  could create an empty directory inside the backup it reads before refusing
  it. A link at the output directory, or on the way to it, that is there when
  idig reaches it is still followed, which
  [#200](https://github.com/akiomik/idig/issues/200) tracks
  ([#204](https://github.com/akiomik/idig/pull/204)).
- `device pull` gives a file that replaces an earlier copy no more than that
  copy's permission bits from the moment it creates the file, not only once
  the file is complete. Before, while the new copy of a file that you had made
  private was being written, another account could open it, and keep reading
  it afterwards. Someone who can rename files in the output directory can
  still move the earlier copy away first. An access control list on the
  earlier copy is not carried over, which
  [#203](https://github.com/akiomik/idig/issues/203) tracks
  ([#202](https://github.com/akiomik/idig/pull/202)).

## [0.4.0] - 2026-12-14

### Added

- `search` and `extract` read encrypted backups. They ask for the backup
  password, or read it from `IDIG_BACKUP_PASSWORD`
  ([#116](https://github.com/akiomik/idig/pull/116)).

### Changed

- Building idig needs Rust 1.94 or later, which sea-orm 2 and sqlx 0.9
  require ([#194](https://github.com/akiomik/idig/pull/194)).

### Fixed

- `search` and `extract` open backups in folders whose path contains `?` or
  `%`, instead of failing with a connection error
  ([#121](https://github.com/akiomik/idig/pull/121)).
- `device pull` reports a device file whose name differs from an earlier one
  only in case or in Unicode form, instead of overwriting the earlier file on
  a volume that does not tell such names apart and counting both as pulled
  ([#123](https://github.com/akiomik/idig/pull/123)).
- `extract` reports a file whose backup data it cannot check, for example
  because of permissions, instead of skipping it as if the backup held no data
  for it. `list`, `search` and `extract` likewise report a backup directory or
  `Manifest.db` they cannot check, instead of saying it does not exist
  ([#130](https://github.com/akiomik/idig/pull/130)).
- `search` and `extract` read the other rows of `Manifest.db` when one of them
  holds no valid file, for example in a damaged backup, instead of failing as
  a whole. `search` warns about such rows, and `extract` reports them as
  errors ([#148](https://github.com/akiomik/idig/pull/148)).
- `extract` reports a file that would land on one it extracted earlier in the
  same run, instead of silently replacing it and counting both as extracted.
  This happens to paths that differ only in case or in Unicode form on a
  volume that does not tell them apart, and to the same path in two domains.
  `extract` and `device pull` also check files whose attributes an access
  control list hides, and refuse to replace something they cannot identify
  ([#150](https://github.com/akiomik/idig/pull/150)).
- idig no longer panics and exits with 101 when the reader of its output has
  gone, as in `idig search … | head -1`. The rest of the output is dropped,
  and the command ends as it would have. Messages that cannot be written to
  stderr are skipped, and other failures to write to stdout, such as a full
  disk, are reported as errors
  ([#171](https://github.com/akiomik/idig/pull/171)).
- `extract` exits with 1 when files could not be extracted, after showing
  them, as `device pull` does, instead of with 0. Files skipped because the
  backup holds no data for them still do not count
  ([#177](https://github.com/akiomik/idig/pull/177)).
- `device backup` replaces a directory when the device moves an item onto it,
  as libimobiledevice does, instead of failing the backup when the directory
  is not empty ([#124](https://github.com/akiomik/idig/pull/124)).

### Security

- `extract` refuses paths from the backup's file list that contain `..`, which
  a crafted backup could use to write outside the output directory
  ([#120](https://github.com/akiomik/idig/pull/120)).
- `device pull` refuses to follow symbolic links inside the output directory,
  which could redirect writes outside it
  ([#123](https://github.com/akiomik/idig/pull/123)).
- `device backup` refuses any change the device asks for outside its own
  directory, `<OUTPUT>/<UDID>`, or through a symbolic link or special file
  inside it, which a backup never holds. A refused change fails the backup,
  even if the device then reports success. `Info.plist` is checked the same
  way. The device reports its UDID itself, so one that is not made of hex
  digits and dashes is refused. An output directory whose name differs from
  Finder's backup directory only in case is refused as well, and so is the
  directory that Finder's leads to through a link, even one that does not
  exist yet. An output directory spelled with `..` right after a firmlink,
  such as `/System/Volumes/Data/private/..`, is refused, because `..` there
  does not lead to the directory before it.
  Before, it only refused changes inside Finder's backup directory. Instead, it
  now does not start if Finder's backup directory, a backup in it, or
  `<OUTPUT>/<UDID>` leads through a link inside `<OUTPUT>/<UDID>`, because the
  backup could then change where they lead, or if `<OUTPUT>/<UDID>` leads into
  Finder's backup directory or one of its backups. A backup that was moved to
  another volume and linked back, for example, can no longer be changed by
  backing up into the directory it was moved to
  ([#124](https://github.com/akiomik/idig/pull/124)).
- `extract` refuses to follow symbolic links inside the output directory, and
  replaces a link or hard link where a file goes instead of writing through
  it. A backup extracted into its own directory could otherwise write outside
  the output directory. It also refuses paths that end in `.` or `/`. A file
  that fails to extract now keeps an earlier copy. In `extract` and
  `device pull`, a file that replaces an earlier copy gets no wider
  permissions than that copy had, and a temporary file that a failure leaves
  behind is reported. Files extracted from an encrypted backup are readable
  only by you ([#137](https://github.com/akiomik/idig/pull/137)).
- `device backup` replaces `Info.plist` with a new file instead of writing
  into the earlier one, so a hard link to it, for example in a snapshot of the
  backup made with `cp -al`, keeps what it held. The new file keeps the
  earlier one's permissions. A link at `Info.plist` still stops the backup,
  and one put there after idig checked is replaced instead of written through
  ([#189](https://github.com/akiomik/idig/pull/189)).
- `search` and `extract` open a backup's `Manifest.db` read-only, so reading a
  backup no longer changes `Manifest.db` or deletes files. Before, SQLite
  rolled back a journal beside `Manifest.db`, which in a crafted backup could
  delete any file you can delete, and applied a write-ahead log to it. A
  backup whose `Manifest.db-journal` may hold an unfinished change, or whose
  `Manifest.db` is empty, is now reported instead. For a `Manifest.db` in
  write-ahead log mode, SQLite still adds `Manifest.db-shm` and an empty
  `Manifest.db-wal` beside it if they are missing, rebuilds a stale
  `Manifest.db-shm`, and gives an empty `Manifest.db-wal` the permissions of
  `Manifest.db` ([#140](https://github.com/akiomik/idig/pull/140)).
- `extract` refuses a symbolic link where a backup stores a file's data, or in
  place of the directory that holds it, and anything else that Finder does not
  store there. A crafted backup could otherwise have another of your files,
  such as a private key, copied into the output
  ([#144](https://github.com/akiomik/idig/pull/144)).
- `extract` copies only the data of an unencrypted backup's files, into files
  readable and writable only by you, as it does for an encrypted backup. It no
  longer keeps their permission bits, access control lists, extended
  attributes or flags, so a crafted backup can no longer have a file extracted
  that anyone could write, and a file with the immutable flag no longer fails.
  On APFS, extracted files no longer share their storage with the backup
  ([#155](https://github.com/akiomik/idig/pull/155)).
- `search`, `extract` and `list` refuse a symbolic link at a backup's
  `Manifest.db`, `Manifest.plist` or `Info.plist`, or beside `Manifest.db`,
  and anything else there that is not a regular file, instead of reading what
  it leads to or waiting on a pipe. A crafted backup could otherwise have
  another backup's file list or keys read instead. `device backup` does the
  same for the files of the previous backup that the phone asks for, which a
  link could otherwise have sent to the phone, and for the `Status.plist` it
  checks ([#153](https://github.com/akiomik/idig/pull/153)).
- All commands escape control characters, line and paragraph separators, and
  the characters that change the direction of text, in names from a backup
  or a device and in error messages, instead of printing them as they are. A
  crafted backup could otherwise send escape sequences to the terminal, or
  add lines to a table to forge its rows
  ([#160](https://github.com/akiomik/idig/pull/160)).
- `device pull` refuses files and folders whose names, as the phone lists
  them, hold control characters, and reports each as an error. When a file on
  the phone fails to close, idevice prints its path as it is, so a crafted
  phone could otherwise send escape sequences to the terminal
  ([#165](https://github.com/akiomik/idig/pull/165)).
- `extract` refuses to write into the backup it reads. An output directory
  that is the backup, or inside it, is refused before anything is created.
  When the output directory holds the backup, a file whose path leads into the
  backup is reported as an error, under any case or Unicode form of its
  names. A crafted backup could otherwise have one of its own files, such as
  `Manifest.db` or a stored file, replaced
  ([#166](https://github.com/akiomik/idig/pull/166)).
- A crafted Manifest.db can no longer make `search` and `extract` run until
  they are stopped. Reading it gives up once idig has spent five minutes of
  processor time since opening it, about sixty times what listing a million
  files takes. Time spent waiting for the disk does not count. An
  encrypted backup's keybag that asks for far more key derivation
  iterations than iOS writes is refused: more than 100,000,000 for `DPIC`,
  or 1,000,000 for `ITER`
  ([#168](https://github.com/akiomik/idig/pull/168)).
- idig refuses a `Manifest.plist`, `Info.plist` or `Status.plist`, or the
  entry for a file in an encrypted backup's `Manifest.db`, that holds far
  more than its size can, as a crafted binary list that refers to an array
  more than once can. Such a list could make `list`, `search`, `extract` and
  `device backup` use up memory. They also refuse one that nests arrays and
  dictionaries more than 128 deep, instead of crashing, and one that holds a
  date before the year 0, which made `list`, `search` and `extract` crash in
  an `Info.plist` or `Manifest.plist`
  ([#173](https://github.com/akiomik/idig/pull/173)).
- A property list in a backup with a date after 9999 in UTC, such as
  `9999-12-31T23:59:59-01:00` in an XML list, no longer makes `list`,
  `search`, `extract` and `device backup` crash. Such a list is treated as
  any other that cannot be read, so `list`, for one, still shows the other
  backups
  ([#176](https://github.com/akiomik/idig/pull/176)).
- In `extract` and `device pull`, a new file that replaces an earlier copy has
  its permissions narrowed through the open file instead of by its path.
  Someone who can write to the output directory could otherwise swap in a
  link to one of your files at that moment, and have that file's permissions
  widened, possibly so that others can write to it. A link or named pipe in
  place of the temporary file is now refused, but only where idig can tell
  what it is: one whose attributes an access control list hides can still be
  moved into place ([#184](https://github.com/akiomik/idig/pull/184)).
- `device backup` replaces a file when the device copies an item onto it,
  instead of writing into it, so a hard link to it, for example in a
  snapshot of the backup made with `cp -al`, keeps what it held. A file
  copied onto itself keeps its content instead of being emptied
  ([#190](https://github.com/akiomik/idig/pull/190)).
- idig bundles SQLite 3.54.1 instead of 3.46.0. Before 3.54.0, a crafted
  backup with a `Manifest.db-wal` whose page size differs from
  `Manifest.db`'s could make SQLite return stale memory from idig's process
  as part of the file list (CVE-2026-119375). `search` and `extract` now
  refuse a `Manifest.db` whose table, column or type names are not valid
  UTF-8, which the new sqlx would take for an empty file list, and one
  encoded in UTF-16, whose names cannot be checked
  ([#194](https://github.com/akiomik/idig/pull/194)).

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

[Unreleased]: https://github.com/akiomik/idig/compare/v0.6.0...HEAD
[0.6.0]: https://github.com/akiomik/idig/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/akiomik/idig/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/akiomik/idig/compare/v0.4.2...v0.5.0
[0.4.2]: https://github.com/akiomik/idig/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/akiomik/idig/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/akiomik/idig/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/akiomik/idig/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/akiomik/idig/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/akiomik/idig/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/akiomik/idig/releases/tag/v0.1.0
