//! Go standard-library behavior the lyrics parsers depend on where Rust's differs: `strconv`'s
//! number parsing, `int64(float64)` on amd64, `strings`' space, case and fold rules with Go's own
//! Unicode tables, `utf8.DecodeRune`, and `slices.SortFunc`'s unstable sort.

use std::cmp::Ordering;

use super::go_tables::{SIMPLE_FOLD, TO_LOWER};

const REPLACEMENT: char = '\u{fffd}';

/// Go's `strconv` `lower`: ASCII letters to lowercase by setting the 0x20 bit (other bytes move too,
/// which the callers' range checks account for).
fn lower(c: u8) -> u8 {
    c | 0x20
}

/// Go's `strconv.underscoreOK`: underscores only between digits, or after a base prefix.
fn underscore_ok(s: &[u8]) -> bool {
    let mut saw = b'^';
    let mut s = s;
    if let Some((&(b'-' | b'+'), rest)) = s.split_first() {
        s = rest;
    }
    let mut i = 0;
    let mut hex = false;
    if s.len() >= 2 && s[0] == b'0' && matches!(lower(s[1]), b'b' | b'o' | b'x') {
        i = 2;
        saw = b'0';
        hex = lower(s[1]) == b'x';
    }
    while i < s.len() {
        let c = s[i];
        i += 1;
        if c.is_ascii_digit() || (hex && (b'a'..=b'f').contains(&lower(c))) {
            saw = b'0';
            continue;
        }
        if c == b'_' {
            if saw != b'0' {
                return false;
            }
            saw = b'_';
            continue;
        }
        if saw == b'_' {
            return false;
        }
        saw = b'!';
    }
    saw != b'_'
}

/// Go's `strconv.ParseUint(s, base, 64)` for base 0 (Go's prefixes and underscores), 2, 8, 10 or
/// 16; `None` on any error.
pub(super) fn parse_uint(s: &str, base: u32) -> Option<u64> {
    let original = s.as_bytes();
    let mut digits = original;
    if digits.is_empty() {
        return None;
    }
    let base0 = base == 0;
    let mut base = u64::from(base);
    if base0 {
        base = 10;
        if digits[0] == b'0' {
            if digits.len() >= 3 && lower(digits[1]) == b'b' {
                base = 2;
                digits = &digits[2..];
            } else if digits.len() >= 3 && lower(digits[1]) == b'o' {
                base = 8;
                digits = &digits[2..];
            } else if digits.len() >= 3 && lower(digits[1]) == b'x' {
                base = 16;
                digits = &digits[2..];
            } else {
                base = 8;
                digits = &digits[1..];
            }
        }
    } else if !(2..=36).contains(&base) {
        return None;
    }
    let cutoff = u64::MAX / base + 1;
    let mut underscores = false;
    let mut n: u64 = 0;
    for &c in digits {
        let d = if c == b'_' && base0 {
            underscores = true;
            continue;
        } else if c.is_ascii_digit() {
            c - b'0'
        } else if lower(c).is_ascii_lowercase() {
            lower(c) - b'a' + 10
        } else {
            return None;
        };
        if u64::from(d) >= base || n >= cutoff {
            return None;
        }
        n = n.checked_mul(base)?.checked_add(u64::from(d))?;
    }
    if underscores && !underscore_ok(original) {
        return None;
    }
    Some(n)
}

/// Go's `strconv.ParseInt(s, base, 64)`; `None` on any error.
pub(super) fn parse_int(s: &str, base: u32) -> Option<i64> {
    let (negative, digits) = match s.as_bytes().first() {
        Some(b'+') => (false, &s[1..]),
        Some(b'-') => (true, &s[1..]),
        _ => (false, s),
    };
    let magnitude = parse_uint(digits, base)?;
    let cutoff = 1u64 << 63;
    if !negative && magnitude >= cutoff {
        return None;
    }
    if negative && magnitude > cutoff {
        return None;
    }
    if negative {
        Some(0i64.wrapping_sub_unsigned(magnitude))
    } else {
        i64::try_from(magnitude).ok()
    }
}

