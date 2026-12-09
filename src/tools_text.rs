//! Shared line rendering for the text tools (`grep_search`, `text_inspect`).
//!
//! Both split on `\n`, strip one trailing `\r`, cap a displayed line at
//! [`MAX_LINE_BYTES`] on a UTF-8 boundary, and report lossy decoding, so the
//! renderers live here instead of drifting apart in each tool.

/// Maximum bytes of one displayed line.
pub(crate) const MAX_LINE_BYTES: usize = 2048;

/// Splits on `\n` only and strips one trailing `\r` per line. A trailing
/// newline does not create an extra empty line.
pub(crate) fn split_lines(mut bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        match bytes.iter().position(|&b| b == b'\n') {
            Some(pos) => {
                out.push(strip_cr(&bytes[..pos]));
                bytes = &bytes[pos + 1..];
            }
            None => {
                out.push(bytes);
                break;
            }
        }
    }
    out
}

fn strip_cr(line: &[u8]) -> &[u8] {
    match line.split_last() {
        Some((&b'\r', rest)) => rest,
        _ => line,
    }
}

/// Truncates to `MAX_LINE_BYTES` on a UTF-8 boundary and converts lossily.
/// Returns `(text, truncated, lossy)`.
pub(crate) fn render_line(line: &[u8]) -> (String, bool, bool) {
    let (slice, truncated) = if line.len() > MAX_LINE_BYTES {
        let mut end = MAX_LINE_BYTES;
        while end > 0 && (line[end] & 0b1100_0000) == 0b1000_0000 {
            end -= 1;
        }
        (&line[..end], true)
    } else {
        (line, false)
    };
    let lossy = std::str::from_utf8(slice).is_err();
    (
        String::from_utf8_lossy(slice).into_owned(),
        truncated,
        lossy,
    )
}

/// Largest prefix of `sizes` that fits under `max_output` after `base_len`
/// (`0` = unlimited). `sizes` are serialized item lengths; the one-byte cost
/// after the first item accounts for the separating comma.
pub(crate) fn fit_items(base_len: usize, sizes: &[usize], max_output: usize) -> usize {
    if max_output == 0 {
        return sizes.len();
    }
    let mut budget = max_output.saturating_sub(base_len);
    let mut keep = 0usize;
    for (i, size) in sizes.iter().enumerate() {
        let cost = *size + usize::from(i > 0);
        if cost > budget {
            break;
        }
        budget -= cost;
        keep += 1;
    }
    keep
}
