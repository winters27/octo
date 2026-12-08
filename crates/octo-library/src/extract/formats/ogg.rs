//! TagLib's Ogg readers as reading needs them: `Ogg::PageHeader`, `Ogg::Page` and the packet
//! assembly of `Ogg::File` (one logical stream, pages of other streams skipped), then the
//! Vorbis, Ogg FLAC, Speex and Opus files with their audio properties.

use super::flac;
use super::stream::{BUFFER_SIZE, Res, Stream};
use super::tag::Tag;
use super::tagutils;
use super::tstring::TStr;
use super::xiph::XiphComment;
use super::{Audio, Opened, TaglibFormat, bytes};

const OGG_ID: &[u8] = b"OggS";
/// The Vorbis identification header's start.
const VORBIS_ID: &[u8] = b"\x01vorbis";
/// The Vorbis comment header's start.
const VORBIS_COMMENT_ID: &[u8] = b"\x03vorbis";

/// `Ogg::PageHeader`.
#[derive(Clone, Debug, Default)]
struct PageHeader {
    valid: bool,
    packet_sizes: Vec<i32>,
    first_packet_continued: bool,
    last_packet_completed: bool,
    first_page_of_stream: bool,
    last_page_of_stream: bool,
    granule_position: i64,
    serial: u32,
    size: i32,
    data_size: i32,
}

impl PageHeader {
    /// `PageHeader(file, offset)`: 27 bytes that start with `OggS`, then at least one lacing
    /// value. Lacing values under 255 end a packet; a page whose last value is 255 ends with
    /// a packet that continues on the next page.
    fn read(s: &mut Stream<'_>, offset: i64) -> Res<PageHeader> {
        let mut header = PageHeader::default();
        if offset < 0 {
            return Ok(header);
        }
        s.seek_to(offset);
        let data = s.read_block(27)?;
        if data.len() != 27 || !bytes::starts_with(&data, OGG_ID) {
            return Ok(header);
        }
        let flags = data[5];
        header.first_packet_continued = flags & 1 != 0;
        header.first_page_of_stream = flags & 2 != 0;
        header.last_page_of_stream = flags & 4 != 0;
        header.granule_position = bytes::to_i64(&data, 6, false);
        header.serial = bytes::to_u32(&data, 14, false);
        let segment_count = usize::from(data[26]);
        let segments = s.read_block(segment_count)?;
        if segment_count < 1 || segments.len() != segment_count {
            return Ok(header);
        }
        header.size = 27 + segment_count as i32;
        let mut packet_size: i32 = 0;
        for &segment in &segments {
            header.data_size += i32::from(segment);
            packet_size += i32::from(segment);
            if segment < 255 {
                header.packet_sizes.push(packet_size);
                packet_size = 0;
            }
        }
        if packet_size > 0 {
            header.packet_sizes.push(packet_size);
            header.last_packet_completed = false;
        } else {
            header.last_packet_completed = true;
        }
        header.valid = true;
        Ok(header)
    }
}

/// `Ogg::Page` read from the file.
#[derive(Clone, Debug)]
struct Page {
    offset: i64,
    header: PageHeader,
    first_packet_index: i32,
}

impl Page {
    fn read(s: &mut Stream<'_>, offset: i64) -> Res<Page> {
        Ok(Page {
            offset,
            header: PageHeader::read(s, offset)?,
            first_packet_index: -1,
        })
    }

    fn packet_count(&self) -> u32 {
        self.header.packet_sizes.len() as u32
    }

    /// `Page::size`.
    fn size(&self) -> i32 {
        self.header.size + self.header.data_size
    }

    /// `containsPacket(index) != DoesNotContainPacket`.
    fn contains_packet(&self, index: u32) -> bool {
        let index = index as i32;
        let last = (self.first_packet_index as u32)
            .wrapping_add(self.packet_count())
            .wrapping_sub(1) as i32;
        !(index < self.first_packet_index || index > last)
    }

    /// `nextPacketIndex`: the first packet index of the page after this one.
    fn next_packet_index(&self) -> u32 {
        let next = (self.first_packet_index as u32).wrapping_add(self.packet_count());
        if self.header.last_packet_completed {
            next
        } else {
            next.wrapping_sub(1)
        }
    }

