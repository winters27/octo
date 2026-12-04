"""Writes the tag fixtures of Octo's reader tests: small files whose tags exercise Navidrome's
mappings (ID3v2 involved people, lyrics with and without a language, MP4 free-form atoms, ASF
attributes, Vorbis TRACK and DISC, ARTISTS, no album artist, WRITER alone) and an MPEG stream with
a VBRI header. The output is the same on every run.

Usage: python3 gen_t3_fixtures.py <output folder>
"""

import struct
import sys
from pathlib import Path

# ---------------------------------------------------------------------------------------------
# MPEG audio: MPEG-1 Layer III, 128 kbit/s, 44.1 kHz, joint stereo, no padding (417 bytes).

MPEG_HEADER = bytes([0xFF, 0xFB, 0x90, 0x40])
MPEG_FRAME_BYTES = 417


def mpeg_frames(count: int, first: bytes = b"") -> bytes:
    frames = bytearray()
    for index in range(count):
        body = first if index == 0 else b""
        frame = MPEG_HEADER + body
        frames += frame + bytes(MPEG_FRAME_BYTES - len(frame))
    return bytes(frames)


def vbri_frames(count: int) -> bytes:
    """A first frame holding a VBRI header at 32 bytes past the side information, then frames.
    The header claims ten times the frames written, so a length read from it shows."""
    stream_bytes = count * MPEG_FRAME_BYTES * 10
    vbri = b"VBRI" + struct.pack(">HHHIIHHHH", 1, 576, 75, stream_bytes, count * 10, 0, 1, 2, 1)
    side_info = bytes(32)
    return mpeg_frames(count, side_info + vbri)


# ---------------------------------------------------------------------------------------------
# ID3v2.


def synchsafe(n: int) -> bytes:
    return bytes([(n >> 21) & 0x7F, (n >> 14) & 0x7F, (n >> 7) & 0x7F, n & 0x7F])


def id3v24_frame(frame_id: str, body: bytes) -> bytes:
    return frame_id.encode("latin-1") + synchsafe(len(body)) + b"\x00\x00" + body


def id3v23_frame(frame_id: str, body: bytes) -> bytes:
    return frame_id.encode("latin-1") + struct.pack(">I", len(body)) + b"\x00\x00" + body


def id3_tag(version: int, frames: list[bytes]) -> bytes:
    body = b"".join(frames)
    return b"ID3" + bytes([version, 0, 0]) + synchsafe(len(body)) + body


def utf8_text(*values: str) -> bytes:
    """Encoding 3 (UTF-8); several values are NUL separated (ID3v2.4)."""
    return b"\x03" + b"\x00".join(v.encode("utf-8") for v in values)


def latin1_text(*values: str) -> bytes:
    return b"\x00" + b"\x00".join(v.encode("latin-1") for v in values)


def uslt(language: bytes, description: str, text: str) -> bytes:
    return b"\x03" + language + description.encode("utf-8") + b"\x00" + text.encode("utf-8")


def tipl_mp3() -> bytes:
    frames = [
        id3v24_frame("TIT2", utf8_text("Involved")),
        id3v24_frame("TPE1", utf8_text("Main Artist")),
        id3v24_frame("TALB", utf8_text("Credits Album")),
        id3v24_frame("TRCK", utf8_text("1/9")),
        id3v24_frame(
            "TIPL",
            utf8_text(
                "producer", "Pro Ducer",
                "engineer", "En Gineer",
                "mix", "Mix Er",
                "DJ-mix", "Dee Jay",
                "arranger", "Arr Anger",
            ),
        ),
        id3v24_frame("TMCL", utf8_text("guitar", "Gui Tarist", "bass", "Bass Ist")),
    ]
    return id3_tag(4, frames) + mpeg_frames(20)


def ipls_mp3() -> bytes:
    frames = [
        id3v23_frame("TIT2", latin1_text("Involved 2.3")),
        id3v23_frame("TPE1", latin1_text("Main Artist")),
        id3v23_frame("TALB", latin1_text("Credits Album")),
        id3v23_frame("IPLS", latin1_text("producer", "Pro Ducer", "guitar", "Gui Tarist") + b"\x00"),
    ]
    return id3_tag(3, frames) + mpeg_frames(20)


