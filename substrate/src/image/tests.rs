// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn header_round_trips_and_rejects_foreign_bytes() {
    for mode in [CompatibilityMode::Compatible, CompatibilityMode::JdkOnly] {
        let h = ImageHeader {
            compatibility_mode: mode,
        };
        assert_eq!(ImageHeader::decode(&h.encode()), Ok(h));
    }
    let good = ImageHeader {
        compatibility_mode: CompatibilityMode::JdkOnly,
    }
    .encode();
    assert_eq!(
        ImageHeader::decode(&good[..15]),
        Err(HeaderError::TooShort(15))
    );
    let mut bad = good;
    bad[0] = b'X';
    assert_eq!(ImageHeader::decode(&bad), Err(HeaderError::BadMagic));
    let mut bad = good;
    bad[8] = 2;
    assert_eq!(
        ImageHeader::decode(&bad),
        Err(HeaderError::UnsupportedVersion(2))
    );
    let mut bad = good;
    bad[12] = 9;
    assert_eq!(ImageHeader::decode(&bad), Err(HeaderError::UnknownMode(9)));
}
