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

/// The most iterations that `ITER`, the last derivation step, may ask for
///
/// iOS writes 10,000. A crafted keybag could ask for billions, so that
/// deriving the key takes hours (#157). The limit leaves a hundred times as
/// much room, and SHA-1 iterations are fast.
const MAX_ITERATIONS: u32 = 1_000_000;

/// The most iterations that `DPIC`, the first derivation step, may ask for
///
/// iOS writes 10,000,000, which takes a few seconds. The limit leaves ten
/// times as much room, so a crafted keybag makes unlocking take at most
/// about ten times as long as usual (#157).
const MAX_FIRST_ITERATIONS: u32 = 100_000_000;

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
    /// Returns an error if the data is truncated, lacks the salt or the
    /// iteration count, or asks for more iterations than iOS would by far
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
                (b"ITER", None) => {
                    iterations = Some(read_count(*tag, value, MAX_ITERATIONS)?);
                }
                (b"DPSL", None) => first_salt = Some(value.to_vec()),
                (b"DPIC", None) => {
                    first_iterations = Some(read_count(*tag, value, MAX_FIRST_ITERATIONS)?);
                }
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

/// Reads an iteration count, which is neither zero nor more than `max`
fn read_count(tag: [u8; 4], value: &[u8], max: u32) -> Result<NonZeroU32> {
    let count = read_u32(tag, value)?;
    if count > max {
        bail!(
            "The keybag's {} entry asks for {count} iterations, more than the {max} allowed: \
             deriving the key would take too long",
            String::from_utf8_lossy(&tag)
        );
    }
    NonZeroU32::new(count).with_context(|| {
        format!(
            "The keybag's {} entry is zero",
            String::from_utf8_lossy(&tag)
        )
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::cipher::tests::hex;
    use super::*;

    pub const PASSWORD: &str = "correct horse";

    /// `text` as a password
    pub fn secret(text: &str) -> SecretString {
        SecretString::from(text)
    }

    /// Wraps `key` with `key_encryption_key` (RFC 3394), with the crate that
    /// `unwrap` uses; `test_unwrap_fixed_key` checks that crate (#195)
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
    ///
    /// It mirrors `Keybag::unlock`, so `test_unlock_fixed_keybag` checks
    /// both steps against fixed values (#195).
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

    /// The key-encryption key of RFC 3394, 4.6, which wraps 256 bits of key
    /// data with a 256-bit key
    const RFC_3394_KEK: &str = "000102030405060708090a0b0c0d0e0f 101112131415161718191a1b1c1d1e1f";

    /// The key data of RFC 3394, 4.6
    const RFC_3394_KEY_DATA: &str =
        "00112233445566778899aabbccddeeff 000102030405060708090a0b0c0d0e0f";

    /// The key data of RFC 3394, 4.6, wrapped with its key-encryption key
    const RFC_3394_WRAPPED: &str = "28c9f404c4b810f4 cbccb35cfb87f826 3f5786e2d80ed326 \
                                    cbc7f0e71a99f43b fb988b9b7a02dd21";

    /// `unwrap` gives the key data of a published vector (#195)
    ///
    /// The other tests wrap their keys with the same crate that `unwrap`
    /// uses.
    #[test]
    fn test_unwrap_fixed_key() -> Result<()> {
        let kek: [u8; KEY_LEN] = hex(RFC_3394_KEK)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("The key is not 32 bytes long"))?;

        let key = unwrap(&SecretBox::new(Box::new(kek)), &hex(RFC_3394_WRAPPED)?)?;

        assert_eq!(key.expose_secret().to_vec(), hex(RFC_3394_KEY_DATA)?);
        Ok(())
    }

    /// A keybag as fixed bytes, laid out like a real one, with two class
    /// keys, both `RFC_3394_KEK` wrapped with the key derived from the
    /// password: that of protection class 3, marked as wrapped with it
    /// (`WRAP` 2), and that of class 1, marked as wrapped with the device's
    /// key only (`WRAP` 1), which a password cannot unlock
    ///
    /// Its password is `PASSWORD`. The salts are 20 bytes, as iOS writes
    /// them, and the iteration counts are small to keep the test fast. The
    /// key derived from the password, and the class key wrapped with it,
    /// come from Apple's `CommonCrypto`: `CCKeyDerivationPBKDF` with SHA-256
    /// over `DPSL` and `DPIC`, then with SHA-1 over `SALT` and `ITER`, then
    /// `CCSymmetricKeyWrap`. Python's `hashlib.pbkdf2_hmac` gives the same
    /// derived keys.
    ///
    /// Without `first_step`, the keybag is one from before iOS 10.2, which
    /// has only the SHA-1 step.
    fn fixed_keybag(first_step: bool) -> Result<Vec<u8>> {
        let wrapped_class_key = if first_step {
            "454f6964e2faae6c2075d773025d4142bc031054db54ac0d3fc3ce64d59f63c2551c05841db9b4b6"
        } else {
            "d35c47b13101c142baab49a5cd70aadccddf35835899c5d5918512633eaa67f0f0ce42acc1ff7ffa"
        };
        let mut bytes = [
            b"VERS\0\0\0\x04\0\0\0\x05".as_slice(),
            b"TYPE\0\0\0\x04\0\0\0\x01",
            b"UUID\0\0\0\x10keybag uuid 16 b",
            b"WRAP\0\0\0\x04\0\0\0\0",
            b"SALT\0\0\0\x14idig last-step salt!",
            b"ITER\0\0\0\x04\0\0\0\x03",
        ]
        .concat();
        if first_step {
            bytes.extend_from_slice(b"DPWT\0\0\0\x04\0\0\0\x01");
            bytes.extend_from_slice(b"DPIC\0\0\0\x04\0\0\0\x05");
            bytes.extend_from_slice(b"DPSL\0\0\0\x14idig first-step salt");
        }
        bytes.extend_from_slice(b"UUID\0\0\0\x10class3 uuid 16 b");
        bytes.extend_from_slice(b"CLAS\0\0\0\x04\0\0\0\x03");
        bytes.extend_from_slice(b"WRAP\0\0\0\x04\0\0\0\x02");
        bytes.extend_from_slice(b"KTYP\0\0\0\x04\0\0\0\0");
        bytes.extend_from_slice(b"WPKY\0\0\0\x28");
        bytes.extend(hex(wrapped_class_key)?);
        bytes.extend_from_slice(b"UUID\0\0\0\x10class1 uuid 16 b");
        bytes.extend_from_slice(b"CLAS\0\0\0\x04\0\0\0\x01");
        bytes.extend_from_slice(b"WRAP\0\0\0\x04\0\0\0\x01");
        bytes.extend_from_slice(b"KTYP\0\0\0\x04\0\0\0\0");
        bytes.extend_from_slice(b"WPKY\0\0\0\x28");
        bytes.extend(hex(wrapped_class_key)?);
        Ok(bytes)
    }

    /// Unlocking a fixed keybag gives the class key marked as wrapped with
    /// the password, and not the one marked as wrapped with the device's key
    /// only, though both are wrapped the same, and a fixed class-prefixed
    /// key unwraps with it (#195)
    ///
    /// The other tests build their keybags with `entry` and `password_key`,
    /// which mirror the parser and `unlock`.
    #[test]
    fn test_unlock_fixed_keybag() -> Result<()> {
        // As in `ManifestKey` and each file's `EncryptionKey`: protection
        // class 3 as a little-endian number, then the wrapped key
        let class_prefixed = hex(&format!("03000000 {RFC_3394_WRAPPED}"))?;
        let device_only = hex(&format!("01000000 {RFC_3394_WRAPPED}"))?;

        for first_step in [true, false] {
            let keybag = Keybag::parse(&fixed_keybag(first_step)?)?;

            let unlocked = keybag.unlock(&secret(PASSWORD))?;

            assert_eq!(
                unlocked
                    .unwrap_class_prefixed_key(&class_prefixed)?
                    .expose_secret()
                    .to_vec(),
                hex(RFC_3394_KEY_DATA)?,
                "first step: {first_step}"
            );
            assert!(
                unlocked
                    .unwrap_class_prefixed_key(&device_only)
                    .is_err_and(
                        |error| error.to_string() == "The backup has no key for protection class 1"
                    ),
                "first step: {first_step}"
            );
        }
        Ok(())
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

    /// Iteration counts far above what iOS writes are refused before any
    /// key is derived, and the largest allowed ones are read (#157)
    #[test]
    fn test_parse_limits_iteration_counts() -> Result<()> {
        let with_counts = |iterations: u32, first: u32| {
            let mut bytes = entry(*b"VERS", &5_u32.to_be_bytes());
            bytes.extend(entry(*b"SALT", b"salt"));
            bytes.extend(entry(*b"ITER", &iterations.to_be_bytes()));
            bytes.extend(entry(*b"DPSL", b"first salt"));
            bytes.extend(entry(*b"DPIC", &first.to_be_bytes()));
            Keybag::parse(&bytes).map_err(|error| format!("{error:#}"))
        };

        let largest =
            with_counts(MAX_ITERATIONS, MAX_FIRST_ITERATIONS).map_err(anyhow::Error::msg)?;
        let too_many = with_counts(MAX_ITERATIONS.saturating_add(1), 10_000_000);
        let too_many_first = with_counts(10_000, MAX_FIRST_ITERATIONS.saturating_add(1));
        let most = with_counts(u32::MAX, u32::MAX);

        assert_eq!(largest.iterations.get(), MAX_ITERATIONS);
        assert_eq!(
            largest.first_step.map(|(_, first)| first.get()),
            Some(MAX_FIRST_ITERATIONS)
        );
        assert_eq!(
            too_many.err().as_deref(),
            Some(
                "The keybag's ITER entry asks for 1000001 iterations, more than the 1000000 \
                 allowed: deriving the key would take too long"
            )
        );
        assert_eq!(
            too_many_first.err().as_deref(),
            Some(
                "The keybag's DPIC entry asks for 100000001 iterations, more than the \
                 100000000 allowed: deriving the key would take too long"
            )
        );
        assert!(most.is_err());
        Ok(())
    }

    #[test]
    fn test_parse_requires_salt() {
        let mut bytes = entry(*b"VERS", &5_u32.to_be_bytes());
        bytes.extend(entry(*b"ITER", &1_u32.to_be_bytes()));

        assert!(Keybag::parse(&bytes).is_err());
    }
}
