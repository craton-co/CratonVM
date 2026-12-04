// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! The `.craton.header` section: identifies an image and the policy it was
//! built under. Little-endian, fixed size, no padding.

use cratonvm_types::compat::CompatibilityMode;

pub const HEADER_SECTION: &str = ".craton.header";
pub const IMAGE_MAGIC: [u8; 8] = *b"CVMNIMG\0";
/// Bump on any layout change; the substrate refuses other versions.
pub const IMAGE_FORMAT_VERSION: u32 = 1;
pub const HEADER_LEN: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageHeader {
    /// The policy the closed world was built under (`--real-jdk` images
    /// contain no compatibility stubs).
    pub compatibility_mode: CompatibilityMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderError {
    TooShort(usize),
    BadMagic,
    UnsupportedVersion(u32),
    UnknownMode(u32),
}

impl std::fmt::Display for HeaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HeaderError::TooShort(n) => write!(f, "image header is {n} bytes, need {HEADER_LEN}"),
            HeaderError::BadMagic => f.write_str("not a CratonVM native image (bad magic)"),
            HeaderError::UnsupportedVersion(v) => {
                write!(
                    f,
                    "image format {v}, this runtime reads {IMAGE_FORMAT_VERSION}"
                )
            }
            HeaderError::UnknownMode(m) => write!(f, "unknown compatibility mode {m}"),
        }
    }
}

impl std::error::Error for HeaderError {}

impl ImageHeader {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mode: u32 = match self.compatibility_mode {
            CompatibilityMode::Compatible => 0,
            CompatibilityMode::JdkOnly => 1,
        };
        let mut out = [0u8; HEADER_LEN];
        out[..8].copy_from_slice(&IMAGE_MAGIC);
        out[8..12].copy_from_slice(&IMAGE_FORMAT_VERSION.to_le_bytes());
        out[12..16].copy_from_slice(&mode.to_le_bytes());
        out
    }

    /// Parse untrusted section bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, HeaderError> {
        let b: &[u8; HEADER_LEN] = bytes
            .get(..HEADER_LEN)
            .and_then(|s| s.try_into().ok())
            .ok_or(HeaderError::TooShort(bytes.len()))?;
        if b[..8] != IMAGE_MAGIC {
            return Err(HeaderError::BadMagic);
        }
        let word = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let version = word(8);
        if version != IMAGE_FORMAT_VERSION {
            return Err(HeaderError::UnsupportedVersion(version));
        }
        let compatibility_mode = match word(12) {
            0 => CompatibilityMode::Compatible,
            1 => CompatibilityMode::JdkOnly,
            m => return Err(HeaderError::UnknownMode(m)),
        };
        Ok(ImageHeader { compatibility_mode })
    }
}

#[cfg(test)]
mod tests;