    /// `Page::packets`: read from the file on every call, each packet as many bytes as are
    /// left when the file ends early.
    fn packets(&self, s: &mut Stream<'_>) -> Res<Vec<Vec<u8>>> {
        let mut packets = Vec::new();
        if self.header.valid {
            s.seek_to(self.offset + i64::from(self.header.size));
            for &size in &self.header.packet_sizes {
                packets.push(s.read_block(usize::try_from(size).unwrap_or(0))?);
            }
        }
        Ok(packets)
    }
}

/// `Ogg::File`'s page index.
struct OggFile {
    pages: Vec<Page>,
    current_page_offset: i64,
    serial: u32,
    serial_set: bool,
}

impl OggFile {
    fn new() -> OggFile {
        OggFile {
            pages: Vec::new(),
            current_page_offset: -1,
            serial: 0,
            serial_set: false,
        }
    }

    /// `selectStream`: among the beginning-of-stream pages at the start, lock onto the first
    /// whose first packet starts with `magic`.
    fn select_stream(&mut self, s: &mut Stream<'_>, magic: &[u8]) -> Res<bool> {
        let mut offset = s.find(OGG_ID, 0, &[])?;
        if offset < 0 {
            return Ok(false);
        }
        loop {
            let page = Page::read(s, offset)?;
            if !page.header.valid || !page.header.first_page_of_stream {
                return Ok(false);
            }
            let packets = page.packets(s)?;
            if packets.first().is_some_and(|p| bytes::starts_with(p, magic)) {
                self.serial = page.header.serial;
                self.serial_set = true;
                return Ok(true);
            }
            offset += i64::from(page.size());
        }
    }

    /// `readPages(i, maxSize)`: index pages of the stream until packet `i` is covered. With a
    /// size limit, the parts of packet `i` read so far must stay within it.
    fn read_pages(&mut self, s: &mut Stream<'_>, i: u32, max_size: u32) -> Res<bool> {
        let limit = max_size != u32::MAX;
        let mut packet_size: u32 = 0;
        let mut add_part = |page: &Page, s: &mut Stream<'_>| -> Res<bool> {
            if !page.contains_packet(i) {
                return Ok(true);
            }
            let packets = page.packets(s)?;
            let part_index = i.wrapping_sub(page.first_packet_index as u32) as usize;
            let Some(part) = packets.get(part_index) else {
                return Ok(false);
            };
            let part_size = part.len() as u32;
            if part_size > max_size.wrapping_sub(packet_size) {
                return Ok(false);
            }
            packet_size = packet_size.wrapping_add(part_size);
            Ok(true)
        };
        if limit {
            for page in &self.pages {
                if !add_part(page, s)? {
                    return Ok(false);
                }
            }
        }
        loop {
            if let Some(page) = self.pages.last() {
                if page.next_packet_index() > i {
                    return Ok(true);
                }
                if page.header.last_page_of_stream {
                    return Ok(false);
                }
            }
            if self.current_page_offset < 0 {
                self.current_page_offset = s.find(OGG_ID, 0, &[])?;
                if self.current_page_offset < 0 {
                    return Ok(false);
                }
            }
            let mut next = loop {
                let page = Page::read(s, self.current_page_offset)?;
                if !page.header.valid {
                    return Ok(false);
                }
                self.current_page_offset += i64::from(page.size());
                if !self.serial_set {
                    self.serial = page.header.serial;
                    self.serial_set = true;
                }
                if page.header.serial == self.serial {
                    break page;
                }
            };
            let index = self.pages.last().map_or(0, Page::next_packet_index);
            next.first_packet_index = index as i32;
            if limit && !add_part(&next, s)? {
                return Ok(false);
            }
            self.pages.push(next);
        }
    }

    /// `packet(i, maxSize)`: packet `i` put together from the pages it spans; empty when it
    /// cannot be found or would pass `max_size`.
    fn packet(&mut self, s: &mut Stream<'_>, i: u32, max_size: u32) -> Res<Vec<u8>> {
        if !self.read_pages(s, i, max_size)? {
            return Ok(Vec::new());
        }
        let Some(mut at) = self.pages.iter().position(|page| page.contains_packet(i)) else {
            return Ok(Vec::new());
        };
        let page = &self.pages[at];
        let index = i.wrapping_sub(page.first_packet_index as u32) as usize;
        let mut packet = page.packets(s)?.into_iter().nth(index).unwrap_or_default();
        while self.pages[at].next_packet_index() <= i {
            at += 1;
            let Some(page) = self.pages.get(at) else {
                break;
            };
            let part = page.packets(s)?.into_iter().next().unwrap_or_default();
            if part.len() as u32 > max_size.wrapping_sub(packet.len() as u32) {
                return Ok(Vec::new());
            }
            packet.extend_from_slice(&part);
        }
        Ok(packet)
    }

    fn packet_any(&mut self, s: &mut Stream<'_>, i: u32) -> Res<Vec<u8>> {
        self.packet(s, i, u32::MAX)
    }
}