/// Go's `strconv.commonPrefixLenIgnoreCase` (`prefix` is lowercase).
fn common_prefix_len_ignore_case(s: &[u8], prefix: &[u8]) -> usize {
    s.iter()
        .zip(prefix)
        .take_while(|(c, p)| c.to_ascii_lowercase() == **p)
        .count()
}

/// Go's `strconv.special`: the value and the bytes it takes for `inf`, `infinity` (signed) and
/// `nan`. NaN carries Go's `math.NaN()` bits, `0x7FF8000000000001`, so a bit-for-bit compare
/// with Go holds.
fn special(s: &[u8]) -> Option<(f64, usize)> {
    let first = *s.first()?;
    let (sign, nsign, rest) = match first {
        b'+' => (1.0, 1, &s[1..]),
        b'-' => (-1.0, 1, &s[1..]),
        b'i' | b'I' => (1.0, 0, s),
        b'n' | b'N' => {
            return (common_prefix_len_ignore_case(s, b"nan") == 3)
                .then_some((f64::from_bits(0x7ff8_0000_0000_0001), 3));
        }
        _ => return None,
    };
    let mut n = common_prefix_len_ignore_case(rest, b"infinity");
    if 3 < n && n < 8 {
        n = 3;
    }
    (n == 3 || n == 8).then(|| (sign * f64::INFINITY, nsign + n))
}

/// What Go's `strconv.readFloat` reads.
struct ReadFloat {
    mantissa: u64,
    exp: i64,
    negative: bool,
    truncated: bool,
    hex: bool,
    consumed: usize,
}

/// Go's `strconv.readFloat`: `None` where it reports not ok.
fn read_float(s: &[u8]) -> Option<ReadFloat> {
    let mut i = 0;
    let mut underscores = false;
    let mut negative = false;
    match s.first()? {
        b'+' => i += 1,
        b'-' => {
            i += 1;
            negative = true;
        }
        _ => {}
    }
    let mut base: u64 = 10;
    let mut max_mant_digits = 19;
    let mut exp_char = b'e';
    let mut hex = false;
    if i + 2 < s.len() && s[i] == b'0' && lower(s[i + 1]) == b'x' {
        base = 16;
        max_mant_digits = 16;
        i += 2;
        exp_char = b'p';
        hex = true;
    }
    let mut saw_dot = false;
    let mut saw_digits = false;
    let mut nd: i64 = 0;
    let mut nd_mant: i64 = 0;
    let mut dp: i64 = 0;
    let mut mantissa: u64 = 0;
    let mut truncated = false;
    while i < s.len() {
        let c = s[i];
        if c == b'_' {
            underscores = true;
        } else if c == b'.' {
            if saw_dot {
                break;
            }
            saw_dot = true;
            dp = nd;
        } else if c.is_ascii_digit() {
            saw_digits = true;
            if c == b'0' && nd == 0 {
                dp -= 1;
            } else {
                nd += 1;
                if nd_mant < max_mant_digits {
                    mantissa = mantissa.wrapping_mul(base).wrapping_add(u64::from(c - b'0'));
                    nd_mant += 1;
                } else if c != b'0' {
                    truncated = true;
                }
            }
        } else if base == 16 && (b'a'..=b'f').contains(&lower(c)) {
            saw_digits = true;
            nd += 1;
            if nd_mant < max_mant_digits {
                mantissa = mantissa
                    .wrapping_mul(16)
                    .wrapping_add(u64::from(lower(c) - b'a' + 10));
                nd_mant += 1;
            } else {
                truncated = true;
            }
        } else {
            break;
        }
        i += 1;
    }
    if !saw_digits {
        return None;
    }
    if !saw_dot {
        dp = nd;
    }
    if base == 16 {
        dp *= 4;
        nd_mant *= 4;
    }
    if i < s.len() && lower(s[i]) == exp_char {
        i += 1;
        if i >= s.len() {
            return None;
        }
        let mut esign = 1;
        match s[i] {
            b'+' => i += 1,
            b'-' => {
                i += 1;
                esign = -1;
            }
            _ => {}
        }
        if i >= s.len() || !s[i].is_ascii_digit() {
            return None;
        }
        let mut e: i64 = 0;
        while i < s.len() && (s[i].is_ascii_digit() || s[i] == b'_') {
            if s[i] == b'_' {
                underscores = true;
            } else if e < 10000 {
                e = e * 10 + i64::from(s[i] - b'0');
            }
            i += 1;
        }
        dp += e * esign;
    } else if base == 16 {
        return None;
    }
    let exp = if mantissa != 0 { dp - nd_mant } else { 0 };
    if underscores && !underscore_ok(&s[..i]) {
        return None;
    }
    Some(ReadFloat {
        mantissa,
        exp,
        negative,
        truncated,
        hex,
        consumed: i,
    })
}

