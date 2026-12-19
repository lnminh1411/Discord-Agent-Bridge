//! Splitting long text into Discord-sized messages without breaking code fences.

pub const LIMIT: usize = 1900;

pub fn clen(s: &str) -> usize {
    s.chars().count()
}

/// Byte index of the `n`th char (or the end).
fn byte_at(s: &str, n: usize) -> usize {
    s.char_indices().nth(n).map(|(i, _)| i).unwrap_or(s.len())
}

/// Best cut at or before `max` chars: a newline, else a space, else hard.
pub fn cut_point(s: &str, max: usize) -> usize {
    let hard = byte_at(s, max);
    let head = &s[..hard];
    if let Some(i) = head.rfind('\n') {
        if i > hard / 3 {
            return i + 1;
        }
    }
    if let Some(i) = head.rfind(' ') {
        if i > hard / 3 {
            return i + 1;
        }
    }
    hard
}

/// The language of the code fence left open at the end of `s`, if any.
fn open_fence(s: &str) -> Option<String> {
    let mut open: Option<String> = None;
    for line in s.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("```") {
            open = match open {
                Some(_) => None,
                None => Some(rest.trim().to_string()),
            };
        }
    }
    open
}

/// Split off a head that fits `max`; the fence open at the cut is closed in
/// the head and reopened in the tail.
pub fn split_head(s: &str, max: usize) -> (String, String) {
    let cut = cut_point(s, max.saturating_sub(8));
    let (head, tail) = s.split_at(cut);
    match open_fence(head) {
        Some(lang) => {
            let mut h = head.trim_end_matches('\n').to_string();
            h.push_str("\n```");
            (h, format!("```{lang}\n{tail}"))
        }
        None => (head.trim_end().to_string(), tail.trim_start_matches('\n').to_string()),
    }
}

pub fn trunc(s: &str, max: usize) -> String {
    if clen(s) <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
    t.push('…');
    t
}

