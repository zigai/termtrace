//! Finds written text that Ghostty may attach to the previous cell as a zero-width codepoint.
//!
//! Ghostty gives every codepoint up to U+00FF a cell of its own. Above that, ranges known to
//! hold only spacing characters pass; any other codepoint, and malformed UTF-8, may be zero
//! width. A false match only costs one full render-state read.

use std::{cmp::Ordering, str};

// Sorted, disjoint, inclusive ranges in which Ghostty gives every codepoint a width.
const SPACING: [(u32, u32); 22] = [
    (0x0100, 0x02FF),
    (0x0370, 0x0482),
    (0x048A, 0x052F),
    (0x1E00, 0x1FFF),
    (0x2010, 0x2027),
    (0x2030, 0x205E),
    (0x2070, 0x20CF),
    (0x2100, 0x2BFF),
    (0x3000, 0x3029),
    (0x3030, 0x3096),
    (0x309B, 0x30FF),
    (0x3400, 0x4DBF),
    (0x4E00, 0x9FFF),
    (0xAC00, 0xD7A3),
    (0xE000, 0xF8FF),
    (0xFF01, 0xFF9D),
    (0x1F300, 0x1F3FA),
    (0x1F400, 0x1F64F),
    (0x1F680, 0x1F6FF),
    (0x1F900, 0x1F9FF),
    (0x20000, 0x2A6DF),
    (0x2A700, 0x2EBEF),
];

pub(super) fn may_attach(bytes: &[u8]) -> bool {
    // Leading continuation bytes finish a character that an earlier write began.
    if bytes
        .first()
        .is_some_and(|&byte| return byte & 0xC0 == 0x80)
    {
        return true;
    }

    match str::from_utf8(bytes) {
        Ok(text) => return text.chars().any(may_be_zero_width),
        Err(error) => {
            // A character cut off at the end is written by a later write, which checks it.
            let valid = bytes.get(..error.valid_up_to()).unwrap_or_default();

            return error.error_len().is_some()
                || str::from_utf8(valid)
                    .is_ok_and(|text| return text.chars().any(may_be_zero_width));
        }
    }
}

fn may_be_zero_width(character: char) -> bool {
    let code = u32::from(character);
    if code <= 0xFF {
        return false;
    }
    return SPACING
        .binary_search_by(|&(start, end)| {
            if end < code {
                return Ordering::Less;
            }

            if start > code {
                return Ordering::Greater;
            }
            return Ordering::Equal;
        })
        .is_err();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ghostty_vt::{sys, terminal::GhosttyVt};
    use std::ffi::c_void;

    fn cursor_column(terminal: &GhosttyVt) -> u16 {
        let mut column = 0_u16;
        let result = unsafe {
            sys::ghostty_terminal_get(
                terminal.terminal,
                sys::GhosttyTerminalData_GHOSTTY_TERMINAL_DATA_CURSOR_X,
                (&raw mut column).cast::<c_void>(),
            )
        };
        assert_eq!(result, sys::GhosttyResult_GHOSTTY_SUCCESS);

        return column;
    }

    #[test]
    fn ghostty_gives_every_codepoint_in_a_spacing_range_its_own_cell() {
        let mut terminal = GhosttyVt::new(8, 1, 0).expect("create terminal");
        let mut buffer = [0_u8; 4];
        for code in SPACING
            .iter()
            .flat_map(|&(start, end)| return start..=end)
            .chain(0x20..=0xFF)
        {
            let Some(character) = char::from_u32(code) else {
                continue;
            };
            if character.is_control() {
                continue;
            }

            terminal.write(b"\ra");
            terminal.write(character.encode_utf8(&mut buffer).as_bytes());
            assert!(
                cursor_column(&terminal) > 1,
                "Ghostty attached U+{code:04X} to the previous cell"
            );
        }
    }

    #[test]
    fn combining_joining_and_selector_codepoints_may_attach() {
        for text in [
            "e\u{301}",
            "\u{1f468}\u{200d}",
            "\u{2764}\u{fe0f}",
            "\u{1f44d}\u{1f3fb}",
        ] {
            assert!(may_attach(text.as_bytes()), "{text:?}");
        }

        assert!(!may_attach("╭─│ é 界 ⠋ \u{e0b0}".as_bytes()));
    }

    #[test]
    fn split_and_malformed_utf8_counts_only_where_ghostty_prints_it() {
        let accent = "\u{301}".as_bytes();
        assert!(!may_attach(&[b'e', accent[0]]));
        assert!(may_attach(&accent[1..]));
        assert!(may_attach(b"a\xffb"));
    }
}
