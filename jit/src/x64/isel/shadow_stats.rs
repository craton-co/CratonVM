// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::{note_name, rule_name, ShadowStats, NOTE_COUNT, RULE_COUNT};

impl ShadowStats {
    /// Fraction of scheduled data nodes a real rule covered, as a percentage.
    pub fn coverage_pct(&self) -> f64 {
        if self.nodes == 0 {
            return 0.0;
        }
        100.0 * self.covered_nodes as f64 / self.nodes as f64
    }

    /// Fold `other` into `self`.
    pub fn add(&mut self, other: &ShadowStats) {
        self.blocks += other.blocks;
        self.nodes += other.nodes;
        self.tiles += other.tiles;
        self.matched_tiles += other.matched_tiles;
        self.covered_nodes += other.covered_nodes;
        self.coverage_failures += other.coverage_failures;
        for i in 0..RULE_COUNT {
            self.rules[i] += other.rules[i];
        }
        for i in 0..NOTE_COUNT {
            self.notes[i] += other.notes[i];
        }
    }

    /// One line, in the shape the aggregation script reads.
    pub fn summary_line(&self) -> String {
        let mut s = format!(
            "blocks={} nodes={} tiles={} matched={} covered={} ({:.1}%) covfail={}",
            self.blocks,
            self.nodes,
            self.tiles,
            self.matched_tiles,
            self.covered_nodes,
            self.coverage_pct(),
            self.coverage_failures,
        );
        for i in 0..RULE_COUNT {
            if self.rules[i] != 0 {
                s.push_str(&format!(" {}={}", rule_name(i), self.rules[i]));
            }
        }
        for i in 0..NOTE_COUNT {
            if self.notes[i] != 0 {
                s.push_str(&format!(" note:{}={}", note_name(i), self.notes[i]));
            }
        }
        s
    }
}
