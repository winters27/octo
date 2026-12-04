//! Go 1.27's `net/url` as bluemonday uses it: `url.Parse`, the parsed `URL` and `(*URL).String()`,
//! over Go bytes. Only the default `urlstrictcolons` behavior is kept (Go 1.26 and later, which
//! Navidrome's `go 1.27` module line selects).

/// Go's encoding modes, one bit each, and the hex-digit bit of its escaping table.
const ENCODE_PATH: u8 = 1;
const ENCODE_PATH_SEGMENT: u8 = 1 << 1;
const ENCODE_HOST: u8 = 1 << 2;
const ENCODE_ZONE: u8 = 1 << 3;
const ENCODE_USER_PASSWORD: u8 = 1 << 4;
const ENCODE_QUERY_COMPONENT: u8 = 1 << 5;
const ENCODE_FRAGMENT: u8 = 1 << 6;
const HEX_CHAR: u8 = 1 << 7;

/// Every mode: the unreserved characters are left alone in all of them.
const ALL_MODES: u8 = ENCODE_PATH
    | ENCODE_PATH_SEGMENT
    | ENCODE_HOST
    | ENCODE_ZONE
    | ENCODE_USER_PASSWORD
    | ENCODE_QUERY_COMPONENT
    | ENCODE_FRAGMENT;

const UPPER_HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Go's generated `encoding_table.go`: for each byte, the modes that leave it unescaped, and
/// whether it is a hex digit.
static TABLE: [u8; 256] = build_table();

const fn build_table() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut at = 0;
    while at < 256 {
        let byte = at as u8;
        if byte.is_ascii_alphanumeric() {
            table[at] = ALL_MODES;
        }
        if byte.is_ascii_hexdigit() {
            table[at] |= HEX_CHAR;
        }
        at += 1;
    }
    let sub_delims_path = ENCODE_FRAGMENT
        | ENCODE_USER_PASSWORD
        | ENCODE_ZONE
        | ENCODE_HOST
        | ENCODE_PATH_SEGMENT
        | ENCODE_PATH;
    let host_only = ENCODE_ZONE | ENCODE_HOST;
    let fragment_host = ENCODE_FRAGMENT | ENCODE_ZONE | ENCODE_HOST;
    table[b'!' as usize] = fragment_host;
    table[b'"' as usize] = host_only;
    table[b'$' as usize] = sub_delims_path;
    table[b'&' as usize] = sub_delims_path;
    table[b'\'' as usize] = host_only;
    table[b'(' as usize] = fragment_host;
    table[b')' as usize] = fragment_host;
    table[b'*' as usize] = fragment_host;
    table[b'+' as usize] = sub_delims_path;
    table[b',' as usize] = ENCODE_FRAGMENT | ENCODE_USER_PASSWORD | ENCODE_ZONE | ENCODE_HOST | ENCODE_PATH;
    table[b'-' as usize] = ALL_MODES;
    table[b'.' as usize] = ALL_MODES;
    table[b'/' as usize] = ENCODE_FRAGMENT | ENCODE_PATH;
    table[b':' as usize] = ENCODE_FRAGMENT | ENCODE_ZONE | ENCODE_HOST | ENCODE_PATH_SEGMENT | ENCODE_PATH;
    table[b';' as usize] = ENCODE_FRAGMENT | ENCODE_USER_PASSWORD | ENCODE_ZONE | ENCODE_HOST | ENCODE_PATH;
    table[b'<' as usize] = host_only;
    table[b'=' as usize] = sub_delims_path;
    table[b'>' as usize] = host_only;
    table[b'?' as usize] = ENCODE_FRAGMENT;
    table[b'@' as usize] = ENCODE_FRAGMENT | ENCODE_PATH_SEGMENT | ENCODE_PATH;
    table[b'[' as usize] = host_only;
    table[b']' as usize] = host_only;
    table[b'_' as usize] = ALL_MODES;
    table[b'~' as usize] = ALL_MODES;
    table
}

/// Go's `ishex`.
fn is_hex(c: u8) -> bool {
    TABLE[usize::from(c)] & HEX_CHAR != 0
}

/// Go's `unhex`; the byte must be a hex digit.
fn unhex(c: u8) -> u8 {
    9 * (c >> 6) + (c & 15)
}

