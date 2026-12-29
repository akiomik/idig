//! The names of the apps on a device
//!
//! idevice has a client for the same service, but it sets aside as many bytes
//! for a reply as the device says it has, up to 4 GiB, and reads the property
//! list in it without limits on what it expands to. The device may be
//! crafted, so this client bounds both.

use anyhow::{Context as _, Result, bail, ensure};
use idevice::{Idevice, IdeviceError, IdeviceService};
use plist::{Dictionary, Value};
use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, Error as _, IgnoredAny, MapAccess, Visitor};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use crate::infrastructure::plist::bounded;
use crate::infrastructure::plist::entities::app_names::LONGEST_NAME;

/// The most bytes of a reply that are read
///
/// The three attributes asked for take a few hundred bytes for each app.
const REPLY_LIMIT: u32 = 16 << 20;

/// How many bytes the bundle IDs and names that are kept may come to
///
/// That is room for thousands of apps, and bounds what a backup's
/// `Info.plist` holds of them.
const NAMES_LIMIT: usize = 1 << 20;

/// A connection to the device's service that lists its apps
#[derive(Debug)]
#[non_exhaustive]
pub struct InstalledApps {
    idevice: Idevice,
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "there is nothing to wait for, as the trait allows"
)]
impl IdeviceService for InstalledApps {
    #[inline]
    fn service_name() -> Cow<'static, str> {
        "com.apple.mobile.installation_proxy".into()
    }

    #[inline]
    async fn from_stream(idevice: Idevice) -> Result<Self, IdeviceError> {
        Ok(Self { idevice })
    }
}

impl InstalledApps {
    /// Asks the device for its apps, and returns their names by bundle ID
    ///
    /// The name is the one on the home screen, or else the bundle's. An app
    /// without either, or whose bundle ID or name is longer than idig shows,
    /// is left out.
    ///
    /// # Errors
    /// Returns an error if the device cannot be reached or refuses, or if its
    /// reply is longer, or holds more names, than idig reads, or is no list
    /// of apps
    #[inline]
    pub async fn names(&mut self) -> Result<BTreeMap<String, String>> {
        let request = request()?;
        let request_length = u32::try_from(request.len())?;
        self.idevice.send_raw(&request_length.to_be_bytes()).await?;
        self.idevice.send_raw(&request).await?;

        let header = self.idevice.read_raw(4).await?;
        let length = u32::from_be_bytes(header.as_slice().try_into()?);
        ensure!(
            length <= REPLY_LIMIT,
            "The device's list of apps is {length} bytes long, far more than one takes"
        );
        let reply = self.idevice.read_raw(usize::try_from(length)?).await?;
        read_reply(&reply)
    }
}

/// The request for the names of all apps, those that came with the device
/// included
fn request() -> Result<Vec<u8>> {
    let attributes = ["CFBundleIdentifier", "CFBundleDisplayName", "CFBundleName"];
    let mut options = Dictionary::new();
    options.insert("ApplicationType".to_owned(), "Any".into());
    options.insert(
        "ReturnAttributes".to_owned(),
        Value::Array(attributes.into_iter().map(Value::from).collect()),
    );
    let mut request = Dictionary::new();
    request.insert("Command".to_owned(), "Lookup".into());
    request.insert("ClientOptions".to_owned(), options.into());
    let mut bytes = Vec::new();
    plist::to_writer_xml(&mut bytes, &request)?;
    Ok(bytes)
}

/// Reads the names in the device's `reply`
fn read_reply(reply: &[u8]) -> Result<BTreeMap<String, String>> {
    let mut found = Found {
        names: None,
        refused: false,
        bytes_left: NAMES_LIMIT,
    };
    bounded::from_bytes_with(ReplySeed(&mut found), reply)
        .context("Failed to read the device's list of apps")?;
    if found.refused {
        bail!("The device refused to list its apps");
    }
    found
        .names
        .context("The device's reply holds no list of apps")
}

/// What has been found in a reply
struct Found {
    /// The names by bundle ID, once a list of apps is come across
    names: Option<BTreeMap<String, String>>,
    /// Whether the device reports an error
    refused: bool,
    /// How many more bytes of bundle IDs and names may be kept
    bytes_left: usize,
}

/// Reads a reply, whose `LookupResult` holds the apps
struct ReplySeed<'found>(&'found mut Found);

