use std::borrow::Cow;

#[inline]
fn unsafe_char(c: char) -> bool {
    let cp = c as u32;
    (0x80..=0x9f).contains(&cp)
        || (0x202a..=0x202e).contains(&cp)
        || (0x2066..=0x2069).contains(&cp)
        || cp == 0x200e
        || cp == 0x200f
        || cp == 0x061c
}

/// Exact port of Go's internal/textsafe.Clean on raw bytes.
/// Printable ASCII fast path does not allocate.
pub fn clean_bytes(input: &[u8]) -> Cow<'_, str> {
    let mut i = 0;
    while i < input.len() {
        let b = input[i];
        if !(0x20..0x7f).contains(&b) {
            break;
        }
        i += 1;
    }
    if i == input.len() {
        // SAFETY: all bytes are 0x20..0x7f (valid ASCII/UTF-8).
        return Cow::Borrowed(unsafe { std::str::from_utf8_unchecked(input) });
    }
    if let Ok(s) = std::str::from_utf8(input) {
        if !s[i..]
            .chars()
            .any(|c| (c as u32) < 0x20 || c as u32 == 0x7f || unsafe_char(c))
        {
            return Cow::Borrowed(s);
        }
    }

    let mut out = String::with_capacity(input.len() + 8);
    // SAFETY: input[..i] is printable ASCII.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&input[..i]) });
    let mut j = i;
    while j < input.len() {
        let b = input[j];
        if b < 0x80 {
            match b {
                b'\n' => out.push_str("\\n"),
                b'\r' => out.push_str("\\r"),
                b'\t' => out.push_str("\\t"),
                0..=0x1f | 0x7f => out.push('?'),
                _ => out.push(b as char),
            }
            j += 1;
            continue;
        }
        match std::str::from_utf8(&input[j..]) {
            Ok(valid) => {
                for ch in valid.chars() {
                    if (ch as u32) < 0x20 {
                        match ch {
                            '\n' => out.push_str("\\n"),
                            '\r' => out.push_str("\\r"),
                            '\t' => out.push_str("\\t"),
                            _ => out.push('?'),
                        }
                    } else if ch as u32 == 0x7f || unsafe_char(ch) {
                        out.push('?');
                    } else {
                        out.push(ch);
                    }
                }
                break;
            }
            Err(e) => {
                let valid_len = e.valid_up_to();
                if valid_len > 0 {
                    // SAFETY: valid_up_to bytes are valid UTF-8.
                    let valid = unsafe { std::str::from_utf8_unchecked(&input[j..j + valid_len]) };
                    for ch in valid.chars() {
                        if (ch as u32) < 0x20 {
                            match ch {
                                '\n' => out.push_str("\\n"),
                                '\r' => out.push_str("\\r"),
                                '\t' => out.push_str("\\t"),
                                _ => out.push('?'),
                            }
                        } else if ch as u32 == 0x7f || unsafe_char(ch) {
                            out.push('?');
                        } else {
                            out.push(ch);
                        }
                    }
                    j += valid_len;
                }
                // Match Go's utf8.DecodeRuneInString: each invalid byte becomes U+FFFD
                // (Wait: Go's DecodeRuneInString consumes 1 byte per invalid byte).
                out.push('\u{FFFD}');
                j += 1;
            }
        }
    }
    Cow::Owned(out)
}

pub fn clean_str(s: &str) -> Cow<'_, str> {
    clean_bytes(s.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clean() {
        assert_eq!(clean_str("hello.txt"), "hello.txt");
        assert_eq!(clean_str("a\nb\rc\td"), "a\\nb\\rc\\td");
        assert_eq!(clean_str("x\x1b[31mred"), "x?[31mred");
        assert_eq!(clean_str("a\u{202e}b"), "a?b");
        assert_eq!(clean_bytes(&[b'a', 0xff, 0xfe, b'b']), "a\u{FFFD}\u{FFFD}b");
    }
}