/// Go's `shouldEscape`.
fn should_escape(c: u8, mode: u8) -> bool {
    TABLE[usize::from(c)] & mode == 0
}

/// Go's `unescape`: `None` where Go returns an `EscapeError` or an `InvalidHostError`.
fn unescape(s: &[u8], mode: u8) -> Option<Vec<u8>> {
    let mut escapes = 0usize;
    let mut has_plus = false;
    let mut i = 0;
    while i < s.len() {
        match s[i] {
            b'%' => {
                escapes += 1;
                if i + 2 >= s.len() || !is_hex(s[i + 1]) || !is_hex(s[i + 2]) {
                    return None;
                }
                // In a host only non-ASCII bytes may be escaped, and %25 for a zone's percent sign.
                if mode == ENCODE_HOST && unhex(s[i + 1]) < 8 && &s[i..i + 3] != b"%25" {
                    return None;
                }
                if mode == ENCODE_ZONE {
                    let value = (unhex(s[i + 1]) << 4) | unhex(s[i + 2]);
                    if &s[i..i + 3] != b"%25" && value != b' ' && should_escape(value, ENCODE_HOST) {
                        return None;
                    }
                }
                i += 3;
            }
            b'+' => {
                has_plus = mode == ENCODE_QUERY_COMPONENT;
                i += 1;
            }
            c => {
                if (mode == ENCODE_HOST || mode == ENCODE_ZONE) && c < 0x80 && should_escape(c, mode) {
                    return None;
                }
                i += 1;
            }
        }
    }
    if escapes == 0 && !has_plus {
        return Some(s.to_vec());
    }
    let plus = if mode == ENCODE_QUERY_COMPONENT {
        b' '
    } else {
        b'+'
    };
    let mut out = Vec::with_capacity(s.len() - 2 * escapes);
    let mut i = 0;
    while i < s.len() {
        match s[i] {
            b'%' => {
                out.push((unhex(s[i + 1]) << 4) | unhex(s[i + 2]));
                i += 3;
            }
            b'+' => {
                out.push(plus);
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(out)
}

/// Go's `escape`.
fn escape(s: &[u8], mode: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for &c in s {
        if c == b' ' && mode == ENCODE_QUERY_COMPONENT {
            out.push(b'+');
        } else if should_escape(c, mode) {
            out.push(b'%');
            out.push(UPPER_HEX[usize::from(c >> 4)]);
            out.push(UPPER_HEX[usize::from(c & 15)]);
        } else {
            out.push(c);
        }
    }
    out
}

/// Go's `validEncoded`: whether `s` holds no byte that its mode would escape, beyond the
/// sub-delimiters, brackets and percent signs a path or fragment may carry as written.
fn valid_encoded(s: &[u8], mode: u8) -> bool {
    s.iter().all(|&c| {
        matches!(
            c,
            b'!' | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
                | b':'
                | b'@'
                | b'['
                | b']'
                | b'%'
        ) || !should_escape(c, mode)
    })
}

/// Go's `validOptionalPort`: empty, or a colon and digits.
fn valid_optional_port(port: &[u8]) -> bool {
    match port.split_first() {
        None => true,
        Some((b':', digits)) => digits.iter().all(u8::is_ascii_digit),
        Some(_) => false,
    }
}

/// Go's `validUserinfo` (any byte outside ASCII belongs to a character it refuses).
fn valid_userinfo(s: &[u8]) -> bool {
    s.iter().all(|&c| {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                b'-' | b'.'
                    | b'_'
                    | b':'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b'%'
                    | b'@'
            )
    })
}

fn find_byte(s: &[u8], byte: u8) -> Option<usize> {
    s.iter().position(|&c| c == byte)
}

fn rfind_byte(s: &[u8], byte: u8) -> Option<usize> {
    s.iter().rposition(|&c| c == byte)
}

/// Go's `getScheme`: the scheme and the rest, or `None` for "missing protocol scheme".
fn get_scheme(raw: &[u8]) -> Option<(&[u8], &[u8])> {
    let none: &[u8] = b"";
    for (i, &c) in raw.iter().enumerate() {
        match c {
            b'a'..=b'z' | b'A'..=b'Z' => {}
            b'0'..=b'9' | b'+' | b'-' | b'.' => {
                if i == 0 {
                    return Some((none, raw));
                }
            }
            b':' => {
                if i == 0 {
                    return None;
                }
                return Some((&raw[..i], &raw[i + 1..]));
            }
            _ => return Some((none, raw)),
        }
    }
    Some((none, raw))
}

/// Go's `net/netip.ParseAddr(s)` succeeding with an IPv6 address; an IPv4 address answers
/// false, as `parseHost` refuses one inside brackets.
fn parses_as_ipv6(s: &[u8]) -> bool {
    for &c in s {
        match c {
            b'.' | b'%' => return false,
            b':' => return parse_ipv6(s),
            _ => {}
        }
    }
    false
}

/// Go's `net/netip` `parseIPv6`, success only.
fn parse_ipv6(input: &[u8]) -> bool {
    let mut s = match find_byte(input, b'%') {
        Some(at) => {
            if at + 1 == input.len() {
                return false;
            }
            &input[..at]
        }
        None => input,
    };
    let mut ellipsis: Option<usize> = None;
    if s.len() >= 2 && s[0] == b':' && s[1] == b':' {
        ellipsis = Some(0);
        s = &s[2..];
        if s.is_empty() {
            return true;
        }
    }
    let mut i = 0usize;
    while i < 16 {
        let mut off = 0;
        let mut acc: u32 = 0;
        while off < s.len() {
            let c = s[off];
            let digit = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => break,
            };
            acc = (acc << 4) + u32::from(digit);
            if off > 3 || acc > 0xFFFF {
                return false;
            }
            off += 1;
        }
        if off == 0 {
            return false;
        }
        if off < s.len() && s[off] == b'.' {
            // A trailing IPv4 address in place of the last two groups.
            if (ellipsis.is_none() && i != 12) || i + 4 > 16 || !valid_ipv4(s) {
                return false;
            }
            s = &s[s.len()..];
            i += 4;
            break;
        }
        i += 2;
        s = &s[off..];
        if s.is_empty() {
            break;
        }
        if s[0] != b':' || s.len() == 1 {
            return false;
        }
        s = &s[1..];
        if s[0] == b':' {
            if ellipsis.is_some() {
                return false;
            }
            ellipsis = Some(i);
            s = &s[1..];
            if s.is_empty() {
                break;
            }
        }
    }
    if !s.is_empty() {
        return false;
    }
    if i < 16 {
        ellipsis.is_some()
    } else {
        ellipsis.is_none()
    }
}

/// Go's `net/netip` `parseIPv4Fields`, success only.
fn valid_ipv4(s: &[u8]) -> bool {
    let mut value: u32 = 0;
    let mut fields = 0;
    let mut digits = 0;
    for (i, &c) in s.iter().enumerate() {
        if c.is_ascii_digit() {
            if digits == 1 && value == 0 {
                return false;
            }
            value = value * 10 + u32::from(c - b'0');
            digits += 1;
            if value > 255 {
                return false;
            }
        } else if c == b'.' {
            if i == 0 || i == s.len() - 1 || s[i - 1] == b'.' || fields == 3 {
                return false;
            }
            fields += 1;
            value = 0;
            digits = 0;
        } else {
            return false;
        }
    }
    fields == 3
}

/// Go's `parseHost`: `host[:port]` checked and unescaped.
fn parse_host(scheme: &[u8], host: &[u8]) -> Option<Vec<u8>> {
    match rfind_byte(host, b'[') {
        Some(open) if open > 0 => return None,
        Some(_) => {
            // An IP literal with an optional zone, then an optional port.
            let close = rfind_byte(host, b']')?;
            let colon_port = &host[close + 1..];
            if !valid_optional_port(colon_port) {
                return None;
            }
            let colon_port = unescape(colon_port, ENCODE_HOST)?;
            let hostname = &host[1..close];
            let hostname = match hostname.windows(3).position(|window| window == b"%25") {
                Some(zone) => {
                    let mut unescaped = unescape(&hostname[..zone], ENCODE_HOST)?;
                    unescaped.extend(unescape(&hostname[zone..], ENCODE_ZONE)?);
                    unescaped
                }
                None => unescape(hostname, ENCODE_HOST)?,
            };
            if !parses_as_ipv6(&hostname) {
                return None;
            }
            let mut out = Vec::with_capacity(hostname.len() + colon_port.len() + 2);
            out.push(b'[');
            out.extend_from_slice(&hostname);
            out.push(b']');
            out.extend_from_slice(&colon_port);
            return Some(out);
        }
        None => {
            if let Some(first) = find_byte(host, b':') {
                let mut at = first;
                // More than one colon: http and https keep the first, so the port check
                // fails; every other scheme takes the last.
                if scheme != b"http" && scheme != b"https" {
                    at = rfind_byte(host, b':').unwrap_or(first);
                }
                if !valid_optional_port(&host[at..]) {
                    return None;
                }
            }
        }
    }
    unescape(host, ENCODE_HOST)
}

/// The user part of an authority.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Userinfo {
    pub(super) username: Vec<u8>,
    pub(super) password: Vec<u8>,
    pub(super) password_set: bool,
}

