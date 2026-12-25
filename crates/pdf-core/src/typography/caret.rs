use unicode_segmentation::UnicodeSegmentation;

use super::paragraph::ParagraphLayout;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaretAffinity {
    Leading,
    Trailing,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaretStop {
    pub byte_index: usize,
    pub line_index: usize,
    pub x_pt: f64,
    pub top_y_pt: f64,
    pub bottom_y_pt: f64,
}

pub struct CaretNavigator;

impl CaretNavigator {
    pub fn next_grapheme_offset(text: &str, byte_offset: usize) -> usize {
        let clamped = byte_offset.min(text.len());
        for (idx, g) in text.grapheme_indices(true) {
            let end = idx + g.len();
            if idx >= clamped {
                return end;
            }
            if idx < clamped && end > clamped {
                return end;
            }
        }
        text.len()
    }

    pub fn prev_grapheme_offset(text: &str, byte_offset: usize) -> usize {
        let clamped = byte_offset.min(text.len());
        let mut prev = 0usize;
        for (idx, _) in text.grapheme_indices(true) {
            if idx >= clamped {
                return prev;
            }
            prev = idx;
        }
        prev
    }

    pub fn snap_to_grapheme_boundary(text: &str, byte_offset: usize) -> usize {
        let clamped = byte_offset.min(text.len());
        let mut last = 0usize;
        for (idx, g) in text.grapheme_indices(true) {
            if clamped == idx {
                return idx;
            }
            let end = idx + g.len();
            if clamped < end {
                return if clamped - idx <= end - clamped {
                    idx
                } else {
                    end
                };
            }
            last = end;
        }
        last
    }

    pub fn caret_for_byte(layout: &ParagraphLayout, byte_offset: usize) -> CaretStop {
        Self::caret_for_byte_with_affinity(layout, byte_offset, CaretAffinity::Trailing)
    }

    pub fn caret_for_byte_with_affinity(
        layout: &ParagraphLayout,
        byte_offset: usize,
        affinity: CaretAffinity,
    ) -> CaretStop {
        let target = Self::snap_to_grapheme_boundary(&layout.plain_text, byte_offset);
        let exact = match affinity {
            CaretAffinity::Leading => layout.carets.iter().find(|c| c.byte_index == target),
            CaretAffinity::Trailing => layout.carets.iter().rfind(|c| c.byte_index == target),
        };
        if let Some(hit) = exact {
            return *hit;
        }
        layout
            .carets
            .iter()
            .min_by_key(|c| c.byte_index.abs_diff(target))
            .copied()
            .unwrap_or(CaretStop {
                byte_index: 0,
                line_index: 0,
                x_pt: 0.0,
                top_y_pt: 0.0,
                bottom_y_pt: 14.0,
            })
    }

    pub fn hit_test_local(layout: &ParagraphLayout, local_x_pt: f64, local_y_pt: f64) -> usize {
        Self::hit_test_local_with_affinity(layout, local_x_pt, local_y_pt).0
    }

    pub fn hit_test_local_with_affinity(
        layout: &ParagraphLayout,
        local_x_pt: f64,
        local_y_pt: f64,
    ) -> (usize, CaretAffinity) {
        if layout.lines.is_empty() {
            return (0, CaretAffinity::Trailing);
        }
        // 1. Pick closest line vertically
        let line_idx = layout
            .lines
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                let da = if local_y_pt < a.top_y_pt {
                    a.top_y_pt - local_y_pt
                } else if local_y_pt > a.bottom_y_pt {
                    local_y_pt - a.bottom_y_pt
                } else {
                    0.0
                };
                let db = if local_y_pt < b.top_y_pt {
                    b.top_y_pt - local_y_pt
                } else if local_y_pt > b.bottom_y_pt {
                    local_y_pt - b.bottom_y_pt
                } else {
                    0.0
                };
                da.total_cmp(&db)
            })
            .map(|(i, _)| i)
            .unwrap_or(0);

        // 2. Pick closest caret stop horizontally on that line and preserve soft-wrap boundary affinity!
        let byte_idx = layout
            .carets
            .iter()
            .filter(|c| c.line_index == line_idx)
            .min_by(|a, b| (a.x_pt - local_x_pt).abs().total_cmp(&(b.x_pt - local_x_pt).abs()))
            .map(|c| c.byte_index)
            .unwrap_or(layout.lines[line_idx].byte_range.start);
        let affinity = if byte_idx == layout.lines[line_idx].byte_range.end
            && line_idx + 1 < layout.lines.len()
        {
            CaretAffinity::Leading
        } else {
            CaretAffinity::Trailing
        };
        (byte_idx, affinity)
    }
}