/// `firstPageHeader` and `lastPageHeader`: the granule positions of the pages at the first
/// and the last `OggS`, when both pages are valid.
fn first_and_last_granules(s: &mut Stream<'_>) -> Res<Option<(i64, i64)>> {
    let first_offset = s.find(OGG_ID, 0, &[])?;
    let first = if first_offset < 0 {
        None
    } else {
        Some(PageHeader::read(s, first_offset)?)
    };
    let last_offset = s.rfind(OGG_ID, 0, &[])?;
    let last = if last_offset < 0 {
        None
    } else {
        Some(PageHeader::read(s, last_offset)?)
    };
    match (first, last) {
        (Some(first), Some(last)) if first.valid && last.valid => {
            Ok(Some((first.granule_position, last.granule_position)))
        }
        _ => Ok(None),
    }
}

/// The length and bitrate the Ogg readers share: frames over the rate in ms, and the file less
/// its first `header_packets` packets over that length. Both stay 0 when they would not fit an
/// `int`.
fn length_and_bitrate(
    file: &mut OggFile,
    s: &mut Stream<'_>,
    frame_count: i64,
    rate: f64,
    header_packets: u32,
) -> Res<(i32, i32)> {
    let length = frame_count as f64 * 1000.0 / rate;
    let mut stream_length = s.length();
    for i in 0..header_packets {
        stream_length -= file.packet_any(s, i)?.len() as i64;
    }
    if length > 0.0 && length < f64::from(i32::MAX) {
        let bitrate = stream_length as f64 * 8.0 / length;
        let bitrate = if (0.0..f64::from(i32::MAX)).contains(&bitrate) {
            (bitrate + 0.5) as i32
        } else {
            0
        };
        return Ok(((length + 0.5) as i32, bitrate));
    }
    Ok((0, 0))
}

fn empty_audio() -> Audio {
    Audio {
        length_ms: 0,
        channels: 0,
        sample_rate: 0,
        bitrate: 0,
        bits_per_sample: 0,
        codec: TStr::new(),
        pictures: 0,
    }
}

fn opened(s: &mut Stream<'_>, format: TaglibFormat, comment: &XiphComment, mut audio: Audio) -> Opened {
    audio.pictures = comment.pictures();
    for mark in comment.picture_marks() {
        s.push_mark(*mark);
    }
    Opened {
        format,
        tags: comment.properties().rows(),
        raw: None,
        audio: Some(audio),
    }
}

/// `Utils::readHeader(stream, bufferSize(), false)` holds `OggS` and `id`.
fn header_has(s: &mut Stream<'_>, id: &[u8]) -> Res<bool> {
    let (buffer, _) = tagutils::read_header(s, BUFFER_SIZE, false)?;
    Ok(bytes::find(&buffer, OGG_ID, 0, 1) >= 0 && bytes::find(&buffer, id, 0, 1) >= 0)
}

pub(crate) fn vorbis_supported(s: &mut Stream<'_>) -> Res<bool> {
    header_has(s, VORBIS_ID)
}

pub(crate) fn flac_supported(s: &mut Stream<'_>) -> Res<bool> {
    header_has(s, b"fLaC")
}

pub(crate) fn speex_supported(s: &mut Stream<'_>) -> Res<bool> {
    header_has(s, b"Speex   ")
}

pub(crate) fn opus_supported(s: &mut Stream<'_>) -> Res<bool> {
    header_has(s, b"OpusHead")
}