impl<'de> DeserializeSeed<'de> for ReplySeed<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for ReplySeed<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a dictionary")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "LookupResult" => map.next_value_seed(AppsSeed(&mut *self.0))?,
                other => {
                    self.0.refused |= other == "Error";
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

/// Reads the apps, a dictionary from bundle ID to attributes
struct AppsSeed<'found>(&'found mut Found);

impl<'de> DeserializeSeed<'de> for AppsSeed<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for AppsSeed<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a dictionary of apps")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let names = self.0.names.get_or_insert_default();
        while let Some((bundle_id, app)) = map.next_entry::<String, App>()? {
            let Some(name) = app.display_name.or(app.name) else {
                continue;
            };
            if bundle_id.len() > LONGEST_NAME || name.len() > LONGEST_NAME {
                continue;
            }
            self.0.bytes_left = self
                .0
                .bytes_left
                .checked_sub(bundle_id.len().saturating_add(name.len()))
                .ok_or_else(|| A::Error::custom(TOO_MANY))?;
            names.insert(bundle_id, name);
        }
        Ok(())
    }
}

/// Why reading the names was stopped, when they came to more than
/// [`NAMES_LIMIT`]
const TOO_MANY: &str = "The names of its apps come to more than 1 MiB, far more than a device has";

/// The attributes of an app that idig reads
#[derive(Deserialize)]
struct App {
    #[serde(rename = "CFBundleDisplayName")]
    display_name: Option<String>,
    #[serde(rename = "CFBundleName")]
    name: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::plist::bounded::tests::{expanding, refuses_expansion};
    use pretty_assertions::assert_eq;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, duplex};

    /// An app with the attributes `attributes`
    fn app<const N: usize>(attributes: [(&str, &str); N]) -> Value {
        Value::Dictionary(
            attributes
                .into_iter()
                .map(|(key, value)| (key.to_owned(), Value::from(value)))
                .collect(),
        )
    }

    /// The device's reply that lists `apps`
    fn listing(apps: impl IntoIterator<Item = (String, Value)>) -> Result<Vec<u8>> {
        let mut reply = Dictionary::new();
        reply.insert(
            "LookupResult".to_owned(),
            Value::Dictionary(apps.into_iter().collect()),
        );
        reply.insert("Status".to_owned(), "Complete".into());
        let mut bytes = Vec::new();
        plist::to_writer_binary(&mut bytes, &reply)?;
        Ok(bytes)
    }

    /// Asks a stand-in for a device, which answers with `length` and `reply`,
    /// and returns the result and the request that it got
    async fn ask(length: u32, reply: &[u8]) -> Result<(Result<BTreeMap<String, String>>, Value)> {
        let (host, mut device) = duplex(1 << 20);
        // Written before the request, which the pipe has room for
        device.write_all(&length.to_be_bytes()).await?;
        device.write_all(reply).await?;
        let mut apps = InstalledApps::from_stream(Idevice::new(Box::new(host), "test")).await?;

        let names = apps.names().await;
        // Closes the pipe, so that a request that never came is an error
        drop(apps);

        let mut request = vec![0; usize::try_from(device.read_u32().await?)?];
        device.read_exact(&mut request).await?;
        Ok((names, plist::from_bytes(&request)?))
    }

    /// The message of the error in `result`
    fn message<T>(result: Result<T>) -> String {
        result.err().map_or_default(|error| format!("{error:#}"))
    }

    #[test]
    fn test_service_name() {
        assert_eq!(
            InstalledApps::service_name(),
            "com.apple.mobile.installation_proxy"
        );
    }

    /// The device is asked for the names of all apps, and each app gets the
    /// name on the home screen, or else its bundle's
    #[tokio::test]
    async fn test_names_asks_for_every_app() -> Result<()> {
        let reply = listing([
            (
                "com.example.a".to_owned(),
                app([("CFBundleDisplayName", "Shown"), ("CFBundleName", "a")]),
            ),
            ("com.example.b".to_owned(), app([("CFBundleName", "b")])),
            (
                "com.example.c".to_owned(),
                app([("CFBundleIdentifier", "com.example.c")]),
            ),
        ])?;

        let (names, request) = ask(u32::try_from(reply.len())?, &reply).await?;

        assert_eq!(
            names?,
            BTreeMap::from([
                ("com.example.a".to_owned(), "Shown".to_owned()),
                ("com.example.b".to_owned(), "b".to_owned()),
            ])
        );
        let request = request.into_dictionary().unwrap_or_default();
        assert_eq!(request.get("Command"), Some(&"Lookup".into()));
        let options = request.get("ClientOptions").and_then(Value::as_dictionary);
        assert_eq!(
            options.and_then(|options| options.get("ApplicationType")),
            Some(&"Any".into())
        );
        assert_eq!(
            options.and_then(|options| options.get("ReturnAttributes")),
            Some(&Value::Array(vec![
                "CFBundleIdentifier".into(),
                "CFBundleDisplayName".into(),
                "CFBundleName".into(),
            ]))
        );
        Ok(())
    }

    /// A reply longer than the limit is refused by its length alone, before
    /// any of it is read. One of the limit is read, which fails here as the
    /// device sends nothing more.
    #[tokio::test]
    async fn test_names_refuses_a_reply_past_the_limit() -> Result<()> {
        let mut errors = Vec::new();
        for length in [REPLY_LIMIT + 1, REPLY_LIMIT] {
            let (host, mut device) = duplex(1 << 10);
            device.write_u32(length).await?;
            device.shutdown().await?;
            let mut apps = InstalledApps::from_stream(Idevice::new(Box::new(host), "test")).await?;
            errors.push(apps.names().await.map_err(|error| format!("{error:#}")));
        }

        let past = "The device's list of apps is 16777217 bytes long, far more than one takes";
        assert_eq!(errors[0], Err(past.to_owned()));
        assert!(
            errors[1]
                .as_ref()
                .is_err_and(|error| !error.contains("far more")),
            "{errors:?}"
        );
        Ok(())
    }

    /// A bundle ID or name longer than 255 bytes is left out, and others are
    /// kept
    #[test]
    fn test_leaves_out_long_names() -> Result<()> {
        let (longest, over) = ("a".repeat(255), "b".repeat(256));
        let found = read_reply(&listing([
            (longest.clone(), app([("CFBundleName", &longest)])),
            (over.clone(), app([("CFBundleName", "short")])),
            ("id".to_owned(), app([("CFBundleName", &over)])),
        ])?)?;

        assert_eq!(found, BTreeMap::from([(longest.clone(), longest)]));
        Ok(())
    }

    /// Names may come to 1 MiB, and no more
    #[test]
    fn test_refuses_more_names_than_a_device_has() -> Result<()> {
        // 256 bytes each: a bundle ID of 6 and a name of 250
        let apps = |count: u32| {
            listing((0..count).map(|index| {
                (
                    format!("{index:06}"),
                    app([("CFBundleName", "a".repeat(250).as_str())]),
                )
            }))
        };

        assert_eq!(read_reply(&apps(4096)?)?.len(), 4096);
        assert!(message(read_reply(&apps(4097)?)).contains(TOO_MANY));
        Ok(())
    }

    /// A reply that expands, one that reports an error, and one without apps
    /// are errors. No apps at all are not.
    #[test]
    fn test_refuses_replies_that_hold_no_list() -> Result<()> {
        let reply = |entries: &str| format!("<plist><dict>{entries}</dict></plist>");

        let expands = read_reply(&expanding(40)?).err();
        assert!(
            expands.as_ref().is_some_and(refuses_expansion),
            "{expands:?}"
        );
        assert_eq!(
            message(read_reply(
                reply("<key>Error</key><string>APIInternalError</string>").as_bytes()
            )),
            "The device refused to list its apps"
        );
        assert_eq!(
            message(read_reply(
                reply("<key>Status</key><string>Complete</string>").as_bytes()
            )),
            "The device's reply holds no list of apps"
        );
        assert!(message(read_reply(b"no list")).starts_with("Failed to read the device's list"));
        assert!(message(read_reply(b"<plist><array/></plist>")).contains("expected a dictionary"));
        assert!(
            message(read_reply(
                reply("<key>LookupResult</key><string>text</string>").as_bytes()
            ))
            .contains("expected a dictionary of apps")
        );
        assert_eq!(read_reply(&listing([])?)?, BTreeMap::new());
        Ok(())
    }
}
