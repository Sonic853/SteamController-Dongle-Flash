use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::path::Path;

pub const IMAGE_SHA256: &str = "93112caa267e5d79cd8bc26acfd6cda5a1a6b5a682ab7594b262dde510edba21";
pub const IMAGE_SIZE: usize = 19118;
pub const WRITE_SIZE: usize = 0x4c00;
pub const FLASH_SIZE: usize = 0x8000;
pub const BLOCK: usize = 64;
pub const PAGE: usize = 512;

pub fn sha256(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

/// Only this module can construct a production image; no force/override option.
pub struct ValidatedImage {
    padded: Vec<u8>,
}

impl ValidatedImage {
    pub fn load(path: &Path) -> Result<Self> {
        ensure!(
            std::fs::metadata(path)?.len() == IMAGE_SIZE as u64,
            "Expected 19118-byte d0ggle.bin"
        );
        Self::from_bytes(std::fs::read(path).context("Read firmware")?)
    }

    pub fn from_bytes(mut data: Vec<u8>) -> Result<Self> {
        ensure!(
            data.len() == IMAGE_SIZE && sha256(&data) == IMAGE_SHA256,
            "Not the analyzed d0ggle.bin; expected SHA-256 {IMAGE_SHA256}. No override."
        );
        ensure!(
            data[..3] == [2, 0, 0x6e] && data[0x200..0x203] == [2, 0x78, 0],
            "Unexpected vectors"
        );
        data.resize(WRITE_SIZE, 0xff);
        Ok(Self { padded: data })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.padded
    }

    #[cfg(test)]
    pub fn fixture() -> Self {
        let mut data: Vec<_> = (0..IMAGE_SIZE)
            .map(|n| (n * 13 + n / 64 + 17) as u8)
            .collect();
        data[..3].copy_from_slice(&[2, 0, 0x6e]);
        data[0x200..0x203].copy_from_slice(&[2, 0x78, 0]);
        data.resize(WRITE_SIZE, 0xff);
        Self { padded: data }
    }
}

pub fn validate_range(start: usize, length: usize) -> Result<()> {
    ensure!(
        length > 0
            && start.is_multiple_of(BLOCK)
            && length.is_multiple_of(BLOCK)
            && start
                .checked_add(length)
                .is_some_and(|end| end <= FLASH_SIZE),
        "Range must be nonempty, 64-byte aligned and within 0x0000..0x7fff"
    );
    Ok(())
}

pub fn suspicious(data: &[u8]) -> Vec<&'static str> {
    let mut flags = Vec::new();
    if data.iter().all(|&b| b == 0) {
        flags.push("all_zero");
    }
    if data.iter().all(|&b| b == 0xff) {
        flags.push("all_ff");
    }
    if data.len() > BLOCK
        && data
            .as_chunks::<BLOCK>()
            .0
            .iter()
            .all(|b| b.as_slice() == &data[..BLOCK])
    {
        flags.push("every_64_byte_block_identical");
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_wrong_image() {
        assert!(ValidatedImage::from_bytes(vec![]).is_err());
        assert!(ValidatedImage::from_bytes(vec![0; IMAGE_SIZE]).is_err());
        assert!(ValidatedImage::from_bytes(
            ValidatedImage::fixture().bytes()[..IMAGE_SIZE].to_vec()
        )
        .is_err());
    }
    #[test]
    fn range_boundaries() {
        for (s, l) in [
            (0, 0),
            (1, 64),
            (0, 65),
            (0x7fc0, 128),
            (usize::MAX - 63, 128),
        ] {
            assert!(validate_range(s, l).is_err());
        }
        assert!(validate_range(0, FLASH_SIZE).is_ok());
        assert!(validate_range(0x7800, 0x800).is_ok());
    }
    #[test]
    fn uniform_detection() {
        assert!(suspicious(&[0xff; 128]).contains(&"all_ff"));
        assert!(suspicious(&[0; 128]).contains(&"all_zero"));
        assert!(suspicious(ValidatedImage::fixture().bytes()).is_empty());
    }
    #[test]
    fn hash_known_vector() {
        assert_eq!(
            sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
