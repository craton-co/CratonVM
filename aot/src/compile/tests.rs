// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use Kind::{Int, Long, Ref};

#[test]
fn descriptors_map_to_machine_kinds() {
    assert_eq!(parse_descriptor("()V"), Ok((vec![], None)));
    assert_eq!(
        parse_descriptor("(IJLjava/lang/String;[[DZ)J"),
        Ok((vec![Int, Long, Ref, Ref, Int], Some(Long)))
    );
    assert_eq!(
        parse_descriptor("([Ljava/lang/String;)V"),
        Ok((vec![Ref], None))
    );
    // A float travels as its bits in an int slot, a double in a long one.
    assert_eq!(parse_descriptor("(FD)F"), Ok((vec![Int, Long], Some(Int))));
    assert!(parse_descriptor("(I").is_err());
    assert!(parse_descriptor("()Q").is_err());
}

#[test]
fn locals_sit_below_the_frame_pointer() {
    assert_eq!(local_disp(0), -8);
    assert_eq!(local_disp(3), -32);
}
