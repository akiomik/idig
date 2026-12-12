//! The keybag that holds an encrypted backup's class keys
//!
//! An encrypted backup stores its keybag in `BackupKeyBag` in Manifest.plist.
//! The keybag is a list of tag, length, value entries. Its class keys are
//! wrapped (RFC 3394) with a key derived from the backup password, and they in
//! turn wrap the keys of Manifest.db and of each file.

use aes::cipher::generic_array::GenericArray;
use aes_kw::KekAes256;
use anyhow::{Context as _, Result, bail};
use ring::pbkdf2;
use secrecy::{ExposeSecret as _, ExposeSecretMut as _, SecretBox, SecretString};
use std::collections::BTreeMap;
use std::num::NonZeroU32;

/// Length of the AES-256 keys in a backup
pub const KEY_LEN: usize = 32;

/// Length of an AES-256 key wrapped with RFC 3394
const WRAPPED_KEY_LEN: usize = 40;

/// Bit in `WRAP` for class keys wrapped with the password-derived key
const WRAP_PASSCODE: u32 = 2;

/// `KTYP` of class keys that are AES keys
const KEY_TYPE_AES: u32 = 0;

/// An AES-256 key that is cleared from memory when dropped and hidden from
/// `Debug` output
pub type Key = SecretBox<[u8; KEY_LEN]>;

/// Returns a new all-zero key to fill in
fn new_key() -> Key {
    SecretBox::new(Box::new([0; KEY_LEN]))
}

/// A backup keybag whose class keys are still wrapped
#[derive(Debug)]
#[non_exhaustive]
pub struct Keybag {
    salt: Vec<u8>,
    iterations: NonZeroU32,
    /// Salt and iterations of the first derivation step, added in iOS 10.2
    first_step: Option<(Vec<u8>, NonZeroU32)>,
    class_keys: BTreeMap<u32, WrappedClassKey>,
}

#[derive(Debug, Default)]
struct WrappedClassKey {
    class: Option<u32>,
    wrap: u32,
    key_type: u32,
    wrapped: Option<Vec<u8>>,
}

impl Keybag {
    /// Parses a keybag from its serialized form
    ///
    /// # Errors
    /// Returns an error if the data is truncated or lacks the salt or the
    /// iteration count
    #[inline]
    pub fn parse(data: &[u8]) -> Result<Self> {
        let mut salt = None;
        let mut iterations = None;
        let mut first_salt = None;
        let mut first_iterations = None;
        let mut class_keys = BTreeMap::new();
        // The first UUID identifies the keybag; each later one starts a class key.
        let mut seen_keybag_uuid = false;
        let mut current: Option<WrappedClassKey> = None;

        for (tag, value) in entries(data)? {
            match (tag, current.as_mut()) {
                (b"UUID", _) => {
                    if seen_keybag_uuid {
                        insert_class_key(&mut class_keys, current.take());
                        current = Some(WrappedClassKey::default());
                    } else {
                        seen_keybag_uuid = true;
                    }
                }
                (b"CLAS", Some(key)) => key.class = Some(read_u32(*tag, value)?),
                (b"WRAP", Some(key)) => key.wrap = read_u32(*tag, value)?,
                (b"KTYP", Some(key)) => key.key_type = read_u32(*tag, value)?,
                (b"WPKY", Some(key)) => key.wrapped = Some(value.to_vec()),
                (b"SALT", None) => salt = Some(value.to_vec()),
                (b"ITER", None) => iterations = Some(read_count(*tag, value)?),
                (b"DPSL", None) => first_salt = Some(value.to_vec()),
                (b"DPIC", None) => first_iterations = Some(read_count(*tag, value)?),
                _ => {}
            }
        }
        insert_class_key(&mut class_keys, current);

        Ok(Self {
            salt: salt.context("The keybag has no salt")?,
            iterations: iterations.context("The keybag has no iteration count")?,
            first_step: first_salt.zip(first_iterations),
            class_keys,
        })
    }