/// `Vorbis::File`: the Vorbis stream of a multiplexed file when there is one; packet 1 must be
/// the comment header.
pub(crate) fn open_vorbis(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let mut file = OggFile::new();
    file.select_stream(s, VORBIS_ID)?;
    let comment_header = file.packet_any(s, 1)?;
    if bytes::mid(&comment_header, 0, 7) != VORBIS_COMMENT_ID {
        return Ok(None);
    }
    let comment = XiphComment::parse(bytes::mid(&comment_header, 7, usize::MAX));
    let audio = vorbis_audio(&mut file, s)?;
    Ok(Some(opened(s, TaglibFormat::OggVorbis, &comment, audio)))
}

/// `Vorbis::Properties`: the identification header, then the length from the granule
/// positions, with the nominal bitrate when no bitrate came of them.
fn vorbis_audio(file: &mut OggFile, s: &mut Stream<'_>) -> Res<Audio> {
    let mut audio = empty_audio();
    let data = file.packet_any(s, 0)?;
    if data.len() < 28 || bytes::mid(&data, 0, 7) != VORBIS_ID {
        return Ok(audio);
    }
    audio.channels = i32::from(data[11]);
    audio.sample_rate = bytes::to_u32(&data, 12, false) as i32;
    let bitrate_nominal = bytes::to_u32(&data, 20, false) as i32;
    if let Some((start, end)) = first_and_last_granules(s)?
        && start >= 0
        && end >= 0
        && audio.sample_rate > 0
        && end - start > 0
    {
        (audio.length_ms, audio.bitrate) =
            length_and_bitrate(file, s, end - start, f64::from(audio.sample_rate), 3)?;
    }
    if audio.bitrate == 0 && bitrate_nominal > 0 {
        audio.bitrate = (f64::from(bitrate_nominal) / 1000.0 + 0.5) as i32;
    }
    Ok(audio)
}

/// `Opus::File`: packet 0 starts with `OpusHead`, packet 1 with `OpusTags`.
pub(crate) fn open_opus(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let mut file = OggFile::new();
    let head = file.packet_any(s, 0)?;
    if !bytes::starts_with(&head, b"OpusHead") {
        return Ok(None);
    }
    let tags = file.packet_any(s, 1)?;
    if !bytes::starts_with(&tags, b"OpusTags") {
        return Ok(None);
    }
    let comment = XiphComment::parse(bytes::mid(&tags, 8, usize::MAX));

    // `Opus::Properties`: 48 kHz always; the length counts from the granule positions less
    // the pre-skip.
    let mut audio = empty_audio();
    let data = file.packet_any(s, 0)?;
    audio.sample_rate = 48000;
    audio.channels = i32::from(bytes::at(&data, 9));
    let pre_skip = bytes::to_u16(&data, 10, false);
    if let Some((start, end)) = first_and_last_granules(s)?
        && start >= 0
        && end >= 0
    {
        let frame_count = end - start - i64::from(pre_skip);
        if frame_count > 0 {
            (audio.length_ms, audio.bitrate) = length_and_bitrate(&mut file, s, frame_count, 48000.0, 2)?;
        }
    }
    Ok(Some(opened(s, TaglibFormat::OggOpus, &comment, audio)))
}

/// `Speex::File`: packet 0 starts with `Speex   `; packet 1 is the comment as it is.
pub(crate) fn open_speex(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let mut file = OggFile::new();
    let head = file.packet_any(s, 0)?;
    if !bytes::starts_with(&head, b"Speex   ") {
        return Ok(None);
    }
    let comment = XiphComment::parse(&file.packet_any(s, 1)?);

    // `Speex::Properties`: the header's fields, the length from the granule positions, and
    // the nominal bitrate when no bitrate came of them.
    let mut audio = empty_audio();
    let data = file.packet_any(s, 0)?;
    if data.len() >= 64 {
        audio.sample_rate = bytes::to_u32(&data, 36, false) as i32;
        audio.channels = bytes::to_u32(&data, 48, false) as i32;
        let bitrate_nominal = bytes::to_u32(&data, 52, false) as i32;
        if let Some((start, end)) = first_and_last_granules(s)?
            && start >= 0
            && end >= 0
            && audio.sample_rate > 0
            && end - start > 0
        {
            (audio.length_ms, audio.bitrate) =
                length_and_bitrate(&mut file, s, end - start, f64::from(audio.sample_rate), 2)?;
        }
        if audio.bitrate == 0 && bitrate_nominal > 0 {
            audio.bitrate = (f64::from(bitrate_nominal) / 1000.0 + 0.5) as i32;
        }
    }
    Ok(Some(opened(s, TaglibFormat::OggSpeex, &comment, audio)))
}