impl Userinfo {
    /// Go's `(*Userinfo).String()`.
    fn to_go_string(&self) -> Vec<u8> {
        let mut out = escape(&self.username, ENCODE_USER_PASSWORD);
        if self.password_set {
            out.push(b':');
            out.extend(escape(&self.password, ENCODE_USER_PASSWORD));
        }
        out
    }
}

/// Go's `url.URL`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Url {
    pub(super) scheme: Vec<u8>,
    pub(super) opaque: Vec<u8>,
    pub(super) user: Option<Userinfo>,
    pub(super) host: Vec<u8>,
    pub(super) path: Vec<u8>,
    pub(super) raw_path: Vec<u8>,
    pub(super) omit_host: bool,
    pub(super) force_query: bool,
    pub(super) raw_query: Vec<u8>,
    pub(super) fragment: Vec<u8>,
    pub(super) raw_fragment: Vec<u8>,
}

/// Go's `url.Parse`: `None` where Go returns an error.
pub(super) fn parse(raw: &[u8]) -> Option<Url> {
    let (reference, fragment) = match find_byte(raw, b'#') {
        Some(at) => (&raw[..at], &raw[at + 1..]),
        None => (raw, &raw[raw.len()..]),
    };
    let mut url = parse_reference(reference)?;
    if !fragment.is_empty() {
        url.set_fragment(fragment)?;
    }
    Some(url)
}