/// Go's `strconv.atofHex` for float64; `None` on its range error.
fn atof_hex(read: &ReadFloat) -> Option<f64> {
    const MANT_BITS: u32 = 52;
    const EXP_BITS: u32 = 11;
    const BIAS: i64 = -1023;
    let max_exp = (1i64 << EXP_BITS) + BIAS - 2;
    let min_exp = BIAS + 1;
    let mut mantissa = read.mantissa;
    let mut exp = read.exp + i64::from(MANT_BITS);
    while mantissa != 0 && mantissa >> (MANT_BITS + 2) == 0 {
        mantissa <<= 1;
        exp -= 1;
    }
    if read.truncated {
        mantissa |= 1;
    }
    while mantissa >> (1 + MANT_BITS + 2) != 0 {
        mantissa = (mantissa >> 1) | (mantissa & 1);
        exp += 1;
    }
    while mantissa > 1 && exp < min_exp - 2 {
        mantissa = (mantissa >> 1) | (mantissa & 1);
        exp += 1;
    }
    let mut round = mantissa & 3;
    mantissa >>= 2;
    round |= mantissa & 1;
    exp += 2;
    if round == 3 {
        mantissa += 1;
        if mantissa == 1 << (1 + MANT_BITS) {
            mantissa >>= 1;
            exp += 1;
        }
    }
    if mantissa >> MANT_BITS == 0 {
        exp = BIAS;
    }
    if exp > max_exp {
        return None;
    }
    let mut bits = mantissa & ((1 << MANT_BITS) - 1);
    let biased = u64::try_from((exp - BIAS) & ((1 << EXP_BITS) - 1)).expect("masked to 11 bits");
    bits |= biased << MANT_BITS;
    if read.negative {
        bits |= 1 << (MANT_BITS + EXP_BITS);
    }
    Some(f64::from_bits(bits))
}

/// Go's `strconv.ParseFloat(s, 64)`; `None` on a syntax or range error. Decimal values are
/// correctly rounded on both sides, so Rust's parser gives Go's value once Go's syntax has
/// accepted the text.
pub(super) fn parse_float(s: &str) -> Option<f64> {
    let bytes = s.as_bytes();
    if let Some((value, consumed)) = special(bytes) {
        return (consumed == bytes.len()).then_some(value);
    }
    let read = read_float(bytes)?;
    if read.consumed != bytes.len() {
        return None;
    }
    if read.hex {
        return atof_hex(&read);
    }
    let plain: String = s.chars().filter(|c| *c != '_').collect();
    let value: f64 = plain.parse().ok()?;
    value.is_finite().then_some(value)
}

/// Go's `int64(f)` as amd64 computes it: truncation, and `i64::MIN` for NaN and anything out of
/// range.
pub(super) fn float_to_int(value: f64) -> i64 {
    const TWO_TO_63: f64 = 9_223_372_036_854_775_808.0;
    if value.is_nan() || !(-TWO_TO_63..TWO_TO_63).contains(&value) {
        i64::MIN
    } else {
        value.trunc() as i64
    }
}

/// Go's `unicode.IsSpace`.
pub(super) fn is_space(c: char) -> bool {
    match c {
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{85}' | '\u{a0}' => true,
        c if u32::from(c) <= 0xff => false,
        c => c.is_whitespace(),
    }
}

