//! Recognition of the control sequences a terminal replies to.

use std::iter;

const ENQ: u8 = 0x05;
const ESC: u8 = 0x1b;

/// Append `bytes`, which lie outside any control sequence, without the ENQ query.
pub(super) fn mirror_text_without_queries(bytes: &[u8], mirror: &mut Vec<u8>) {
    mirror.extend(bytes.iter().copied().filter(|byte| return *byte != ENQ));
}

/// Append a control sequence without the queries in it.
pub(super) fn mirror_sequence_without_queries(sequence: &[u8], mirror: &mut Vec<u8>) {
    let mut dropped = false;
    for segment in segments(sequence) {
        if !segment.starts_with(b"\x1b\\") {
            dropped = is_query(segment);
        }

        if !dropped {
            mirror_text_without_queries(segment, mirror);
        }
    }
}

/// Whether a control sequence asks the terminal for something.
pub(super) fn contains_query(sequence: &[u8]) -> bool {
    return segments(sequence).any(is_query);
}

/// Whether a terminal replies to a control sequence.
pub(super) fn expects_reply(sequence: &[u8]) -> bool {
    return segments(sequence)
        .any(|segment| return is_query(segment) || is_acknowledged_graphics(segment));
}

// A terminal restarts its parser at every ESC, so each one begins a sequence of its own,
// except that `ESC \` terminates the string before it.
fn segments(sequence: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = sequence;

    return iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }

        let end = rest
            .iter()
            .skip(1)
            .position(|byte| return *byte == ESC)
            .map_or(rest.len(), |index| return index.saturating_add(1));
        let (segment, remaining) = rest.split_at(end);
        rest = remaining;
        return Some(segment);
    });
}

// Kitty graphics commands naming an image are acknowledged unless `q=2` silences them.
fn is_acknowledged_graphics(segment: &[u8]) -> bool {
    let Some(graphics) = segment.strip_prefix(b"\x1b_G") else {
        return false;
    };
    let control = graphics
        .split(|byte| return *byte == b';')
        .next()
        .unwrap_or_default();
    let mut keys = control.split(|byte| return *byte == b',');

    return keys
        .clone()
        .any(|key| return key.starts_with(b"i=") || key.starts_with(b"I="))
        && !keys.any(|key| return key == b"q=2");
}

fn is_query(segment: &[u8]) -> bool {
    return match segment {
        [ESC, b'Z', ..] => true,
        [ESC, b'[', body @ ..] => is_csi_query(body),
        [ESC, b']', body @ ..] => is_osc_query(body.strip_suffix(b"\x07").unwrap_or(body)),
        [ESC, b'P', body @ ..] => is_dcs_query(body),
        [ESC, b'_', body @ ..] => is_apc_query(body),
        _ => false,
    };
}

fn is_csi_query(body: &[u8]) -> bool {
    // C0 controls inside a CSI sequence are executed without ending it.
    let body: Vec<u8> = body
        .iter()
        .copied()
        .filter(|byte| return !matches!(byte, 0x00..=0x17 | 0x19 | 0x1c..=0x1f | 0x7f))
        .collect();

    let Some((&final_byte, body)) = body.split_last() else {
        return false;
    };
    let (prefix, body) = match body.split_first() {
        Some((&prefix @ b'<'..=b'?', rest)) => (Some(prefix), rest),
        _ => (None, body),
    };

    let parameters_end = body
        .iter()
        .position(|byte| return matches!(byte, 0x20..=0x2f))
        .unwrap_or(body.len());
    let (parameters, intermediates) = body.split_at(parameters_end);

    return match (prefix, intermediates, final_byte) {
        // DSR, DECRQM, device attributes, and XTVERSION.
        (None | Some(b'?'), b"", b'n')
        | (None | Some(b'?'), b"$", b'p')
        | (None | Some(b'>' | b'='), b"", b'c')
        | (Some(b'>'), b"", b'q')
        // Kitty keyboard flags, XTQMODKEYS, and XTSMGRAPHICS.
        | (Some(b'?'), b"", b'u' | b'm' | b'S')
        // DECRQPSR, DECRQTSR, DECRQCRA, DECRQLP, DECREQTPARM, DECRQUPSS, DECRQDE,
        // XTREPORTCOLORS, and XTREPORTSGR.
        | (None, b"$", b'w' | b'u')
        | (None, b"*", b'y')
        | (None, b"'", b'|')
        | (None, b"", b'x')
        | (None, b"&", b'u')
        | (None, b"\"", b'v')
        | (None, b"#", b'R' | b'|') => true,
        // Window operations that report rather than change the window.
        (None, b"", b't') => matches!(
            parameters.split(|byte| return *byte == b';').next(),
            Some(b"11" | b"13" | b"14" | b"15" | b"16" | b"18" | b"19" | b"20" | b"21")
        ),
        _ => false,
    };
}

fn is_osc_query(body: &[u8]) -> bool {
    let mut fields = body.split(|byte| return *byte == b';');
    let Some(command) = fields.next() else {
        return false;
    };
    let first = fields.clone().next().unwrap_or_default();
    let mut metadata = first.split(|byte| return *byte == b':');

    return match command {
        b"4" | b"5" | b"10" | b"11" | b"12" | b"13" | b"14" | b"15" | b"16" | b"17" | b"18"
        | b"19" => fields.any(|field| return field == b"?"),
        b"21" => fields.any(|field| return field.ends_with(b"=?")),
        b"22" | b"50" | b"702" | b"7501" => first.starts_with(b"?"),
        b"52" => fields.nth(1) == Some(b"?"),
        b"99" => metadata.any(|field| return field == b"p=?"),
        b"5522" => metadata.any(|field| return field == b"type=read"),
        b"1337" => {
            first == b"Capabilities"
                || first == b"ReportCellSize"
                || first.starts_with(b"ReportVariable=")
        }
        _ => false,
    };
}

// XTGETTCAP, XTGETXRES, and DECRQSS.
fn is_dcs_query(body: &[u8]) -> bool {
    let start = body
        .iter()
        .position(|byte| return !matches!(byte, b'0'..=b'9' | b';'))
        .unwrap_or(body.len());
    let command = body.get(start..).unwrap_or_default();

    return command.starts_with(b"+q") || command.starts_with(b"+Q") || command.starts_with(b"$q");
}

// Kitty graphics queries and Glyph Protocol support and coverage queries.
fn is_apc_query(body: &[u8]) -> bool {
    if let Some(graphics) = body.strip_prefix(b"G") {
        let control = graphics.split(|byte| return *byte == b';').next();
        return control
            .unwrap_or_default()
            .split(|byte| return *byte == b',')
            .any(|key| return key == b"a=q");
    }

    let mut fields = body.split(|byte| return *byte == b';');

    return fields.next() == Some(b"25a1") && matches!(fields.next(), Some(b"s" | b"q"));
}