/// `MAX_OGG_FLAC_METADATA_BLOCK_COUNT`.
const MAX_OGG_FLAC_BLOCK_COUNT: i32 = 1024;
/// `MAX_OGG_FLAC_METADATA_PACKET_SIZE`: a 24-bit block, the 13 mapping bytes and the 4-byte
/// block header.
const MAX_OGG_FLAC_PACKET_SIZE: u32 = (1 << 24) + 17;

/// What `Ogg::FLAC::File::scan` keeps.
struct OggFlacScan {
    stream_info: Vec<u8>,
    xiph_comment: Option<Vec<u8>>,
    overhead: i64,
}

/// `Ogg::FLAC::File::scan`: the STREAMINFO block first, in the FLAC 1.1.2 mapping packet or
/// after a bare `fLaC` packet, then one block a packet until the last-block flag or a frame
/// sync. `None` when the file is not valid.
fn ogg_flac_scan(file: &mut OggFile, s: &mut Stream<'_>) -> Res<Option<OggFlacScan>> {
    let mut ipacket: i32 = 0;
    let mut block_count: i32 = 1;
    let mut overhead: i64 = 0;
    let mut metadata = file.packet(s, ipacket as u32, MAX_OGG_FLAC_PACKET_SIZE)?;
    if metadata.is_empty() {
        return Ok(None);
    }
    if !bytes::starts_with(&metadata, b"fLaC") {
        if metadata.len() < 13 || metadata[0] != 0x7f || bytes::mid(&metadata, 1, 4) != b"FLAC" {
            return Ok(None);
        }
        // TagLib rejects only a header whose major version is not 1 and whose minor version
        // is not 0 at once.
        if metadata[5] != 1 && metadata[6] != 0 {
            return Ok(None);
        }
        if bytes::mid(&metadata, 9, 4) != b"fLaC" {
            return Ok(None);
        }
        metadata = bytes::mid(&metadata, 13, usize::MAX).to_vec();
    } else {
        ipacket += 1;
        metadata = file.packet(s, ipacket as u32, MAX_OGG_FLAC_PACKET_SIZE)?;
    }
    let header = bytes::mid(&metadata, 0, 4);
    if header.len() != 4 {
        return Ok(None);
    }
    let mut block_type = header[0] & 0x7f;
    let mut last_block = header[0] & 0x80 != 0;
    let mut length = bytes::to_u32_len(header, 1, 3, true);
    overhead += i64::from(length);
    if block_type != 0 {
        return Ok(None);
    }
    let stream_info = bytes::mid(&metadata, 4, length as usize).to_vec();
    let mut xiph_comment = None;
    while !last_block {
        if block_count >= MAX_OGG_FLAC_BLOCK_COUNT {
            return Ok(None);
        }
        block_count += 1;
        ipacket += 1;
        metadata = file.packet(s, ipacket as u32, MAX_OGG_FLAC_PACKET_SIZE)?;
        let header = bytes::mid(&metadata, 0, 4);
        if header.len() != 4 {
            return Ok(None);
        }
        if header[0] == 0xff && header[1] == 0xf8 {
            break;
        }
        block_type = header[0] & 0x7f;
        last_block = header[0] & 0x80 != 0;
        length = bytes::to_u32_len(header, 1, 3, true);
        overhead += i64::from(length);
        if block_type == 4 {
            // A later VORBIS_COMMENT block replaces an earlier one.
            xiph_comment = Some(bytes::mid(&metadata, 4, length as usize).to_vec());
        }
    }
    Ok(Some(OggFlacScan {
        stream_info,
        xiph_comment,
        overhead,
    }))
}

/// `Ogg::FLAC::File`: its audio properties are `FLAC::Properties`, so go-taglib reports their
/// bits per sample.
pub(crate) fn open_flac(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let mut file = OggFile::new();
    let Some(found) = ogg_flac_scan(&mut file, s)? else {
        return Ok(None);
    };
    let comment = match &found.xiph_comment {
        Some(data) => XiphComment::parse(data),
        None => XiphComment::new(),
    };
    let audio = flac::stream_info_audio(&found.stream_info, s.length() - found.overhead);
    Ok(Some(opened(s, TaglibFormat::OggFlac, &comment, audio)))
}