/// Go's `strings.TrimSpace`.
pub(super) fn trim_space(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// Go's `strings.TrimSpace` on Go bytes: an invalid byte is not space.
pub(super) fn trim_space_bytes(s: &[u8]) -> &[u8] {
    let mut rest = s;
    while !rest.is_empty() {
        let (c, size) = decode_rune(rest);
        if !is_space(c) {
            break;
        }
        rest = &rest[size..];
    }
    'back: while !rest.is_empty() {
        for size in 1..=4 {
            if size > rest.len() {
                break;
            }
            if let Ok(tail) = std::str::from_utf8(&rest[rest.len() - size..]) {
                let mut chars = tail.chars();
                if let (Some(c), None) = (chars.next(), chars.next()) {
                    if is_space(c) {
                        rest = &rest[..rest.len() - size];
                        continue 'back;
                    }
                    break 'back;
                }
            }
        }
        break;
    }
    rest
}

/// Go's `unicode.ToLower`.
fn lower_char(c: char) -> char {
    match TO_LOWER.binary_search_by(|(from, _)| from.cmp(&c)) {
        Ok(at) => TO_LOWER[at].1,
        Err(_) => c,
    }
}

/// Go's `strings.ToLower`.
pub(super) fn to_lower(s: &str) -> String {
    s.chars().map(lower_char).collect()
}

/// Go's `strings.ToLower` on Go bytes: Go's `strings.Map`, so each invalid byte becomes U+FFFD.
pub(super) fn to_lower_bytes(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut rest = s;
    while !rest.is_empty() {
        let (c, size) = decode_rune(rest);
        let mut buf = [0u8; 4];
        out.extend_from_slice(lower_char(c).encode_utf8(&mut buf).as_bytes());
        rest = &rest[size..];
    }
    out
}

/// Go's `unicode.SimpleFold`.
fn simple_fold(c: char) -> char {
    match SIMPLE_FOLD.binary_search_by(|(from, _)| from.cmp(&c)) {
        Ok(at) => SIMPLE_FOLD[at].1,
        Err(_) => c,
    }
}

/// Go's `strings.EqualFold`.
pub(super) fn equal_fold(a: &str, b: &str) -> bool {
    let mut left = a.chars();
    let mut right = b.chars();
    loop {
        match (left.next(), right.next()) {
            (None, None) => return true,
            (Some(_), None) | (None, Some(_)) => return false,
            (Some(x), Some(y)) => {
                if x == y {
                    continue;
                }
                let (small, large) = if x < y { (x, y) } else { (y, x) };
                if u32::from(large) < 0x80 {
                    if small.is_ascii_uppercase()
                        && u32::from(large) == u32::from(small) + u32::from(b'a' - b'A')
                    {
                        continue;
                    }
                    return false;
                }
                let mut fold = simple_fold(small);
                while fold != small && fold < large {
                    fold = simple_fold(fold);
                }
                if fold != large {
                    return false;
                }
            }
        }
    }
}

/// Go's `utf8.DecodeRune`: `(U+FFFD, 1)` on an invalid byte, `(U+FFFD, 0)` on empty input.
pub(super) fn decode_rune(s: &[u8]) -> (char, usize) {
    if s.is_empty() {
        return (REPLACEMENT, 0);
    }
    let prefix = &s[..s.len().min(4)];
    let valid = match std::str::from_utf8(prefix) {
        Ok(text) => text,
        Err(error) => std::str::from_utf8(&prefix[..error.valid_up_to()]).unwrap_or_default(),
    };
    match valid.chars().next() {
        Some(c) => (c, c.len_utf8()),
        None => (REPLACEMENT, 1),
    }
}

