//! AES-256-CBC decryption of the files in an encrypted backup
//!
//! Manifest.db and each file are encrypted with AES-256 in CBC mode with a
//! zero IV. Files are padded to whole blocks; their metadata records the
//! length before padding.

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecryptMut as _, KeyIvInit as _};
use anyhow::{Context as _, Result, bail};
use secrecy::ExposeSecret as _;
use std::io::{Read, Write};

use super::keybag::Key;

/// AES block length in bytes
const BLOCK_LEN: usize = 16;

/// Bytes decrypted per read; a multiple of the block length
const CHUNK_LEN: usize = 1024 * 1024;

type Decryptor = cbc::Decryptor<aes::Aes256>;

/// Checks that `ciphertext_len` bytes can decrypt to `plaintext_len` bytes
///
/// The ciphertext must be whole blocks, and `plaintext_len` may be up to one
/// block shorter than it, which drops the padding.
///
/// # Errors
/// Returns an error if the lengths do not fit
#[inline]
pub fn check_lengths(ciphertext_len: u64, plaintext_len: u64) -> Result<()> {
    let block_len = u64::try_from(BLOCK_LEN)?;
    if !ciphertext_len.is_multiple_of(block_len) {
        bail!("The encrypted data is not a whole number of AES blocks ({ciphertext_len} bytes)");
    }
    if plaintext_len > ciphertext_len || ciphertext_len.saturating_sub(plaintext_len) > block_len {
        bail!(
            "The encrypted data ({ciphertext_len} bytes) does not match the expected size \
             ({plaintext_len} bytes)"
        );
    }
    Ok(())
}

/// Decrypts `ciphertext_len` bytes from `input` into `output`, keeping the
/// first `plaintext_len` bytes
///
/// # Errors
/// Returns an error if the lengths do not fit (see [`check_lengths`]), or
/// reading or writing fails
#[inline]
pub fn decrypt(
    input: &mut impl Read,
    output: &mut impl Write,
    key: &Key,
    ciphertext_len: u64,
    plaintext_len: u64,
) -> Result<()> {
    check_lengths(ciphertext_len, plaintext_len)?;

    let mut decryptor = Decryptor::new(
        GenericArray::from_slice(key.expose_secret()),
        &GenericArray::default(),
    );
    let mut buffer = vec![0; CHUNK_LEN];
    let mut remaining_input = ciphertext_len;
    let mut remaining_output = plaintext_len;
    while remaining_input > 0 {
        let chunk_len = usize::try_from(remaining_input.min(u64::try_from(CHUNK_LEN)?))?;
        let chunk = buffer
            .get_mut(..chunk_len)
            .context("The chunk is larger than the buffer")?;
        input
            .read_exact(chunk)
            .context("Failed to read the encrypted data")?;
        for block in chunk.as_chunks_mut::<BLOCK_LEN>().0 {
            decryptor.decrypt_block_mut(GenericArray::from_mut_slice(block));
        }
        let keep = usize::try_from(remaining_output.min(u64::try_from(chunk_len)?))?;
        output
            .write_all(
                chunk
                    .get(..keep)
                    .context("The chunk is shorter than expected")?,
            )
            .context("Failed to write the decrypted data")?;
        remaining_input = remaining_input.saturating_sub(u64::try_from(chunk_len)?);
        remaining_output = remaining_output.saturating_sub(u64::try_from(keep)?);
    }
    output.flush()?;
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut as _;
    use secrecy::SecretBox;
    use std::iter;

    /// Encrypts `plaintext` the way a backup does, with PKCS #7 padding
    pub fn encrypt(key: &[u8; 32], plaintext: &[u8]) -> Vec<u8> {
        let mut encryptor = cbc::Encryptor::<aes::Aes256>::new(
            GenericArray::from_slice(key),
            &GenericArray::default(),
        );
        let padding =
            BLOCK_LEN.saturating_sub(plaintext.len().checked_rem(BLOCK_LEN).unwrap_or_default());
        let mut data = plaintext.to_vec();
        data.extend(iter::repeat_n(u8::try_from(padding).unwrap_or(0), padding));
        for block in data.as_chunks_mut::<BLOCK_LEN>().0 {
            encryptor.encrypt_block_mut(GenericArray::from_mut_slice(block));
        }
        data
    }

    fn decrypt_all(key: &[u8; 32], ciphertext: &[u8], plaintext_len: u64) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        decrypt(
            &mut &ciphertext[..],
            &mut output,
            &SecretBox::new(Box::new(*key)),
            u64::try_from(ciphertext.len())?,
            plaintext_len,
        )?;
        Ok(output)
    }

    #[test]
    fn test_decrypts_and_drops_padding() -> Result<()> {
        for len in [0, 1, 15, 16, 17, 100] {
            let plaintext: Vec<u8> = (0..=250_u8).cycle().take(len).collect();
            let ciphertext = encrypt(&[7; 32], &plaintext);

            let decrypted = decrypt_all(&[7; 32], &ciphertext, u64::try_from(len)?)?;

            assert_eq!(decrypted, plaintext, "length {len}");
        }
        Ok(())
    }

    #[test]
    fn test_decrypts_across_chunks() -> Result<()> {
        let plaintext: Vec<u8> = (0..=250_u8)
            .cycle()
            .take(CHUNK_LEN.saturating_mul(2).saturating_add(5))
            .collect();
        let ciphertext = encrypt(&[7; 32], &plaintext);

        let decrypted = decrypt_all(&[7; 32], &ciphertext, u64::try_from(plaintext.len())?)?;

        assert!(decrypted == plaintext);
        Ok(())
    }

    #[test]
    fn test_rejects_mismatched_lengths() {
        let ciphertext = encrypt(&[7; 32], b"hello");

        // More plaintext than ciphertext, or more than one block of padding
        assert!(decrypt_all(&[7; 32], &ciphertext, 17).is_err());
        assert!(decrypt_all(&[7; 32], &encrypt(&[7; 32], &[0; 40]), 10).is_err());
        // Not whole blocks
        assert!(decrypt_all(&[7; 32], &ciphertext[..15], 5).is_err());
    }

    #[test]
    fn test_reports_short_input() {
        let ciphertext = encrypt(&[7; 32], b"hello");
        let mut output = Vec::new();

        let result = decrypt(
            &mut &ciphertext[..],
            &mut output,
            &SecretBox::new(Box::new([7; 32])),
            32,
            20,
        );

        assert!(result.is_err());
    }
}