def uslt_mp3() -> bytes:
    frames = [
        id3v24_frame("TIT2", utf8_text("Lyrics Languages")),
        id3v24_frame("TPE1", utf8_text("Singer")),
        id3v24_frame("TALB", utf8_text("Lyrics Album")),
        id3v24_frame("USLT", uslt(b"\x00\x00\x00", "", "no language line one\nline two")),
        id3v24_frame("USLT", uslt(b"xxx", "", "[00:01.00]unknown language")),
        id3v24_frame("USLT", uslt(b"eng", "", "[00:02.00]english")),
    ]
    return id3_tag(4, frames) + mpeg_frames(20)


def vbri_mp3() -> bytes:
    frames = [
        id3v24_frame("TIT2", utf8_text("Variable")),
        id3v24_frame("TPE1", utf8_text("Encoder")),
    ]
    return id3_tag(4, frames) + vbri_frames(40)


# ---------------------------------------------------------------------------------------------
# FLAC with a Vorbis comment.


def flac(comments: list[tuple[str, str]]) -> bytes:
    sample_rate, channels, bits, samples = 44100, 2, 16, 44100 * 3
    info = struct.pack(">HH", 4096, 4096) + (0).to_bytes(3, "big") + (0).to_bytes(3, "big")
    packed = (sample_rate << 44) | ((channels - 1) << 41) | ((bits - 1) << 36) | samples
    info += packed.to_bytes(8, "big") + bytes(16)
    vendor = b"Octo test fixture"
    vc = struct.pack("<I", len(vendor)) + vendor + struct.pack("<I", len(comments))
    for key, value in comments:
        field = f"{key}={value}".encode("utf-8")
        vc += struct.pack("<I", len(field)) + field
    blocks = bytes([0x00]) + len(info).to_bytes(3, "big") + info
    blocks += bytes([0x84]) + len(vc).to_bytes(3, "big") + vc
    return b"fLaC" + blocks


def track_disc_flac() -> bytes:
    return flac([("TITLE", "Short Keys"), ("ARTIST", "Vorbis Artist"), ("ALBUM", "Vorbis Album"),
                 ("TRACK", "3"), ("DISC", "2"), ("DATE", "2001")])


def artists_flac() -> bytes:
    return flac([("TITLE", "Two Artists"), ("ARTIST", "First feat. Second"), ("ARTISTS", "First"),
                 ("ARTISTS", "Second"), ("ALBUM", "Shared Album"), ("ALBUMARTIST", "First"),
                 ("TRACKNUMBER", "4")])


def no_album_artist_flac() -> bytes:
    return flac([("TITLE", "Alone"), ("ARTIST", "Only Artist"), ("ALBUM", "Lonely Album"),
                 ("TRACKNUMBER", "5")])


def writer_flac() -> bytes:
    return flac([("TITLE", "Written"), ("ARTIST", "Performer"), ("ALBUM", "Writers Album"),
                 ("WRITER", "Song Writer")])


# ---------------------------------------------------------------------------------------------
# MP4 (M4A, AAC).


def atom(kind: bytes, body: bytes) -> bytes:
    return struct.pack(">I", 8 + len(body)) + kind + body


def full_atom(kind: bytes, version: int, flags: int, body: bytes) -> bytes:
    return atom(kind, bytes([version]) + flags.to_bytes(3, "big") + body)


def data_atom(kind: int, payload: bytes) -> bytes:
    return atom(b"data", struct.pack(">II", kind, 0) + payload)


def text_item(name: bytes, *values: str) -> bytes:
    return atom(name, b"".join(data_atom(1, v.encode("utf-8")) for v in values))