    /// Derives the key from `password` and unwraps the class keys with it
    ///
    /// This takes a few seconds, as intended by the large iteration count.
    ///
    /// # Errors
    /// Returns an error if the password is wrong or the keybag has no class
    /// keys that a password unlocks
    #[inline]
    pub fn unlock(&self, password: &SecretString) -> Result<UnlockedKeybag> {
        let password = password.expose_secret().as_bytes();
        let mut password_key = new_key();
        match &self.first_step {
            Some((salt, iterations)) => {
                let mut first = new_key();
                pbkdf2::derive(
                    pbkdf2::PBKDF2_HMAC_SHA256,
                    *iterations,
                    salt,
                    password,
                    first.expose_secret_mut(),
                );
                pbkdf2::derive(
                    pbkdf2::PBKDF2_HMAC_SHA1,
                    self.iterations,
                    &self.salt,
                    first.expose_secret(),
                    password_key.expose_secret_mut(),
                );
            }
            None => pbkdf2::derive(
                pbkdf2::PBKDF2_HMAC_SHA1,
                self.iterations,
                &self.salt,
                password,
                password_key.expose_secret_mut(),
            ),
        }

        let mut attempted = 0_usize;
        let mut class_keys = BTreeMap::new();
        for (class, key) in &self.class_keys {
            let Some(wrapped) = key.wrapped.as_deref() else {
                continue;
            };
            if key.wrap & WRAP_PASSCODE == 0 || key.key_type != KEY_TYPE_AES {
                continue;
            }
            attempted = attempted.saturating_add(1);
            if let Ok(unwrapped) = unwrap(&password_key, wrapped) {
                class_keys.insert(*class, unwrapped);
            }
        }

        if attempted == 0 {
            bail!("The backup's keybag has no keys that the password unlocks");
        }
        if class_keys.is_empty() {
            bail!("The backup password is incorrect");
        }
        Ok(UnlockedKeybag { class_keys })
    }
}

/// A keybag whose class keys have been unwrapped
#[derive(Debug)]
#[non_exhaustive]
pub struct UnlockedKeybag {
    class_keys: BTreeMap<u32, Key>,
}

impl UnlockedKeybag {
    /// Unwraps a key stored as a little-endian protection class followed by
    /// the wrapped key, as in `ManifestKey` and each file's `EncryptionKey`
    ///
    /// # Errors
    /// Returns an error if the data is malformed, the class key is missing, or
    /// the key does not unwrap
    #[inline]
    pub fn unwrap_class_prefixed_key(&self, data: &[u8]) -> Result<Key> {
        let (class, wrapped) = data
            .split_first_chunk::<4>()
            .context("The wrapped key is too short")?;
        self.unwrap_key(u32::from_le_bytes(*class), wrapped)
    }

    /// Unwraps `wrapped` with the key of protection class `class`
    ///
    /// # Errors
    /// Returns an error if the class key is missing or the key does not unwrap
    #[inline]
    pub fn unwrap_key(&self, class: u32, wrapped: &[u8]) -> Result<Key> {
        let class_key = self
            .class_keys
            .get(&class)
            .with_context(|| format!("The backup has no key for protection class {class}"))?;
        unwrap(class_key, wrapped)
            .with_context(|| format!("Failed to unwrap a key of protection class {class}"))
    }
}

/// Unwraps an AES-256 key wrapped with RFC 3394
fn unwrap(key_encryption_key: &Key, wrapped: &[u8]) -> Result<Key> {
    if wrapped.len() != WRAPPED_KEY_LEN {
        bail!(
            "A wrapped key is {} bytes long instead of {WRAPPED_KEY_LEN}",
            wrapped.len()
        );
    }
    let kek = KekAes256::new(GenericArray::from_slice(key_encryption_key.expose_secret()));
    let mut key = new_key();
    kek.unwrap(wrapped, key.expose_secret_mut())
        .map_err(|_| anyhow::anyhow!("The key failed its integrity check"))?;
    Ok(key)
}

fn insert_class_key(class_keys: &mut BTreeMap<u32, WrappedClassKey>, key: Option<WrappedClassKey>) {
    if let Some(key) = key
        && let Some(class) = key.class
    {
        class_keys.insert(class, key);
    }
}

/// Splits keybag data into its tag, length, value entries
fn entries(data: &[u8]) -> Result<Vec<(&[u8; 4], &[u8])>> {
    let mut entries = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let (tag, after_tag) = rest
            .split_first_chunk::<4>()
            .context("The keybag is truncated")?;
        let (length, after_length) = after_tag
            .split_first_chunk::<4>()
            .context("The keybag is truncated")?;
        let length = usize::try_from(u32::from_be_bytes(*length))?;
        if after_length.len() < length {
            bail!("The keybag is truncated");
        }
        let (value, after_value) = after_length.split_at(length);
        entries.push((tag, value));
        rest = after_value;
    }
    Ok(entries)
}

