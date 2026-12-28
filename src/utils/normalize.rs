use std::borrow::Cow;
use std::str::from_utf8;

#[derive(Debug, PartialEq, Eq)]
pub enum NormalizeError {
    AmbiguousOrTraversal,
    MalformedEncoding,
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn normalize_path(path: &str) -> Result<Cow<'_, str>, NormalizeError> {
    let bytes = path.as_bytes();
    if bytes.is_empty() {
        return Ok(Cow::Borrowed("/"));
    }

    let mut needs_norm = bytes[0] != b'/';
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' => return Err(NormalizeError::AmbiguousOrTraversal),
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(NormalizeError::MalformedEncoding);
                }
                let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) else {
                    return Err(NormalizeError::MalformedEncoding);
                };
                let decoded = (hi << 4) | lo;

                match decoded {
                    b'/' | b'\\' | 0x00 => return Err(NormalizeError::AmbiguousOrTraversal),
                    0x01..=0x1f | 0x7f => return Err(NormalizeError::AmbiguousOrTraversal),
                    b'.' => needs_norm = true,
                    _ => needs_norm = true,
                }
                i += 3;
            }
            b'/' => {
                if i + 1 < bytes.len() {
                    let next = bytes[i + 1];
                    if next == b'/' {
                        needs_norm = true;
                    } else if next == b'.' {
                        let at_end_or_slash = |idx: usize| idx >= bytes.len() || bytes[idx] == b'/';
                        if at_end_or_slash(i + 2) || (i + 2 < bytes.len() && bytes[i + 2] == b'.' && at_end_or_slash(i + 3)) {
                            needs_norm = true;
                        }
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    if !needs_norm {
        return Ok(Cow::Borrowed(path));
    }
    normalize_slow(path).map(Cow::Owned)
}

fn normalize_slow(path: &str) -> Result<String, NormalizeError> {
    let mut segments: Vec<Cow<'_, str>> = Vec::with_capacity(16);
    let bytes = path.as_bytes();
    let mut start = usize::from(bytes.first() == Some(&b'/'));
    while start <= bytes.len() {
        let end = bytes[start..].iter().position(|&b| b == b'/').map_or(bytes.len(), |p| start + p);
        let raw = &bytes[start..end];

        if !raw.is_empty() {
            let decoded = decode_segment_strict(raw)?;
            match decoded.as_ref() {
                "." => {}
                ".." => {
                    segments.pop();
                }
                _ => segments.push(decoded),
            }
        }

        if end == bytes.len() {
            break;
        }
        start = end + 1;
    }

    let mut out = String::with_capacity(path.len());
    if segments.is_empty() {
        out.push('/');
        return Ok(out);
    }

    for seg in &segments {
        out.push('/');
        out.push_str(seg);
    }

    if bytes.last() == Some(&b'/') && out.len() > 1 {
        out.push('/');
    }
    Ok(out)
}

fn decode_segment_strict(raw: &[u8]) -> Result<Cow<'_, str>, NormalizeError> {
    if !raw.contains(&b'%') {
        let s = from_utf8(raw).map_err(|_| NormalizeError::MalformedEncoding)?;
        return Ok(Cow::Borrowed(s));
    }
    let mut buf = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' {
            if i + 2 >= raw.len() {
                return Err(NormalizeError::MalformedEncoding);
            }
            let (Some(hi), Some(lo)) = (hex_val(raw[i + 1]), hex_val(raw[i + 2])) else {
                return Err(NormalizeError::MalformedEncoding);
            };
            let b = (hi << 4) | lo;
            if matches!(b, b'/' | b'\\' | 0x00..=0x1f | 0x7f) {
                return Err(NormalizeError::AmbiguousOrTraversal);
            }
            buf.push(b);
            i += 3;
        } else {
            buf.push(raw[i]);
            i += 1;
        }
    }
    let s = String::from_utf8(buf).map_err(|_| NormalizeError::MalformedEncoding)?;
    Ok(Cow::Owned(s))
}
