//! Go's `encoding/json` `Marshal` (Go 1.27, `encode.go`) for the lyrics model: struct fields in
//! declaration order under their JSON names, `omitempty` where Navidrome's tags have it, and
//! Go's string escaping with HTML escaping on.

use std::fmt::Write as _;

use super::go::decode_rune;
use super::{Agent, Cue, Line, Lyrics};

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Go's `appendString` with `escapeHTML`: `"` and `\` escaped, `\b`, `\f`, `\n`, `\r` and `\t`
/// short, every other control byte and `<`, `>`, `&` as `\u00xx`, U+2028 and U+2029 as their
/// escapes, everything else as is. Each invalid UTF-8 byte becomes a raw U+FFFD: Go 1.27's v1
/// encoder runs on its v2 one, which writes the character where older Go wrote its escape.
pub(super) fn push_string(out: &mut String, s: &[u8]) {
    out.push('"');
    let mut i = 0;
    while i < s.len() {
        let b = s[i];
        if b < 0x80 {
            match b {
                b'"' => out.push_str("\\\""),
                b'\\' => out.push_str("\\\\"),
                0x08 => out.push_str("\\b"),
                0x0c => out.push_str("\\f"),
                b'\n' => out.push_str("\\n"),
                b'\r' => out.push_str("\\r"),
                b'\t' => out.push_str("\\t"),
                0x00..=0x1f | b'<' | b'>' | b'&' => {
                    out.push_str("\\u00");
                    out.push(char::from(HEX[usize::from(b >> 4)]));
                    out.push(char::from(HEX[usize::from(b & 0x0f)]));
                }
                _ => out.push(char::from(b)),
            }
            i += 1;
            continue;
        }
        let (c, size) = decode_rune(&s[i..]);
        if c == '\u{2028}' || c == '\u{2029}' {
            out.push_str("\\u202");
            out.push(char::from(HEX[(u32::from(c) & 0x0f) as usize]));
        } else {
            out.push(c);
        }
        i += size;
    }
    out.push('"');
}

/// Go's encoding of an `int64` (or `int`).
pub(super) fn push_int(out: &mut String, v: i64) {
    write!(out, "{v}").expect("writing to a String cannot fail");
}

/// Writes one JSON object's fields, with the commas between them.
struct Object<'a> {
    out: &'a mut String,
    first: bool,
}

impl<'a> Object<'a> {
    fn open(out: &'a mut String) -> Self {
        out.push('{');
        Object { out, first: true }
    }

    fn key(&mut self, name: &str) -> &mut String {
        if !self.first {
            self.out.push(',');
        }
        self.first = false;
        self.out.push('"');
        self.out.push_str(name);
        self.out.push_str("\":");
        self.out
    }

    fn string(&mut self, name: &str, value: &[u8]) {
        push_string(self.key(name), value);
    }

    /// A string field tagged `omitempty`.
    fn string_omitempty(&mut self, name: &str, value: &[u8]) {
        if !value.is_empty() {
            self.string(name, value);
        }
    }

    fn int(&mut self, name: &str, value: i64) {
        push_int(self.key(name), value);
    }

    /// A `*int64` field tagged `omitempty`.
    fn int_omitempty(&mut self, name: &str, value: Option<i64>) {
        if let Some(value) = value {
            self.int(name, value);
        }
    }

    fn close(self) {
        self.out.push('}');
    }
}

fn push_array<T>(out: &mut String, items: &[T], push: impl Fn(&mut String, &T)) {
    out.push('[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push(out, item);
    }
    out.push(']');
}

fn push_cue(out: &mut String, cue: &Cue) {
    let mut o = Object::open(out);
    o.int_omitempty("start", cue.start);
    o.int_omitempty("end", cue.end);
    o.string("value", &cue.value);
    o.int("byteStart", cue.byte_start);
    o.int("byteEnd", cue.byte_end);
    o.string_omitempty("agentId", &cue.agent_id);
    o.close();
}

fn push_agent(out: &mut String, agent: &Agent) {
    let mut o = Object::open(out);
    o.string("id", &agent.id);
    o.string("role", &agent.role);
    o.string_omitempty("name", &agent.name);
    o.close();
}

fn push_line(out: &mut String, line: &Line) {
    let mut o = Object::open(out);
    o.int_omitempty("start", line.start);
    o.int_omitempty("end", line.end);
    o.string("value", &line.value);
    if !line.cue.is_empty() {
        push_array(o.key("cue"), &line.cue, push_cue);
    }
    o.close();
}

fn push_lyrics(out: &mut String, lyrics: &Lyrics) {
    let mut o = Object::open(out);
    o.string_omitempty("displayArtist", &lyrics.display_artist);
    o.string_omitempty("displayTitle", &lyrics.display_title);
    o.string_omitempty("kind", &lyrics.kind);
    o.string("lang", &lyrics.lang);
    if !lyrics.agents.is_empty() {
        push_array(o.key("agents"), &lyrics.agents, push_agent);
    }
    match &lyrics.line {
        Some(lines) => push_array(o.key("line"), lines, push_line),
        None => o.key("line").push_str("null"),
    }
    o.int_omitempty("offset", lyrics.offset);
    o.key("synced")
        .push_str(if lyrics.synced { "true" } else { "false" });
    o.close();
}

/// Navidrome's `LyricList.MarshalJSON`: `[]` when empty, else the marshaled array.
pub(super) fn push_list(out: &mut String, list: &[Lyrics]) {
    push_array(out, list, push_lyrics);
}