def free_form(name: str, *values: str) -> bytes:
    mean = full_atom(b"mean", 0, 0, b"com.apple.iTunes")
    label = full_atom(b"name", 0, 0, name.encode("utf-8"))
    return atom(b"----", mean + label + b"".join(data_atom(1, v.encode("utf-8")) for v in values))


def pair_item(name: bytes, number: int, total: int, trailing: bytes) -> bytes:
    return atom(name, data_atom(0, struct.pack(">HHH", 0, number, total) + trailing))


def esds() -> bytes:
    decoder_specific = bytes([0x05, 0x02, 0x12, 0x10])
    decoder_config = bytes([0x04, 0x11, 0x40, 0x15]) + (0).to_bytes(3, "big")
    decoder_config += struct.pack(">II", 128000, 128000) + decoder_specific
    sl_config = bytes([0x06, 0x01, 0x02])
    es = bytes([0x03, 3 + len(decoder_config) + len(sl_config)]) + struct.pack(">HB", 1, 0)
    es += decoder_config + sl_config
    return full_atom(b"esds", 0, 0, es)


def mp4a() -> bytes:
    body = bytes(6) + struct.pack(">H", 1) + bytes(8)
    body += struct.pack(">HHHH", 2, 16, 0, 0) + struct.pack(">I", 44100 << 16)
    return atom(b"mp4a", body + esds())


def freeform_m4a() -> bytes:
    ftyp = atom(b"ftyp", b"M4A " + struct.pack(">I", 0) + b"M4A mp42isom")
    mvhd = full_atom(b"mvhd", 0, 0, struct.pack(">IIII", 0, 0, 1000, 3000) + bytes(80))
    mdhd = full_atom(b"mdhd", 0, 0, struct.pack(">IIII", 0, 0, 44100, 44100 * 3) + struct.pack(">HH", 0x55C4, 0))
    hdlr = full_atom(b"hdlr", 0, 0, bytes(4) + b"soun" + bytes(12) + b"\x00")
    stsd = full_atom(b"stsd", 0, 0, struct.pack(">I", 1) + mp4a())
    stbl = atom(b"stbl", stsd)
    minf = atom(b"minf", stbl)
    mdia = atom(b"mdia", mdhd + hdlr + minf)
    trak = atom(b"trak", mdia)
    ilst = atom(
        b"ilst",
        text_item(b"\xa9nam", "Free Forms")
        + text_item(b"\xa9ART", "Atom Artist")
        + text_item(b"\xa9alb", "Atom Album")
        + pair_item(b"trkn", 2, 10, b"\x00\x00")
        + pair_item(b"disk", 1, 2, b"")
        + free_form("ARTISTS", "Atom Artist", "Guest")
        + free_form("MusicBrainz Album Id", "1b0e2c6a-0000-4000-8000-000000000001")
        + free_form("LABEL", "Free Label")
        + free_form("Custom Thing", "kept as is"),
    )
    meta_hdlr = full_atom(b"hdlr", 0, 0, bytes(4) + b"mdir" + b"appl" + bytes(8) + b"\x00")
    meta = full_atom(b"meta", 0, 0, meta_hdlr + ilst)
    udta = atom(b"udta", meta)
    moov = atom(b"moov", mvhd + trak + udta)
    mdat = atom(b"mdat", bytes(2048))
    return ftyp + moov + mdat


# ---------------------------------------------------------------------------------------------
# ASF (WMA).


def guid(text: str) -> bytes:
    a, b, c, d, e = text.split("-")
    return (
        int(a, 16).to_bytes(4, "little")
        + int(b, 16).to_bytes(2, "little")
        + int(c, 16).to_bytes(2, "little")
        + bytes.fromhex(d)
        + bytes.fromhex(e)
    )


