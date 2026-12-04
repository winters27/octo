//! TagLib's `ByteVector` operations on byte slices, with its answers for short data: a number
//! read past the end uses the bytes there are, and a search that cannot fit answers -1.

/// `ByteVector::mid`: the bytes from `index`, at most `length` of them.
pub(crate) fn mid(v: &[u8], index: usize, length: usize) -> &[u8] {
    let index = index.min(v.len());
    let length = length.min(v.len() - index);
    &v[index..index + length]
}

/// `ByteVector::at`: the byte, or 0 past the end.
pub(crate) fn at(v: &[u8], index: usize) -> u8 {
    v.get(index).copied().unwrap_or(0)
}

/// `toNumber<T>(v, offset, length, msbFirst)`: up to `length` bytes from `offset`.
pub(crate) fn number_len(v: &[u8], offset: usize, length: usize, msb_first: bool) -> u64 {
    if offset >= v.len() {
        return 0;
    }
    let length = length.min(v.len() - offset);
    let mut sum: u64 = 0;
    for i in 0..length {
        let shift = if msb_first { length - 1 - i } else { i } * 8;
        if shift < 64 {
            sum |= u64::from(v[offset + i]) << shift;
        }
    }
    sum
}

/// `toNumber<T>(v, offset, msbFirst)` for a `size`-byte number.
fn number(v: &[u8], offset: usize, size: usize, msb_first: bool) -> u64 {
    if offset.checked_add(size).is_none_or(|end| end > v.len()) {
        return number_len(v, offset, v.len().wrapping_sub(offset), msb_first);
    }
    number_len(v, offset, size, msb_first)
}

pub(crate) fn to_u32(v: &[u8], offset: usize, msb_first: bool) -> u32 {
    number(v, offset, 4, msb_first) as u32
}

/// `toUInt(offset, length, msbFirst)`.
pub(crate) fn to_u32_len(v: &[u8], offset: usize, length: usize, msb_first: bool) -> u32 {
    number_len(v, offset, length, msb_first) as u32
}

pub(crate) fn to_u16(v: &[u8], offset: usize, msb_first: bool) -> u16 {
    number(v, offset, 2, msb_first) as u16
}

pub(crate) fn to_i16(v: &[u8], offset: usize, msb_first: bool) -> i16 {
    to_u16(v, offset, msb_first) as i16
}

pub(crate) fn to_u64(v: &[u8], offset: usize, msb_first: bool) -> u64 {
    number(v, offset, 8, msb_first)
}

pub(crate) fn to_i64(v: &[u8], offset: usize, msb_first: bool) -> i64 {
    to_u64(v, offset, msb_first) as i64
}

/// `toFloat32LE`/`BE`: 0 when the four bytes are not all there.
pub(crate) fn to_f32(v: &[u8], offset: usize, msb_first: bool) -> f32 {
    if offset.checked_add(4).is_none_or(|end| end > v.len()) {
        return 0.0;
    }
    let raw = [v[offset], v[offset + 1], v[offset + 2], v[offset + 3]];
    if msb_first {
        f32::from_be_bytes(raw)
    } else {
        f32::from_le_bytes(raw)
    }
}

/// `toFloat64LE`/`BE`: 0 when the eight bytes are not all there.
pub(crate) fn to_f64(v: &[u8], offset: usize, msb_first: bool) -> f64 {
    if offset.checked_add(8).is_none_or(|end| end > v.len()) {
        return 0.0;
    }
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&v[offset..offset + 8]);
    if msb_first {
        f64::from_be_bytes(raw)
    } else {
        f64::from_le_bytes(raw)
    }
}

/// `findChar`.
fn find_char(v: &[u8], c: u8, offset: usize, align: usize) -> i64 {
    if offset + 1 > v.len() || align == 0 {
        return -1;
    }
    let mut at = offset;
    while at < v.len() {
        if v[at] == c {
            return at as i64;
        }
        at += align;
    }
    -1
}

/// `findVector` over an iterator of bytes (forward or reversed).
fn find_in(v: &[u8], pattern: &[u8], offset: usize, align: usize) -> i64 {
    if pattern.is_empty() || offset + pattern.len() > v.len() {
        return -1;
    }
    if pattern.len() == 1 {
        return find_char(v, pattern[0], offset, align);
    }
    if align == 0 {
        return -1;
    }
    let last = v.len() - pattern.len() + 1;
    let mut at = offset;
    while at < last {
        if v[at..at + pattern.len()] == *pattern {
            return at as i64;
        }
        at += align;
    }
    -1
}

/// `ByteVector::find(pattern, offset, byteAlign)`.
pub(crate) fn find(v: &[u8], pattern: &[u8], offset: usize, align: usize) -> i64 {
    find_in(v, pattern, offset, align)
}

/// `ByteVector::rfind(pattern, offset, byteAlign)`.
pub(crate) fn rfind(v: &[u8], pattern: &[u8], offset: usize, align: usize) -> i64 {
    let mut offset = offset;
    if offset > 0 {
        offset = v.len().wrapping_sub(offset).wrapping_sub(pattern.len());
        if offset >= v.len() {
            offset = 0;
        }
    }
    let reversed: Vec<u8> = v.iter().rev().copied().collect();
    let reversed_pattern: Vec<u8> = pattern.iter().rev().copied().collect();
    let pos = find_in(&reversed, &reversed_pattern, offset, align);
    if pos == -1 {
        return -1;
    }
    v.len() as i64 - pos - pattern.len() as i64
}

/// `ByteVector::containsAt(pattern, offset, patternOffset, patternLength)`.
pub(crate) fn contains_at(
    v: &[u8],
    pattern: &[u8],
    offset: usize,
    pattern_offset: usize,
    pattern_length: usize,
) -> bool {
    let pattern_length = pattern_length.min(pattern.len());
    let compare = pattern_length.wrapping_sub(pattern_offset);
    if offset.wrapping_add(compare) > v.len()
        || offset.checked_add(compare).is_none()
        || pattern_offset >= pattern.len()
        || pattern_length == 0
    {
        return false;
    }
    v[offset..offset + compare] == pattern[pattern_offset..pattern_offset + compare]
}

pub(crate) fn starts_with(v: &[u8], pattern: &[u8]) -> bool {
    contains_at(v, pattern, 0, 0, usize::MAX)
}

/// `ByteVector::endsWithPartialMatch`: where a strict prefix of `pattern` ends `v`, or -1.
pub(crate) fn ends_with_partial_match(v: &[u8], pattern: &[u8]) -> i64 {
    if pattern.len() > v.len() {
        return -1;
    }
    let start = v.len() - pattern.len();
    for i in 1..pattern.len() {
        if contains_at(v, pattern, start + i, 0, pattern.len() - i) {
            return (start + i) as i64;
        }
    }
    -1
}