/// Go's `parse` with `viaRequest` false.
fn parse_reference(raw: &[u8]) -> Option<Url> {
    if raw.iter().any(|&c| c < b' ' || c == 0x7f) {
        return None;
    }
    let mut url = Url::default();
    if raw == b"*" {
        url.path = b"*".to_vec();
        return Some(url);
    }
    let (scheme, mut rest) = get_scheme(raw)?;
    url.scheme = scheme.to_ascii_lowercase();

    if rest.last() == Some(&b'?') && rest.iter().filter(|&&c| c == b'?').count() == 1 {
        url.force_query = true;
        rest = &rest[..rest.len() - 1];
    } else if let Some(at) = find_byte(rest, b'?') {
        url.raw_query = rest[at + 1..].to_vec();
        rest = &rest[..at];
    }

    if !rest.starts_with(b"/") {
        if !url.scheme.is_empty() {
            // A rootless path after a scheme is opaque.
            url.opaque = rest.to_vec();
            return Some(url);
        }
        // A relative reference's first segment may not hold a colon.
        let segment = match find_byte(rest, b'/') {
            Some(at) => &rest[..at],
            None => rest,
        };
        if segment.contains(&b':') {
            return None;
        }
    }

    if (!url.scheme.is_empty() || !rest.starts_with(b"///")) && rest.starts_with(b"//") {
        let after = &rest[2..];
        let (authority, path) = match find_byte(after, b'/') {
            Some(at) => (&after[..at], &after[at..]),
            None => (after, &after[after.len()..]),
        };
        let (user, host) = parse_authority(&url.scheme, authority)?;
        url.user = user;
        url.host = host;
        rest = path;
    } else if !url.scheme.is_empty() && rest.starts_with(b"/") {
        url.omit_host = true;
    }
    url.set_path(rest)?;
    Some(url)
}