/// Go's `slices.SortFunc`: pattern-defeating quicksort, not stable, with Go's exact steps so equal
/// elements end where Go leaves them.
pub(super) fn sort_func<T>(data: &mut [T], cmp: impl Fn(&T, &T) -> Ordering) {
    let less = |data: &[T], i: usize, j: usize| cmp(&data[i], &data[j]) == Ordering::Less;
    let n = data.len();
    let limit = usize::BITS - n.leading_zeros();
    pdqsort(data, 0, n, limit, &less);
}

fn insertion_sort<T>(data: &mut [T], a: usize, b: usize, less: &impl Fn(&[T], usize, usize) -> bool) {
    for i in a + 1..b {
        let mut j = i;
        while j > a && less(data, j, j - 1) {
            data.swap(j, j - 1);
            j -= 1;
        }
    }
}

fn sift_down<T>(
    data: &mut [T],
    lo: usize,
    hi: usize,
    first: usize,
    less: &impl Fn(&[T], usize, usize) -> bool,
) {
    let mut root = lo;
    loop {
        let mut child = 2 * root + 1;
        if child >= hi {
            break;
        }
        if child + 1 < hi && less(data, first + child, first + child + 1) {
            child += 1;
        }
        if !less(data, first + root, first + child) {
            return;
        }
        data.swap(first + root, first + child);
        root = child;
    }
}