fn read_u32(tag: [u8; 4], value: &[u8]) -> Result<u32> {
    let bytes: [u8; 4] = value.try_into().with_context(|| {
        format!(
            "The keybag's {} entry is not a 4-byte number",
            String::from_utf8_lossy(&tag)
        )
    })?;
    Ok(u32::from_be_bytes(bytes))
}

fn read_count(tag: [u8; 4], value: &[u8]) -> Result<NonZeroU32> {
    NonZeroU32::new(read_u32(tag, value)?).with_context(|| {
        format!(
            "The keybag's {} entry is zero",
            String::from_utf8_lossy(&tag)
        )
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub const PASSWORD: &str = "correct horse";

    /// `text` as a password
    pub fn secret(text: &str) -> SecretString {
        SecretString::from(text)
    }

    /// Wraps `key` with `key_encryption_key` (RFC 3394)
    pub fn wrap(key_encryption_key: &[u8; KEY_LEN], key: &[u8; KEY_LEN]) -> Result<Vec<u8>> {
        let kek = KekAes256::new(GenericArray::from_slice(key_encryption_key));
        let mut wrapped = vec![0; WRAPPED_KEY_LEN];
        kek.wrap(key, &mut wrapped)
            .map_err(|_| anyhow::anyhow!("Failed to wrap a key"))?;
        Ok(wrapped)
    }

    fn entry(tag: [u8; 4], value: &[u8]) -> Vec<u8> {
        let mut bytes = tag.to_vec();
        bytes.extend_from_slice(&u32::try_from(value.len()).unwrap_or(0).to_be_bytes());
        bytes.extend_from_slice(value);
        bytes
    }

    /// The key that the test keybag derives from `PASSWORD`
    fn password_key(first_step: bool) -> [u8; KEY_LEN] {
        let mut key = [0; KEY_LEN];
        if first_step {
            let mut first = [0; KEY_LEN];
            pbkdf2::derive(
                pbkdf2::PBKDF2_HMAC_SHA256,
                NonZeroU32::MIN.saturating_add(2),
                b"first salt",
                PASSWORD.as_bytes(),
                &mut first,
            );
            pbkdf2::derive(
                pbkdf2::PBKDF2_HMAC_SHA1,
                NonZeroU32::MIN.saturating_add(1),
                b"salt",
                &first,
                &mut key,
            );
        } else {
            pbkdf2::derive(
                pbkdf2::PBKDF2_HMAC_SHA1,
                NonZeroU32::MIN.saturating_add(1),
                b"salt",
                PASSWORD.as_bytes(),
                &mut key,
            );
        }
        key
    }

    /// Builds a keybag laid out like a real one, with class keys
    /// `[class; 32]` for each of `classes`
    pub fn keybag_bytes(first_step: bool, classes: &[u32]) -> Result<Vec<u8>> {
        let password_key = password_key(first_step);
        let mut bytes = Vec::new();
        bytes.extend(entry(*b"VERS", &5_u32.to_be_bytes()));
        bytes.extend(entry(*b"TYPE", &1_u32.to_be_bytes()));
        bytes.extend(entry(*b"UUID", &[1; 16]));
        bytes.extend(entry(*b"HMCK", &[2; 40]));
        bytes.extend(entry(*b"WRAP", &0_u32.to_be_bytes()));
        bytes.extend(entry(*b"SALT", b"salt"));
        bytes.extend(entry(*b"ITER", &2_u32.to_be_bytes()));
        if first_step {
            bytes.extend(entry(*b"DPWT", &1_u32.to_be_bytes()));
            bytes.extend(entry(*b"DPIC", &3_u32.to_be_bytes()));
            bytes.extend(entry(*b"DPSL", b"first salt"));
        }
        for &class in classes {
            let class_key = [u8::try_from(class).unwrap_or(0); KEY_LEN];
            bytes.extend(entry(*b"UUID", &[3; 16]));
            bytes.extend(entry(*b"CLAS", &class.to_be_bytes()));
            bytes.extend(entry(*b"WRAP", &3_u32.to_be_bytes()));
            bytes.extend(entry(*b"KTYP", &0_u32.to_be_bytes()));
            bytes.extend(entry(*b"WPKY", &wrap(&password_key, &class_key)?));
        }
        Ok(bytes)
    }

    #[test]
    fn test_unlock_with_both_derivation_steps() -> Result<()> {
        let keybag = Keybag::parse(&keybag_bytes(true, &[1, 3])?)?;

        let unlocked = keybag.unlock(&secret(PASSWORD))?;

        let file_key = [7; KEY_LEN];
        let wrapped = wrap(&[3; KEY_LEN], &file_key)?;
        assert_eq!(*unlocked.unwrap_key(3, &wrapped)?.expose_secret(), file_key);
        Ok(())
    }

    #[test]
    fn test_unlock_with_one_derivation_step() -> Result<()> {
        let keybag = Keybag::parse(&keybag_bytes(false, &[1])?)?;

        let unlocked = keybag.unlock(&secret(PASSWORD))?;

        let wrapped = wrap(&[1; KEY_LEN], &[9; KEY_LEN])?;
        assert_eq!(
            *unlocked.unwrap_key(1, &wrapped)?.expose_secret(),
            [9; KEY_LEN]
        );
        Ok(())
    }

    #[test]
    fn test_unlock_rejects_wrong_password() -> Result<()> {
        let keybag = Keybag::parse(&keybag_bytes(true, &[1, 3])?)?;

        let error = keybag.unlock(&secret("wrong")).err().context("unlocked")?;

        assert_eq!(error.to_string(), "The backup password is incorrect");
        Ok(())
    }

    #[test]
    fn test_unwrap_class_prefixed_key() -> Result<()> {
        let unlocked = Keybag::parse(&keybag_bytes(true, &[3])?)?.unlock(&secret(PASSWORD))?;
        let mut data = 3_u32.to_le_bytes().to_vec();
        data.extend(wrap(&[3; KEY_LEN], &[5; KEY_LEN])?);

        assert_eq!(
            *unlocked.unwrap_class_prefixed_key(&data)?.expose_secret(),
            [5; KEY_LEN]
        );
        // A class the keybag has no key for
        let mut other = 4_u32.to_le_bytes().to_vec();
        other.extend(wrap(&[4; KEY_LEN], &[5; KEY_LEN])?);
        assert!(unlocked.unwrap_class_prefixed_key(&other).is_err());
        // A key wrapped with another class's key
        let mut tampered = 3_u32.to_le_bytes().to_vec();
        tampered.extend(wrap(&[1; KEY_LEN], &[5; KEY_LEN])?);
        assert!(unlocked.unwrap_class_prefixed_key(&tampered).is_err());
        Ok(())
    }

    /// The AES key schedules in the ciphers used here must be cleared when
    /// the ciphers are dropped, not only the keys they were made from
    #[test]
    fn test_ciphers_clear_their_key_schedules() {
        use aes::Aes256;
        use cbc::Decryptor;
        use secrecy::zeroize::ZeroizeOnDrop;
        fn clears_on_drop<T: ZeroizeOnDrop>() {}
        clears_on_drop::<Aes256>();
        clears_on_drop::<Decryptor<Aes256>>();
    }

    #[test]
    fn test_debug_output_hides_keys() -> Result<()> {
        let unlocked = Keybag::parse(&keybag_bytes(true, &[3])?)?.unlock(&secret(PASSWORD))?;

        let output = format!("{unlocked:?}");

        assert!(!output.contains("3, 3, 3"), "{output}");
        Ok(())
    }

    #[test]
    fn test_parse_rejects_truncated_keybag() -> Result<()> {
        let bytes = keybag_bytes(true, &[1])?;

        for length in [3, 6, 20, bytes.len().saturating_sub(1)] {
            assert!(Keybag::parse(&bytes[..length]).is_err(), "length {length}");
        }
        Ok(())
    }

    #[test]
    fn test_parse_requires_salt() {
        let mut bytes = entry(*b"VERS", &5_u32.to_be_bytes());
        bytes.extend(entry(*b"ITER", &1_u32.to_be_bytes()));

        assert!(Keybag::parse(&bytes).is_err());
    }
}
