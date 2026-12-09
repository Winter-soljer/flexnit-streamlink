/// Byte-range parsing for HTTP `Range` headers.
///
/// Only single ranges are honoured; a multi-range request falls back to the
/// first range. Anything unparseable is treated as "give me the whole file",
/// which is what a lenient HTTP server does in practice.
#[derive(Debug, PartialEq, Eq)]
pub enum ByteRange {
    Full,
    Partial { start: u64, end: u64 },
    Unsatisfiable,
}

pub fn parse_range(header: Option<&str>, file_len: u64) -> ByteRange {
    let Some(raw) = header else {
        return ByteRange::Full;
    };
    let Some(spec) = raw.strip_prefix("bytes=") else {
        return ByteRange::Full;
    };
    if file_len == 0 {
        return ByteRange::Unsatisfiable;
    }

    let first = spec.split(',').next().unwrap_or("").trim();
    let Some((lhs, rhs)) = first.split_once('-') else {
        return ByteRange::Full;
    };

    // Suffix range: `bytes=-500` -> last 500 bytes.
    if lhs.is_empty() {
        let Ok(suffix) = rhs.trim().parse::<u64>() else {
            return ByteRange::Full;
        };
        if suffix == 0 {
            return ByteRange::Unsatisfiable;
        }
        let suffix = suffix.min(file_len);
        return ByteRange::Partial {
            start: file_len - suffix,
            end: file_len - 1,
        };
    }

    let Ok(start) = lhs.trim().parse::<u64>() else {
        return ByteRange::Full;
    };
    if start >= file_len {
        return ByteRange::Unsatisfiable;
    }

    let end = if rhs.trim().is_empty() {
        file_len - 1
    } else {
        match rhs.trim().parse::<u64>() {
            Ok(e) => e.min(file_len - 1),
            Err(_) => return ByteRange::Full,
        }
    };

    if end < start {
        return ByteRange::Unsatisfiable;
    }

    ByteRange::Partial { start, end }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_header_is_full() {
        assert_eq!(parse_range(None, 100), ByteRange::Full);
    }

    #[test]
    fn plain_range() {
        assert_eq!(
            parse_range(Some("bytes=10-19"), 100),
            ByteRange::Partial { start: 10, end: 19 }
        );
    }

    #[test]
    fn open_ended_range() {
        assert_eq!(
            parse_range(Some("bytes=90-"), 100),
            ByteRange::Partial { start: 90, end: 99 }
        );
    }

    #[test]
    fn suffix_range() {
        assert_eq!(
            parse_range(Some("bytes=-10"), 100),
            ByteRange::Partial { start: 90, end: 99 }
        );
    }

    #[test]
    fn clamps_past_eof() {
        assert_eq!(
            parse_range(Some("bytes=90-500"), 100),
            ByteRange::Partial { start: 90, end: 99 }
        );
    }

    #[test]
    fn start_past_eof_is_unsatisfiable() {
        assert_eq!(parse_range(Some("bytes=100-"), 100), ByteRange::Unsatisfiable);
    }

    #[test]
    fn multi_range_uses_first() {
        assert_eq!(
            parse_range(Some("bytes=0-4,10-14"), 100),
            ByteRange::Partial { start: 0, end: 4 }
        );
    }

    #[test]
    fn garbage_is_full() {
        assert_eq!(parse_range(Some("items=0-4"), 100), ByteRange::Full);
    }
}
