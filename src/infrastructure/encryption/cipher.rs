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
    use ring::digest::{SHA256, digest};
    use secrecy::SecretBox;
    use std::iter;

    /// Encrypts `plaintext` the way a backup does, with PKCS #7 padding
    ///
    /// Its block loop mirrors `decrypt`'s, so the tests that decrypt what it
    /// makes cannot find a mistake made in both. The tests with fixed values
    /// can (#195).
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

    /// Decodes hexadecimal digits, ignoring whitespace
    pub fn hex(text: &str) -> Result<Vec<u8>> {
        let digits: Vec<u8> = text
            .bytes()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        let (pairs, rest) = digits.as_chunks::<2>();
        if !rest.is_empty() {
            bail!("An odd number of hexadecimal digits");
        }
        pairs
            .iter()
            .map(|pair| Ok(u8::from_str_radix(str::from_utf8(pair)?, 16)?))
            .collect()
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

    /// The key of the CBC-AES256 vectors in NIST SP 800-38A, F.2.5 and F.2.6
    const NIST_KEY: &str = "603deb1015ca71be2b73aef0857d7781 1f352c073b6108d72d9810a30914dff4";

    /// The ciphertext of those vectors, four blocks
    const NIST_CIPHERTEXT: &str = "f58c4c04d6e5f1ba779eabfb5f7bfbd6 9cfc4e967edb808d679f777bc6702c7d \
                                   39f23369a9d9bacfa530e26304231461 b2eb05e2c39be9fcda6c19078c6a9d1b";

    /// The plaintext of those vectors, as decrypting with a zero IV gives it
    ///
    /// The vectors use the IV `000102…0f`, and a backup a zero IV. So the
    /// first block is the vectors' plaintext combined with their IV by XOR, and
    /// the others are as given. From `openssl enc -d -aes-256-cbc -nopad`
    /// with `-iv 0`.
    const NIST_PLAINTEXT_WITH_ZERO_IV: &str = "6bc0bce12a459991e134741a7f9e1925 \
                                               ae2d8a571e03ac9c9eb76fac45af8e51 \
                                               30c81c46a35ce411e5fbc1191a0a52ef \
                                               f69f2445df4f9b17ad2b417be66c3710";

    fn nist_key() -> Result<[u8; 32]> {
        hex(NIST_KEY)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("The key is not 32 bytes long"))
    }

    /// Decrypting gives the plaintext of a published vector (#195)
    ///
    /// The other tests decrypt what `encrypt` made, with the same block loop
    /// as `decrypt`, so a mistake made in both would pass them.
    #[test]
    fn test_decrypts_fixed_ciphertext() -> Result<()> {
        let ciphertext = hex(NIST_CIPHERTEXT)?;
        let plaintext = hex(NIST_PLAINTEXT_WITH_ZERO_IV)?;

        // One block, all four, and all four cut to 49 bytes, as a file's size
        // can drop up to a block; only the length decides what is dropped
        for (ciphertext_len, plaintext_len) in [(16, 16), (64, 64), (64, 49)] {
            let decrypted = decrypt_all(
                &nist_key()?,
                &ciphertext[..ciphertext_len],
                u64::try_from(plaintext_len)?,
            )?;

            assert_eq!(
                decrypted,
                plaintext[..plaintext_len],
                "{ciphertext_len} bytes kept to {plaintext_len}"
            );
        }
        Ok(())
    }

    /// The length of the input of `test_decrypts_fixed_data_across_reads`
    const LONG_LEN: usize = 2_097_200;

    /// The SHA-256 of what `test_decrypts_fixed_data_across_reads` decrypts
    ///
    /// From OpenSSL:
    ///
    /// ```sh
    /// python3 -c 'import sys; sys.stdout.buffer.write(bytes(i % 251 for i in range(2097200)))' |
    ///   openssl enc -d -aes-256-cbc -nopad -iv 0 \
    ///     -K 603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4 |
    ///   head -c 2097195 | shasum -a 256
    /// ```
    const LONG_SHA256: &str = "872828596e828204c3f6785c1b432711745da10bf1bdd5b446dbdf7bce03464c";

    /// Decrypting data longer than one read gives what OpenSSL gives, so the
    /// CBC state carries across reads (#195)
    ///
    /// Any whole blocks decrypt to something, so the input is a fixed
    /// pattern rather than a ciphertext.
    #[test]
    fn test_decrypts_fixed_data_across_reads() -> Result<()> {
        assert!(
            LONG_LEN > CHUNK_LEN.saturating_mul(2),
            "two reads and a part"
        );
        let ciphertext: Vec<u8> = (0..=250_u8).cycle().take(LONG_LEN).collect();

        let decrypted = decrypt_all(
            &nist_key()?,
            &ciphertext,
            u64::try_from(LONG_LEN.saturating_sub(5))?,
        )?;

        assert_eq!(digest(&SHA256, &decrypted).as_ref(), hex(LONG_SHA256)?);
        Ok(())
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