HEADER = guid("75B22630-668E-11CF-A6D9-00AA0062CE6C")
FILE_PROPERTIES = guid("8CABDCA1-A947-11CF-8EE4-00C00C205365")
STREAM_PROPERTIES = guid("B7DC0791-A9B7-11CF-8EE6-00C00C205365")
CONTENT_DESCRIPTION = guid("75B22633-668E-11CF-A6D9-00AA0062CE6C")
EXTENDED_CONTENT = guid("D2D0A440-E307-11D2-97F0-00A0C95EA850")
DATA = guid("75B22636-668E-11CF-A6D9-00AA0062CE6C")
AUDIO_MEDIA = guid("F8699E40-5B4D-11CF-A8FD-00805F5C442B")
NO_ERROR_CORRECTION = guid("20FB5700-5B55-11CF-A8FD-00805F5C442B")
FILE_ID = guid("0C0A0B0D-0001-4000-8000-0000000000AA")


def asf_object(kind: bytes, body: bytes) -> bytes:
    return kind + struct.pack("<Q", 24 + len(body)) + body


def utf16(text: str) -> bytes:
    return (text + "\x00").encode("utf-16-le")


def descriptor(name: str, kind: int, value: bytes) -> bytes:
    label = utf16(name)
    return struct.pack("<H", len(label)) + label + struct.pack("<HH", kind, len(value)) + value


def attributes_wma() -> bytes:
    file_properties = asf_object(
        FILE_PROPERTIES,
        FILE_ID
        + struct.pack("<QQQQQQI", 0, 0, 0, 30_000_000 + 3_000 * 10_000, 30_000_000, 3_000, 2)
        + struct.pack("<III", 3200, 3200, 128_000),
    )
    wave_format = struct.pack("<HHIIHHH", 0x161, 2, 44100, 16000, 2973, 16, 10) + bytes(10)
    stream_properties = asf_object(
        STREAM_PROPERTIES,
        AUDIO_MEDIA + NO_ERROR_CORRECTION + struct.pack("<QIIHI", 0, len(wave_format), 0, 1, 0) + wave_format,
    )
    title, author = utf16("Attributes"), utf16("Wma Artist")
    copyright_text, description, rating = utf16(""), utf16(""), utf16("")
    content = asf_object(
        CONTENT_DESCRIPTION,
        struct.pack("<HHHHH", len(title), len(author), len(copyright_text), len(description), len(rating))
        + title + author + copyright_text + description + rating,
    )
    descriptors = [
        descriptor("WM/AlbumTitle", 0, utf16("Wma Album")),
        descriptor("WM/AlbumArtist", 0, utf16("Wma Album Artist")),
        descriptor("WM/TrackNumber", 3, struct.pack("<I", 7)),
        descriptor("WM/PartOfSet", 0, utf16("1/2")),
        descriptor("WM/Composer", 0, utf16("Wma Composer")),
        descriptor("WM/Year", 0, utf16("2003")),
        descriptor("WM/Genre", 0, utf16("Ambient")),
        descriptor("MusicBrainz/Track Id", 0, utf16("2c3d4e5f-0000-4000-8000-000000000002")),
        descriptor("WM/IsCompilation", 2, struct.pack("<I", 1)),
        descriptor("Custom Attribute", 0, utf16("kept as is")),
    ]
    extended = asf_object(EXTENDED_CONTENT, struct.pack("<H", len(descriptors)) + b"".join(descriptors))
    children = file_properties + stream_properties + content + extended
    header = HEADER + struct.pack("<QIBB", 30 + len(children), 4, 1, 2) + children
    data = DATA + struct.pack("<Q", 50) + FILE_ID + struct.pack("<QBB", 0, 1, 1)
    return header + data


# ---------------------------------------------------------------------------------------------

FIXTURES = {
    "tipl.mp3": tipl_mp3,
    "ipls.mp3": ipls_mp3,
    "uslt.mp3": uslt_mp3,
    "vbri.mp3": vbri_mp3,
    "track-disc.flac": track_disc_flac,
    "artists.flac": artists_flac,
    "no-album-artist.flac": no_album_artist_flac,
    "writer.flac": writer_flac,
    "freeform.m4a": freeform_m4a,
    "attributes.wma": attributes_wma,
}


def main() -> None:
    out = Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)
    for name, make in FIXTURES.items():
        (out / name).write_bytes(make())


if __name__ == "__main__":
    main()