fn heap_sort<T>(data: &mut [T], a: usize, b: usize, less: &impl Fn(&[T], usize, usize) -> bool) {
    let first = a;
    let hi = b - a;
    for i in (0..=(hi - 1) / 2).rev() {
        sift_down(data, i, hi, first, less);
    }
    for i in (0..hi).rev() {
        data.swap(first, first + i);
        sift_down(data, 0, i, first, less);
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Hint {
    Unknown,
    Increasing,
    Decreasing,
}

fn pdqsort<T>(
    data: &mut [T],
    mut a: usize,
    mut b: usize,
    mut limit: u32,
    less: &impl Fn(&[T], usize, usize) -> bool,
) {
    const MAX_INSERTION: usize = 12;
    let mut was_balanced = true;
    let mut was_partitioned = true;
    loop {
        let length = b - a;
        if length <= MAX_INSERTION {
            insertion_sort(data, a, b, less);
            return;
        }
        if limit == 0 {
            heap_sort(data, a, b, less);
            return;
        }
        if !was_balanced {
            break_patterns(data, a, b);
            limit -= 1;
        }
        let (mut pivot, mut hint) = choose_pivot(data, a, b, less);
        if hint == Hint::Decreasing {
            reverse_range(data, a, b);
            pivot = (b - 1) - (pivot - a);
            hint = Hint::Increasing;
        }
        if was_balanced
            && was_partitioned
            && hint == Hint::Increasing
            && partial_insertion_sort(data, a, b, less)
        {
            return;
        }
        if a > 0 && !less(data, a - 1, pivot) {
            a = partition_equal(data, a, b, pivot, less);
            continue;
        }
        let (mid, already_partitioned) = partition(data, a, b, pivot, less);
        was_partitioned = already_partitioned;
        let (left_len, right_len) = (mid - a, b - mid);
        let balance_threshold = length / 8;
        if left_len < right_len {
            was_balanced = left_len >= balance_threshold;
            pdqsort(data, a, mid, limit, less);
            a = mid + 1;
        } else {
            was_balanced = right_len >= balance_threshold;
            pdqsort(data, mid + 1, b, limit, less);
            b = mid;
        }
    }
}

fn partition<T>(
    data: &mut [T],
    a: usize,
    b: usize,
    pivot: usize,
    less: &impl Fn(&[T], usize, usize) -> bool,
) -> (usize, bool) {
    data.swap(a, pivot);
    let (mut i, mut j) = (a + 1, b - 1);
    while i <= j && less(data, i, a) {
        i += 1;
    }
    while i <= j && !less(data, j, a) {
        j -= 1;
    }
    if i > j {
        data.swap(j, a);
        return (j, true);
    }
    data.swap(i, j);
    i += 1;
    j -= 1;
    loop {
        while i <= j && less(data, i, a) {
            i += 1;
        }
        while i <= j && !less(data, j, a) {
            j -= 1;
        }
        if i > j {
            break;
        }
        data.swap(i, j);
        i += 1;
        j -= 1;
    }
    data.swap(j, a);
    (j, false)
}

fn partition_equal<T>(
    data: &mut [T],
    a: usize,
    b: usize,
    pivot: usize,
    less: &impl Fn(&[T], usize, usize) -> bool,
) -> usize {
    data.swap(a, pivot);
    let (mut i, mut j) = (a + 1, b - 1);
    loop {
        while i <= j && !less(data, a, i) {
            i += 1;
        }
        while i <= j && less(data, a, j) {
            j -= 1;
        }
        if i > j {
            break;
        }
        data.swap(i, j);
        i += 1;
        j -= 1;
    }
    i
}

fn partial_insertion_sort<T>(
    data: &mut [T],
    a: usize,
    b: usize,
    less: &impl Fn(&[T], usize, usize) -> bool,
) -> bool {
    const MAX_STEPS: usize = 5;
    const SHORTEST_SHIFTING: usize = 50;
    let mut i = a + 1;
    for _ in 0..MAX_STEPS {
        while i < b && !less(data, i, i - 1) {
            i += 1;
        }
        if i == b {
            return true;
        }
        if b - a < SHORTEST_SHIFTING {
            return false;
        }
        data.swap(i, i - 1);
        if i - a >= 2 {
            let mut j = i - 1;
            while j >= 1 {
                if !less(data, j, j - 1) {
                    break;
                }
                data.swap(j, j - 1);
                j -= 1;
            }
        }
        if b - i >= 2 {
            for j in i + 1..b {
                if !less(data, j, j - 1) {
                    break;
                }
                data.swap(j, j - 1);
            }
        }
    }
    false
}

fn break_patterns<T>(data: &mut [T], a: usize, b: usize) {
    let length = b - a;
    if length >= 8 {
        let mut random = length as u64;
        let modulus = 1usize << (usize::BITS - length.leading_zeros());
        let middle = a + (length / 4) * 2;
        for idx in middle - 1..=middle + 1 {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            let mut other = (random as usize) & (modulus - 1);
            if other >= length {
                other -= length;
            }
            data.swap(idx, a + other);
        }
    }
}

fn choose_pivot<T>(
    data: &mut [T],
    a: usize,
    b: usize,
    less: &impl Fn(&[T], usize, usize) -> bool,
) -> (usize, Hint) {
    const SHORTEST_NINTHER: usize = 50;
    const MAX_SWAPS: usize = 4 * 3;
    let l = b - a;
    let mut swaps = 0;
    let mut i = a + l / 4;
    let mut j = a + l / 4 * 2;
    let mut k = a + l / 4 * 3;
    if l >= 8 {
        if l >= SHORTEST_NINTHER {
            i = median(data, i - 1, i, i + 1, &mut swaps, less);
            j = median(data, j - 1, j, j + 1, &mut swaps, less);
            k = median(data, k - 1, k, k + 1, &mut swaps, less);
        }
        j = median(data, i, j, k, &mut swaps, less);
    }
    match swaps {
        0 => (j, Hint::Increasing),
        MAX_SWAPS => (j, Hint::Decreasing),
        _ => (j, Hint::Unknown),
    }
}

fn order2<T>(
    data: &[T],
    a: usize,
    b: usize,
    swaps: &mut usize,
    less: &impl Fn(&[T], usize, usize) -> bool,
) -> (usize, usize) {
    if less(data, b, a) {
        *swaps += 1;
        (b, a)
    } else {
        (a, b)
    }
}

fn median<T>(
    data: &[T],
    a: usize,
    b: usize,
    c: usize,
    swaps: &mut usize,
    less: &impl Fn(&[T], usize, usize) -> bool,
) -> usize {
    let (a, b) = order2(data, a, b, swaps, less);
    let (b, _) = order2(data, b, c, swaps, less);
    let (_, b) = order2(data, a, b, swaps, less);
    b
}

fn reverse_range<T>(data: &mut [T], a: usize, b: usize) {
    data[a..b].reverse();
}
