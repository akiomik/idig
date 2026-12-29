use crate::application::stored_files::BackupDir;
use crate::infrastructure::plist::bounded;
use anyhow::{Context as _, Result};
use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, Error as _, IgnoredAny, MapAccess, Visitor};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// The longest name of an app that is shown, in bytes, which is as long as a
/// domain can be
///
/// A table pads every row to its widest cell, so a long name would make the
/// output grow with its length times the number of rows.
pub(crate) const LONGEST_NAME: usize = 255;

/// The key in the `Info.plist` of a backup that idig made, which Finder does
/// not write, of a dictionary from bundle ID to the app's name on the device
pub(crate) const IDIG_NAMES: &str = "idig Application Names";

/// The names of apps in a backup's `Info.plist`
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AppNames {
    /// The names in the App Store, or on the device for an app that has none
    /// there in a backup that idig made, by bundle ID
    ///
    /// An app that the list gives no name is left out, as those that came
    /// with the device or from elsewhere can be.
    pub names: BTreeMap<String, String>,
    /// How many apps have metadata that cannot be read, or a name that is
    /// too long to show
    pub unreadable: usize,
}

impl AppNames {
    /// Reads the names of the apps with the bundle IDs `wanted` from
    /// `Info.plist` in `backup`, which finds none if the backup has no such
    /// list
    ///
    /// Each app's metadata is a property list within the list. A crafted
    /// list can refer to one such value from many apps, so that together
    /// they come to far more than it holds. So each is read as it is come
    /// across, once for each app that is wanted, and only its name is kept.
    /// Together they may come to no more than the size of `Info.plist`, which
    /// holds for every list that stores them.
    ///
    /// # Errors
    /// Returns an error if `Info.plist` is a symbolic link or not a regular
    /// file, or cannot be opened, read or parsed, or is larger than
    /// [`bounded::FILE_SIZE_LIMIT`], or its apps' metadata comes to more than
    /// it holds
    #[inline]
    pub fn load(backup: &BackupDir, wanted: BTreeSet<&str>) -> Result<Self> {
        let Some(file) = backup.open_file("Info.plist")? else {
            return Ok(Self::default());
        };
        bounded::read_file(file)
            .and_then(|bytes| Self::read(&bytes, wanted))
            .with_context(|| {
                format!(
                    "Failed to read {}",
                    backup.path().join("Info.plist").display()
                )
            })
    }

    /// Reads the names of the apps `wanted` from the `Info.plist` in `bytes`
    fn read(bytes: &[u8], wanted: BTreeSet<&str>) -> Result<Self> {
        let mut found = Self::default();
        let mut on_device = BTreeMap::new();
        let reader = Reader {
            on_device_wanted: wanted.clone(),
            on_device: &mut on_device,
            wanted,
            bytes_left: bytes.len(),
            found: &mut found,
        };
        bounded::from_bytes_with(InfoSeed(reader), bytes)?;
        for (bundle_id, name) in on_device {
            if name.len() <= LONGEST_NAME {
                found.names.entry(bundle_id).or_insert(name);
            } else {
                found.unreadable = found.unreadable.saturating_add(1);
            }
        }
        Ok(found)
    }
}

/// The part of an app's `iTunesMetadata` that idig reads
#[derive(Deserialize)]
struct Metadata {
    #[serde(rename = "itemName")]
    item_name: Option<String>,
}

/// What is still to be read, and what has been found
struct Reader<'names> {
    /// The bundle IDs whose apps have not been come across
    wanted: BTreeSet<&'names str>,
    /// How many more bytes of metadata may be read
    bytes_left: usize,
    found: &'names mut AppNames,
    /// The bundle IDs whose names on the device have not been come across
    on_device_wanted: BTreeSet<&'names str>,
    /// The names on the device, by bundle ID
    on_device: &'names mut BTreeMap<String, String>,
}