/// Go's `parseAuthority`.
fn parse_authority(scheme: &[u8], authority: &[u8]) -> Option<(Option<Userinfo>, Vec<u8>)> {
    let at = rfind_byte(authority, b'@');
    let host = match at {
        Some(at) => parse_host(scheme, &authority[at + 1..])?,
        None => parse_host(scheme, authority)?,
    };
    let Some(at) = at else {
        return Some((None, host));
    };
    let userinfo = &authority[..at];
    if !valid_userinfo(userinfo) {
        return None;
    }
    let user = match find_byte(userinfo, b':') {
        None => Userinfo {
            username: unescape(userinfo, ENCODE_USER_PASSWORD)?,
            password: Vec::new(),
            password_set: false,
        },
        Some(colon) => Userinfo {
            username: unescape(&userinfo[..colon], ENCODE_USER_PASSWORD)?,
            password: unescape(&userinfo[colon + 1..], ENCODE_USER_PASSWORD)?,
            password_set: true,
        },
    };
    Some((Some(user), host))
}

impl Url {
    /// Go's `setPath`: the raw form is kept only when the default escaping differs from it.
    fn set_path(&mut self, raw: &[u8]) -> Option<()> {
        let path = unescape(raw, ENCODE_PATH)?;
        self.raw_path = if escape(&path, ENCODE_PATH) == raw {
            Vec::new()
        } else {
            raw.to_vec()
        };
        self.path = path;
        Some(())
    }

    /// Go's `setFragment`.
    fn set_fragment(&mut self, raw: &[u8]) -> Option<()> {
        let fragment = unescape(raw, ENCODE_FRAGMENT)?;
        self.raw_fragment = if escape(&fragment, ENCODE_FRAGMENT) == raw {
            Vec::new()
        } else {
            raw.to_vec()
        };
        self.fragment = fragment;
        Some(())
    }

    /// Go's `EscapedPath`.
    fn escaped_path(&self) -> Vec<u8> {
        if !self.raw_path.is_empty()
            && valid_encoded(&self.raw_path, ENCODE_PATH)
            && unescape(&self.raw_path, ENCODE_PATH).as_deref() == Some(self.path.as_slice())
        {
            return self.raw_path.clone();
        }
        if self.path == b"*" {
            return b"*".to_vec();
        }
        escape(&self.path, ENCODE_PATH)
    }

    /// Go's `EscapedFragment`.
    fn escaped_fragment(&self) -> Vec<u8> {
        if !self.raw_fragment.is_empty()
            && valid_encoded(&self.raw_fragment, ENCODE_FRAGMENT)
            && unescape(&self.raw_fragment, ENCODE_FRAGMENT).as_deref() == Some(self.fragment.as_slice())
        {
            return self.raw_fragment.clone();
        }
        escape(&self.fragment, ENCODE_FRAGMENT)
    }

    /// Go's `(*URL).String()`.
    pub(super) fn to_go_string(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.scheme.is_empty() {
            out.extend_from_slice(&self.scheme);
            out.push(b':');
        }
        if !self.opaque.is_empty() {
            out.extend_from_slice(&self.opaque);
        } else {
            let no_authority = self.omit_host && self.host.is_empty() && self.user.is_none();
            if (!self.scheme.is_empty() || !self.host.is_empty() || self.user.is_some()) && !no_authority {
                if !self.host.is_empty() || !self.path.is_empty() || self.user.is_some() {
                    out.extend_from_slice(b"//");
                }
                if let Some(user) = &self.user {
                    out.extend(user.to_go_string());
                    out.push(b'@');
                }
                if !self.host.is_empty() {
                    out.extend(escape(&self.host, ENCODE_HOST));
                }
            }
            let escaped = self.escaped_path();
            let mut path = escaped.as_slice();
            if no_authority && path.starts_with(b"//") {
                // Keeps a path that starts with "//" from reading back as an authority.
                out.extend_from_slice(b"%2F");
                path = &path[1..];
            }
            if !path.is_empty() && path[0] != b'/' && !self.host.is_empty() {
                out.push(b'/');
            }
            if out.is_empty() {
                // A first segment holding a colon would read back as a scheme.
                let segment = match find_byte(path, b'/') {
                    Some(at) => &path[..at],
                    None => path,
                };
                if segment.contains(&b':') {
                    out.extend_from_slice(b"./");
                }
            }
            out.extend_from_slice(path);
        }
        if self.force_query || !self.raw_query.is_empty() {
            out.push(b'?');
            out.extend_from_slice(&self.raw_query);
        }
        if !self.fragment.is_empty() {
            out.push(b'#');
            out.extend(self.escaped_fragment());
        }
        out
    }
}

#[cfg(test)]
#[path = "url_tests.rs"]
mod tests;