impl Reader<'_> {
    /// Takes the name of the app `bundle_id` from its `metadata`, or returns
    /// `None` if all metadata comes to more than the list holds
    fn take(&mut self, bundle_id: String, metadata: &[u8]) -> Option<()> {
        self.bytes_left = self.bytes_left.checked_sub(metadata.len())?;
        match bounded::from_nested_bytes::<Metadata>(metadata) {
            Ok(Metadata { item_name: None }) => {}
            Ok(Metadata {
                item_name: Some(name),
            }) if name.len() <= LONGEST_NAME => {
                self.found.names.insert(bundle_id, name);
            }
            Ok(_) | Err(_) => self.found.unreadable = self.found.unreadable.saturating_add(1),
        }
        Some(())
    }
}

/// Reads `Info.plist`, of which only `Applications` and [`IDIG_NAMES`] matter
struct InfoSeed<'names>(Reader<'names>);

impl<'de> DeserializeSeed<'de> for InfoSeed<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for InfoSeed<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a dictionary")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key::<String>()? {
            if key == "Applications" {
                map.next_value_seed(AppsSeed(&mut self.0))?;
            } else if key == IDIG_NAMES {
                map.next_value_seed(OnDeviceSeed(&mut self.0))?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

/// Reads `Applications`, a dictionary from bundle ID to app
struct AppsSeed<'reader, 'names>(&'reader mut Reader<'names>);

impl<'de> DeserializeSeed<'de> for AppsSeed<'_, '_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for AppsSeed<'_, '_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a dictionary of apps")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(bundle_id) = map.next_key::<String>()? {
            // A bundle ID is read once, however often a crafted list has it.
            if self.0.wanted.remove(bundle_id.as_str()) {
                let app: App = map.next_value()?;
                if let Some(metadata) = app.metadata {
                    self.0
                        .take(bundle_id, metadata.as_ref())
                        .ok_or_else(|| A::Error::custom(TOO_MUCH))?;
                }
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

/// Reads [`IDIG_NAMES`], a dictionary from bundle ID to name
struct OnDeviceSeed<'reader, 'names>(&'reader mut Reader<'names>);

impl<'de> DeserializeSeed<'de> for OnDeviceSeed<'_, '_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for OnDeviceSeed<'_, '_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a dictionary of names")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(bundle_id) = map.next_key::<String>()? {
            if self.0.on_device_wanted.remove(bundle_id.as_str()) {
                // One that is too long is not kept, but known to be there.
                let mut name: String = map.next_value()?;
                name.truncate(name.floor_char_boundary(LONGEST_NAME.saturating_add(4)));
                self.0.on_device.insert(bundle_id, name);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

/// Why reading the names was stopped, when the apps' metadata came to more
/// than the list holds
const TOO_MUCH: &str = "The apps' metadata comes to more data than the list holds, which only a \
                        crafted one can do";

/// The part of an app's entry in `Applications` that idig reads
#[derive(Deserialize)]
struct App {
    #[serde(rename = "iTunesMetadata")]
    metadata: Option<plist::Data>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::plist::bounded::tests::{expanding, refuses_expansion};
    use assert_fs::TempDir;
    use assert_fs::prelude::*;
    use plist::{Dictionary, Value};
    use pretty_assertions::assert_eq;
    use std::fmt::Write as _;

    /// A dictionary of `entries`
    fn dictionary<const N: usize>(entries: [(&str, Value); N]) -> Value {
        Value::Dictionary(
            entries
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect::<Dictionary>(),
        )
    }

    /// `value` as a binary property list
    fn binary(value: &Value) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        plist::to_writer_binary(&mut bytes, value)?;
        Ok(bytes)
    }

    /// An app whose metadata names it `name`, laid out as Finder does
    fn app(name: &str) -> Result<Value> {
        let metadata = dictionary([
            ("artistName", "Example Inc.".into()),
            ("itemName", name.into()),
        ]);
        Ok(dictionary([
            ("ApplicationSINF", Value::Data(vec![0; 8])),
            ("PlaceholderIcon", Value::Data(vec![0; 8])),
            ("iTunesMetadata", Value::Data(binary(&metadata)?)),
        ]))
    }

    /// The names of the apps `wanted` in a list whose `Applications` are
    /// `apps`
    fn names<const N: usize>(apps: [(&str, Value); N], wanted: &[&str]) -> Result<AppNames> {
        let info = dictionary([
            ("Device Name", "iPhone".into()),
            ("Applications", dictionary(apps)),
            ("Installed Applications", Value::Array(Vec::new())),
        ]);
        AppNames::read(&binary(&info)?, wanted.iter().copied().collect())
    }

    /// Pairs of a bundle ID and a name, as `AppNames` holds them
    fn pairs<const N: usize>(pairs: [(&str, &str); N]) -> BTreeMap<String, String> {
        pairs
            .into_iter()
            .map(|(id, name)| (id.to_owned(), name.to_owned()))
            .collect()
    }

    /// Only the apps asked for are named, and one that the list gives no
    /// name is no error
    #[test]
    fn test_reads_the_names_that_the_list_gives() -> Result<()> {
        let unnamed = dictionary([("kind", "software".into())]);
        let found = names(
            [
                ("com.example.a", app("Example A")?),
                ("com.example.b", app("例")?),
                ("com.example.other", app("Not asked for")?),
                ("com.example.no-metadata", dictionary([])),
                (
                    "com.example.no-name",
                    dictionary([("iTunesMetadata", Value::Data(binary(&unnamed)?))]),
                ),
            ],
            &[
                "com.example.a",
                "com.example.b",
                "com.example.no-metadata",
                "com.example.no-name",
                "com.example.not-listed",
            ],
        )?;

        assert_eq!(
            found,
            AppNames {
                names: pairs([("com.example.a", "Example A"), ("com.example.b", "例")]),
                unreadable: 0,
            }
        );
        Ok(())
    }

    /// Metadata that cannot be read, or that holds a name longer than 255
    /// bytes, counts as unreadable, and the other apps are still named
    #[test]
    fn test_counts_the_apps_whose_metadata_cannot_be_read() -> Result<()> {
        let longest = "a".repeat(255);
        let not_text = dictionary([("itemName", Value::Boolean(true))]);
        let found = names(
            [
                ("longest", app(&longest)?),
                ("too-long", app(&"a".repeat(256))?),
                (
                    "damaged",
                    dictionary([("iTunesMetadata", Value::Data(b"no list".to_vec()))]),
                ),
                (
                    "not-text",
                    dictionary([("iTunesMetadata", Value::Data(binary(&not_text)?))]),
                ),
                (
                    "expanding",
                    dictionary([("iTunesMetadata", Value::Data(expanding(40)?))]),
                ),
            ],
            &["longest", "too-long", "damaged", "not-text", "expanding"],
        )?;

        assert_eq!(
            found,
            AppNames {
                names: pairs([("longest", &longest)]),
                unreadable: 4,
            }
        );
        Ok(())
    }

    /// Apps that share one metadata value, which come to more than the list
    /// holds, stop the reading, unless they are not asked for
    #[test]
    fn test_refuses_metadata_that_many_apps_share() -> Result<()> {
        // The writer stores equal data once.
        let shared = app(&"a".repeat(200))?;
        let ids: Vec<String> = (0..100).map(|index| format!("app{index:03}")).collect();
        let apps: Dictionary = ids.iter().map(|id| (id.clone(), shared.clone())).collect();
        let info = binary(&dictionary([("Applications", Value::Dictionary(apps))]))?;
        assert!(info.len() < 100 * 200, "{}", info.len());

        let all = AppNames::read(&info, ids.iter().map(String::as_str).collect());
        let one = AppNames::read(&info, BTreeSet::from(["app050"]))?;

        let error = all.err().map_or_default(|error| format!("{error:#}"));
        assert!(error.contains(TOO_MUCH), "{error}");
        assert_eq!(one.names.len(), 1);
        Ok(())
    }

    /// A name that idig wrote is used for an app that has none in the App
    /// Store, whichever comes first in the list
    #[test]
    fn test_reads_the_names_that_idig_wrote() -> Result<()> {
        let long = "é".repeat(200);
        let on_device = || {
            dictionary([
                ("both", "On the device".into()),
                ("only-device", "Notes".into()),
                ("other", "Not asked for".into()),
                ("too-long", long.as_str().into()),
            ])
        };
        let store = dictionary([("both", app("In the store")?)]);
        for info in [
            dictionary([("Applications", store.clone()), (IDIG_NAMES, on_device())]),
            dictionary([(IDIG_NAMES, on_device()), ("Applications", store)]),
        ] {
            let found = AppNames::read(
                &binary(&info)?,
                BTreeSet::from(["both", "only-device", "too-long"]),
            )?;

            assert_eq!(
                found,
                AppNames {
                    names: pairs([("both", "In the store"), ("only-device", "Notes")]),
                    unreadable: 1,
                }
            );
        }
        Ok(())
    }

    /// An app that a crafted list has more than once is read once
    #[test]
    fn test_reads_each_app_once() -> Result<()> {
        let mut entries = String::new();
        for name in ["first", "second"] {
            write!(
                entries,
                "<key>a</key><dict><key>iTunesMetadata</key><data>{}</data></dict>",
                // `<plist><dict><key>itemName</key><string>first</string></dict></plist>`
                // and the same with `second`
                if name == "first" {
                    "PHBsaXN0PjxkaWN0PjxrZXk+aXRlbU5hbWU8L2tleT48c3RyaW5nPmZpcnN0PC9zdHJpbmc+PC9kaWN0PjwvcGxpc3Q+"
                } else {
                    "PHBsaXN0PjxkaWN0PjxrZXk+aXRlbU5hbWU8L2tleT48c3RyaW5nPnNlY29uZDwvc3RyaW5nPjwvZGljdD48L3BsaXN0Pg=="
                }
            )?;
        }
        let info =
            format!("<plist><dict><key>Applications</key><dict>{entries}</dict></dict></plist>");

        let found = AppNames::read(info.as_bytes(), BTreeSet::from(["a"]))?;

        assert_eq!(found.names, pairs([("a", "first")]));
        Ok(())
    }

    /// Without `Info.plist`, or without apps in it, no app has a name
    #[test]
    fn test_load_finds_no_names_where_there_are_none() -> Result<()> {
        let dir = TempDir::new()?;
        let backup = BackupDir::open(dir.path())?;
        let without_list = AppNames::load(&backup, BTreeSet::from(["a"]))?;
        dir.child("Info.plist")
            .write_binary(&binary(&dictionary([("Device Name", "iPhone".into())]))?)?;

        let without_apps = AppNames::load(&backup, BTreeSet::from(["a"]))?;

        assert_eq!(without_list, AppNames::default());
        assert_eq!(without_apps, AppNames::default());
        Ok(())
    }

    /// A list that cannot be read is an error that names it: one that is
    /// damaged, one that expands, and a symbolic link
    #[test]
    fn test_load_fails_on_a_list_that_cannot_be_read() -> Result<()> {
        let dir = TempDir::new()?;
        let backup = BackupDir::open(dir.path())?;
        let load = || AppNames::load(&backup, BTreeSet::from(["a"])).err();
        let info = dir.child("Info.plist");

        for (damaged, reason) in [
            (b"no list".to_vec(), ""),
            (binary(&Value::Array(Vec::new()))?, "expected a dictionary"),
            (
                binary(&dictionary([("Applications", "text".into())]))?,
                "expected a dictionary of apps",
            ),
            (
                binary(&dictionary([(IDIG_NAMES, "text".into())]))?,
                "expected a dictionary of names",
            ),
        ] {
            info.write_binary(&damaged)?;
            let error = load().map_or_default(|error| format!("{error:#}"));
            assert!(error.contains("Failed to read"), "{error}");
            assert!(error.contains("Info.plist"), "{error}");
            assert!(error.contains(reason), "{error}");
        }

        info.write_binary(&expanding(40)?)?;
        let error = load();
        assert!(error.as_ref().is_some_and(refuses_expansion), "{error:?}");

        #[cfg(unix)]
        {
            use std::fs::remove_file;
            use std::os::unix::fs::symlink;
            remove_file(info.path())?;
            dir.child("elsewhere.plist")
                .write_binary(&binary(&dictionary([]))?)?;
            symlink("elsewhere.plist", info.path())?;
            assert!(load().is_some());
        }
        Ok(())
    }
}
