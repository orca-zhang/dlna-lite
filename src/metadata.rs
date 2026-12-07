use crate::{Media, MediaDetails, catalog::media_mime};
use lofty::{
    config::ParseOptions,
    file::{AudioFile, TaggedFile, TaggedFileExt},
    probe::Probe,
    tag::Accessor,
};
use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const SIGNATURE_BYTES: usize = 4096;
const JPEG_SIGNATURE_BYTES: usize = 512;
const METADATA_BYTES: u64 = 512 * 1024;
const MATROSKA_HEADER_BYTES: usize = 128 * 1024;
const ASF_HEADER: &[u8; 16] = b"\x30\x26\xb2\x75\x8e\x66\xcf\x11\xa6\xd9\x00\xaa\x00\x62\xce\x6c";
pub(crate) const DETECTOR_VERSION: &str = "media-signatures-1";

pub(crate) fn timestamp(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or_else(
        |elapsed| -(elapsed.duration().as_secs().min(i64::MAX as u64) as i64),
        |elapsed| elapsed.as_secs().min(i64::MAX as u64) as i64,
    )
}

pub(crate) fn inspect(
    file: &mut File,
    path: &Path,
    size: u64,
    modified: SystemTime,
) -> io::Result<Option<Media>> {
    let likely_jpeg = path.extension().is_some_and(|ext| {
        ["jpg", "jpeg"]
            .iter()
            .any(|hint| ext.eq_ignore_ascii_case(hint))
    });
    let first_read = if likely_jpeg {
        JPEG_SIGNATURE_BYTES
    } else {
        SIGNATURE_BYTES
    };
    let mut head = Vec::with_capacity(first_read);
    file.take(first_read as u64).read_to_end(&mut head)?;
    if first_read < SIGNATURE_BYTES
        && head.len() == first_read
        && (!head.starts_with(b"\xff\xd8\xff") || head[4] == 0x47)
    {
        // An extension only chooses the first read size. Keep the full probe for other signatures.
        file.take((SIGNATURE_BYTES - first_read) as u64)
            .read_to_end(&mut head)?;
    }
    let Some(mut mime) = detect(&head, path, size) else {
        return Ok(None);
    };
    let mut details = MediaDetails::default();
    let mut title = None;
    let mut budget = Budget {
        file,
        remaining: METADATA_BYTES,
    };
    if mime.starts_with("image/") {
        details = image_details(&mime, &mut head, size, &mut budget)?;
    } else {
        if mime == "video/x-ms-wmv" {
            if let Ok((duration, audio_only)) =
                asf_details(&mut SampleReader::new(&mut budget, &head, size), size)
            {
                details.duration_ms = duration;
                if audio_only {
                    mime = "audio/x-ms-wma".into();
                }
            }
        } else if matches!(
            mime.as_str(),
            "video/mp4" | "video/quicktime" | "audio/mp4" | "audio/x-m4a" | "video/x-m4v"
        ) {
            // Box reads are short and seek explicitly. Avoid filling a new buffer at every box.
            if let Ok((duration, dimensions, audio_only)) = mp4_details(&mut budget, size) {
                details.duration_ms = duration;
                details.resolution = dimensions;
                if audio_only {
                    mime = "audio/mp4".into();
                }
            }
        } else if matches!(
            mime.as_str(),
            "video/x-matroska" | "video/webm" | "audio/x-matroska" | "audio/webm"
        ) {
            let mut limit = SIGNATURE_BYTES;
            let (duration, dimensions, audio_only) = loop {
                let (movie, reached_cluster) = matroska_details(&head);
                if reached_cluster || head.len() < limit || limit == MATROSKA_HEADER_BYTES {
                    break movie;
                }
                // The file is positioned after the sample. Grow it without rereading earlier bytes.
                let next_limit = (limit * 2).min(MATROSKA_HEADER_BYTES);
                (&mut budget)
                    .take((next_limit - limit) as u64)
                    .read_to_end(&mut head)?;
                limit = next_limit;
            };
            details.duration_ms = duration;
            details.resolution = dimensions;
            if audio_only {
                mime = if mime.ends_with("webm") {
                    "audio/webm"
                } else {
                    "audio/x-matroska"
                }
                .into();
            }
        }
        if mime.starts_with("audio/") && mime != "audio/x-ms-wma" {
            let audio = if mime == "audio/mpeg" {
                probe_audio(SampleReader::new(budget, &head, size))
            } else {
                budget.seek(SeekFrom::Start(0))?;
                probe_audio(BufReader::new(budget))
            };
            if let Some(audio) = audio {
                let elapsed = audio.properties().duration().as_millis();
                if elapsed > 0 {
                    details.duration_ms = u64::try_from(elapsed).ok().or(details.duration_ms);
                }
                if let Some(tag) = audio.primary_tag().or_else(|| audio.first_tag()) {
                    title = tag.title().and_then(|value| tag_text(&value));
                    details.artist = tag.artist().and_then(|value| tag_text(&value));
                    details.album = tag.album().and_then(|value| tag_text(&value));
                }
            }
        }
    }
    let title = title.unwrap_or_else(|| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });
    Ok(Some(Media {
        id: 0,
        title,
        mime,
        size,
        modified_unix: timestamp(modified),
        details,
    }))
}

type PhotoHeader = (Option<(u32, u32)>, Option<exif::Exif>);

fn image_details(
    mime: &str,
    head: &mut Vec<u8>,
    size: u64,
    budget: &mut Budget<'_>,
) -> io::Result<MediaDetails> {
    let mut header = if mime == "image/jpeg" && head.starts_with(b"\xff\xd8\xff") {
        jpeg_header(&mut SampleReader::new(&mut *budget, head, size), size).unwrap_or_default()
    } else {
        PhotoHeader::default()
    };
    if header.0.is_none() && matches!(mime, "image/jpeg" | "image/png") {
        if mime == "image/jpeg" && head.len() < SIGNATURE_BYTES {
            budget.seek(SeekFrom::Start(head.len() as u64))?;
            (&mut *budget)
                .take((SIGNATURE_BYTES - head.len()) as u64)
                .read_to_end(head)?;
        }
        header.0 = imagesize::blob_size(head)
            .ok()
            .and_then(|image| resolution(image.width, image.height));
    }
    let read_exif = header.1.is_none()
        && (mime == "image/tiff" || head.windows(6).any(|bytes| bytes == b"Exif\0\0"));
    if header.0.is_none() || read_exif {
        let mut reader = BufReader::new(budget);
        if header.0.is_none() {
            reader.seek(SeekFrom::Start(0))?;
            header.0 = imagesize::reader_size(&mut reader)
                .ok()
                .and_then(|image| resolution(image.width, image.height));
        }
        if read_exif {
            reader.seek(SeekFrom::Start(0))?;
            header.1 = exif::Reader::new().read_from_container(&mut reader).ok();
        }
    }
    let (mut resolution, exif) = header;
    let date_taken = exif.and_then(|exif| {
        let field = |tag| exif.get_field(tag, exif::In::PRIMARY);
        if field(exif::Tag::Orientation)
            .and_then(|f| f.value.get_uint(0))
            .is_some_and(|value| (5..=8).contains(&value))
        {
            resolution = resolution.map(|(w, h)| (h, w));
        }
        let entry = field(exif::Tag::DateTimeOriginal).or_else(|| field(exif::Tag::DateTime))?;
        let exif::Value::Ascii(values) = &entry.value else {
            return None;
        };
        let d = exif::DateTime::from_ascii(values.first()?).ok()?;
        Some(format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            d.year, d.month, d.day, d.hour, d.minute, d.second
        ))
    });
    Ok(MediaDetails {
        resolution,
        date_taken,
        ..Default::default()
    })
}

fn jpeg_header(reader: &mut (impl Read + Seek), size: u64) -> io::Result<PhotoHeader> {
    let mut dimensions = None;
    let mut exif = None;
    reader.seek(SeekFrom::Start(2))?;
    // JPEG dimensions and EXIF are in marker segments before compressed image data.
    for _ in 0..512 {
        let mut marker = [0; 2];
        reader.read_exact(&mut marker)?;
        if marker[0] != 0xff {
            return Err(io::ErrorKind::InvalidData.into());
        }
        while marker[1] == 0xff {
            reader.read_exact(&mut marker[1..])?;
        }
        match marker[1] {
            0xda | 0xd9 => break,
            0x01 | 0xd0..=0xd7 => continue,
            0x00 | 0xd8 => return Err(io::ErrorKind::InvalidData.into()),
            _ => (),
        }
        let mut length = [0; 2];
        reader.read_exact(&mut length)?;
        let length = u16::from_be_bytes(length)
            .checked_sub(2)
            .ok_or(io::ErrorKind::InvalidData)?;
        let end = reader
            .stream_position()?
            .checked_add(u64::from(length))
            .filter(|end| *end <= size)
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        match marker[1] {
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf
                if dimensions.is_none() && length >= 6 =>
            {
                let mut frame = [0; 5];
                reader.read_exact(&mut frame)?;
                let height = u16::from_be_bytes([frame[1], frame[2]]);
                let width = u16::from_be_bytes([frame[3], frame[4]]);
                dimensions = resolution(usize::from(width), usize::from(height));
            }
            0xe1 if exif.is_none() && length >= 6 => {
                let mut id = [0; 6];
                reader.read_exact(&mut id)?;
                if id == *b"Exif\0\0" {
                    let mut raw = vec![0; usize::from(length - 6)];
                    reader.read_exact(&mut raw)?;
                    exif = exif::Reader::new().read_raw(raw).ok();
                }
            }
            _ => (),
        }
        if dimensions.is_some() && exif.is_some() {
            break;
        }
        reader.seek(SeekFrom::Start(end))?;
    }
    Ok((dimensions, exif))
}

fn probe_audio(reader: impl Read + Seek) -> Option<TaggedFile> {
    let options = ParseOptions::new()
        .read_cover_art(false)
        .max_junk_bytes(32 * 1024);
    Probe::new(reader)
        .options(options)
        .guess_file_type()
        .ok()?
        .read()
        .ok()
}

fn detect(head: &[u8], path: &Path, size: u64) -> Option<String> {
    if head.len() < 4 {
        return None;
    }
    if head.starts_with(b"wvpk") {
        if head.len() < 32 {
            return None;
        }
        let block_size = u64::from(u32::from_le_bytes(head[4..8].try_into().unwrap())) + 8;
        return (32..=size)
            .contains(&block_size)
            .then(|| "audio/x-wavpack".into());
    }
    if [188, 192, 204].into_iter().any(|stride| {
        let offset = if stride == 192 { 4 } else { 0 };
        (0..4).all(|n| head.get(offset + n * stride) == Some(&0x47))
    }) {
        return Some("video/mp2t".into());
    }
    if head.starts_with(b"OggS") && head.windows(7).any(|window| window == b"\x80theora") {
        return Some("video/ogg".into());
    }
    if head.starts_with(b"<") && svg_header(head) {
        return Some("image/svg+xml".into());
    }
    if head.starts_with(b"\x1a\x45\xdf\xa3")
        && let Some((_, header)) = ebml_fields(head).next()
        && let Some((_, doc_type)) = ebml_fields(header).find(|(id, _)| *id == 0x4282)
    {
        match doc_type {
            b"matroska" => return Some("video/x-matroska".into()),
            b"webm" => return Some("video/webm".into()),
            _ => (),
        }
    }
    if let Some(kind) = infer::get(head) {
        let mut mime = kind.mime_type();
        if mime == "image/heif" && head.get(4..8) == Some(b"ftyp") {
            let end = (big32(head) as usize).min(head.len());
            let mut compatible = head.get(16..end).unwrap_or_default().chunks_exact(4);
            if matches!(head.get(8..12), Some(b"heic" | b"heix"))
                || head.get(8..12) == Some(b"mif1")
                    && compatible.any(|brand| matches!(brand, b"heic" | b"heix"))
            {
                mime = "image/heic";
            }
        }
        return media_mime(mime).then(|| mime.to_owned());
    }
    let suffix = mime_guess::from_path(path).first_or_octet_stream();
    let suffix = suffix.essence_str();
    if !media_mime(suffix) {
        return None;
    }
    // Plain text should never acquire an audio or video type from a misleading suffix.
    let text = std::str::from_utf8(head)
        .or_else(|error| {
            if error.error_len().is_none() {
                std::str::from_utf8(&head[..error.valid_up_to()])
            } else {
                Err(error)
            }
        })
        .is_ok_and(|value| value.chars().all(|c| c.is_whitespace() || !c.is_control()));
    (!text || suffix == "image/svg+xml" && svg_header(head)).then(|| suffix.to_owned())
}

fn asf_details(reader: &mut (impl Read + Seek), size: u64) -> io::Result<(Option<u64>, bool)> {
    const FILE_PROPERTIES: [u8; 16] =
        *b"\xa1\xdc\xab\x8c\x47\xa9\xcf\x11\x8e\xe4\x00\xc0\x0c\x20\x53\x65";
    const STREAM_PROPERTIES: [u8; 16] =
        *b"\x91\x07\xdc\xb7\xb7\xa9\xcf\x11\x8e\xe6\x00\xc0\x0c\x20\x53\x65";
    const AUDIO_MEDIA: [u8; 16] =
        *b"\x40\x9e\x69\xf8\x4d\x5b\xcf\x11\xa8\xfd\x00\x80\x5f\x5c\x44\x2b";
    const VIDEO_MEDIA: [u8; 16] =
        *b"\xc0\xef\x19\xbc\x4d\x5b\xcf\x11\xa8\xfd\x00\x80\x5f\x5c\x44\x2b";

    let invalid = io::ErrorKind::InvalidData;
    let mut header = [0; 30];
    reader.read_exact(&mut header)?;
    let header_size = u64::from_le_bytes(header[16..24].try_into().unwrap());
    let count = u32::from_le_bytes(header[24..28].try_into().unwrap());
    // ponytail: bound seeks across ASF objects. Raise this limit if headers with more optional objects are needed.
    if !header.starts_with(ASF_HEADER) || !(30..=size).contains(&header_size) || count > 512 {
        return Err(invalid.into());
    }
    let mut position = 30_u64;
    let (mut duration, mut audio, mut video) = (None, false, false);
    for _ in 0..count {
        if header_size - position < 24 {
            return Err(invalid.into());
        }
        reader.seek(SeekFrom::Start(position))?;
        let mut object = [0; 24];
        reader.read_exact(&mut object)?;
        let length = u64::from_le_bytes(object[16..].try_into().unwrap());
        if !(24..=header_size - position).contains(&length) {
            return Err(invalid.into());
        }
        match object[..16].try_into().unwrap() {
            STREAM_PROPERTIES if length >= 78 => {
                let mut stream = [0; 16];
                reader.read_exact(&mut stream)?;
                audio |= stream == AUDIO_MEDIA;
                video |= stream == VIDEO_MEDIA;
            }
            FILE_PROPERTIES if length >= 104 => {
                let mut properties = [0; 64];
                reader.read_exact(&mut properties)?;
                let play_time = u64::from_le_bytes(properties[40..48].try_into().unwrap());
                let preroll = u64::from_le_bytes(properties[56..64].try_into().unwrap());
                duration = (play_time / 10_000)
                    .checked_sub(preroll)
                    .filter(|ms| *ms > 0);
            }
            _ => (),
        }
        position += length;
    }
    Ok((duration, audio && !video))
}

#[cfg(test)]
#[test]
fn detects_wavpack_heic_and_asf_tracks_by_content() -> io::Result<()> {
    let path = Path::new("renamed.bin");
    let mut wavpack = [0; 32];
    wavpack[..8].copy_from_slice(b"wvpk\x18\0\0\0");
    assert_eq!(
        detect(&wavpack, path, 32).as_deref(),
        Some("audio/x-wavpack")
    );
    assert_eq!(detect(&wavpack, path, 31), None);
    let heic = b"\0\0\0\x18ftypmif1\0\0\0\0mif1heic";
    assert_eq!(detect(heic, path, 24).as_deref(), Some("image/heic"));

    let mut asf = ASF_HEADER.to_vec();
    asf.resize(30, 0);
    let mut object = |guid: &[u8; 16], payload: &[u8]| {
        asf.extend_from_slice(guid);
        asf.extend_from_slice(&(24 + payload.len() as u64).to_le_bytes());
        asf.extend_from_slice(payload);
    };
    let mut properties = [0; 80];
    properties[40..48].copy_from_slice(&70_000_000_u64.to_le_bytes());
    properties[56..64].copy_from_slice(&3000_u64.to_le_bytes());
    object(
        b"\xa1\xdc\xab\x8c\x47\xa9\xcf\x11\x8e\xe4\x00\xc0\x0c\x20\x53\x65",
        &properties,
    );
    object(&[0; 16], &[0; SIGNATURE_BYTES]);
    let mut stream = [0; 54];
    stream[..16]
        .copy_from_slice(b"\x40\x9e\x69\xf8\x4d\x5b\xcf\x11\xa8\xfd\x00\x80\x5f\x5c\x44\x2b");
    object(
        b"\x91\x07\xdc\xb7\xb7\xa9\xcf\x11\x8e\xe6\x00\xc0\x0c\x20\x53\x65",
        &stream,
    );
    let size = asf.len() as u64;
    asf[16..24].copy_from_slice(&size.to_le_bytes());
    asf[24..28].copy_from_slice(&3_u32.to_le_bytes());
    let mut source = io::Cursor::new(&asf);
    source.set_position(SIGNATURE_BYTES as u64);
    let mut reader = SampleReader::new(source, &asf[..SIGNATURE_BYTES], size);
    assert_eq!(asf_details(&mut reader, size)?, (Some(4000), true));
    Ok(())
}

fn svg_header(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    let text = text
        .strip_prefix("<?xml")
        .and_then(|xml| xml.split_once("?>"))
        .map_or(text, |(_, content)| content.trim_start());
    text.strip_prefix("<svg")
        .is_some_and(|rest| rest.starts_with('>') || rest.starts_with(char::is_whitespace))
}

fn tag_text(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.chars().take(512).collect())
}

fn resolution(width: usize, height: usize) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    Some((width.try_into().ok()?, height.try_into().ok()?))
}

// Limit bytes read even when a parser seeks or a media header declares a large table.
struct Budget<'a> {
    file: &'a mut File,
    remaining: u64,
}

impl Read for Budget<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = buffer.len().min(self.remaining as usize);
        let bytes = self.file.read(&mut buffer[..limit])?;
        self.remaining -= bytes as u64;
        Ok(bytes)
    }
}

impl Seek for Budget<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

// Keep the signature sample separate from the buffer used for offsets beyond it.
struct SampleReader<'a, R> {
    prefix: &'a [u8],
    source: BufReader<R>,
    size: u64,
    position: u64,
    source_position: u64,
    remaining: usize,
}

impl<'a, R: Read> SampleReader<'a, R> {
    /// The source is already positioned immediately after `prefix`.
    fn new(source: R, prefix: &'a [u8], size: u64) -> Self {
        Self {
            prefix,
            source: BufReader::with_capacity(1024, source),
            size,
            position: 0,
            source_position: prefix.len() as u64,
            remaining: METADATA_BYTES as usize,
        }
    }
}

impl<R: Read + Seek> Read for SampleReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = buffer.len().min(self.remaining);
        if limit == 0 {
            return Ok(0);
        }
        let buffer = &mut buffer[..limit];
        let read = if self.position < self.prefix.len() as u64 {
            (&self.prefix[self.position as usize..]).read(buffer)?
        } else {
            if self.position != self.source_position {
                let offset = i128::from(self.position) - i128::from(self.source_position);
                if let Ok(offset) = i64::try_from(offset) {
                    self.source.seek_relative(offset)?;
                } else {
                    self.source.seek(SeekFrom::Start(self.position))?;
                }
                self.source_position = self.position;
            }
            let read = self.source.read(buffer)?;
            self.source_position += read as u64;
            read
        };
        self.position += read as u64;
        self.remaining -= read;
        Ok(read)
    }
}

impl<R: Read + Seek> Seek for SampleReader<'_, R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.position = match position {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.size.checked_add_signed(offset),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

#[cfg(test)]
#[test]
fn sample_reader_seeks_across_prefix_and_tail_with_a_read_limit() -> io::Result<()> {
    let data: Vec<_> = (0..8192).map(|n| (n % 251) as u8).collect();
    let mut source = io::Cursor::new(&data);
    source.set_position(4096);
    let mut probe = SampleReader::new(source, &data[..4096], data.len() as u64);
    let mut bytes = [0; 12];

    probe.seek(SeekFrom::Start(4090))?;
    probe.read_exact(&mut bytes)?;
    assert_eq!(bytes, data[4090..4102]);
    probe.seek(SeekFrom::End(-64))?;
    probe.read_exact(&mut bytes)?;
    assert_eq!(bytes, data[8128..8140]);

    let source_end = probe.source.get_ref().position();
    probe.seek(SeekFrom::Start(3))?;
    probe.read_exact(&mut bytes)?;
    assert_eq!(bytes, data[3..15]);
    assert_eq!(probe.source.get_ref().position(), source_end);
    probe.seek(SeekFrom::End(-60))?;
    probe.read_exact(&mut bytes)?;
    assert_eq!(bytes, data[8132..8144]);
    assert_eq!(probe.source.get_ref().position(), source_end);

    assert_eq!(
        probe.seek(SeekFrom::Current(-9000)).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    probe.seek(SeekFrom::Start(0))?;
    probe.remaining = 2;
    assert_eq!(probe.read(&mut bytes)?, 2);
    assert_eq!(probe.read(&mut bytes)?, 0);
    Ok(())
}

#[derive(Clone, Copy)]
struct Atom {
    name: [u8; 4],
    payload: u64,
    end: u64,
}

fn next_atom(
    reader: &mut (impl Read + Seek),
    position: &mut u64,
    parent_end: u64,
    budget: &mut u16,
) -> io::Result<Option<Atom>> {
    if parent_end.saturating_sub(*position) < 8 {
        return Ok(None);
    }
    *budget = budget.checked_sub(1).ok_or(io::ErrorKind::InvalidData)?;
    reader.seek(SeekFrom::Start(*position))?;
    let mut header = [0_u8; 8];
    reader.read_exact(&mut header)?;
    let name = header[4..].try_into().unwrap();
    let (size, header_size) = match big32(&header) {
        0 => (parent_end - *position, 8),
        1 => {
            reader.read_exact(&mut header)?;
            (u64::from_be_bytes(header), 16)
        }
        size => (u64::from(size), 8),
    };
    if size < header_size || size > parent_end - *position {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let atom = Atom {
        name,
        payload: *position + header_size,
        end: *position + size,
    };
    *position = atom.end;
    Ok(Some(atom))
}

fn find_atom(
    reader: &mut (impl Read + Seek),
    mut position: u64,
    end: u64,
    name: [u8; 4],
    budget: &mut u16,
) -> io::Result<Option<Atom>> {
    while let Some(atom) = next_atom(reader, &mut position, end, budget)? {
        if atom.name == name {
            return Ok(Some(atom));
        }
    }
    Ok(None)
}

fn atom_data<const N: usize>(
    reader: &mut (impl Read + Seek),
    atom: Atom,
) -> io::Result<([u8; N], usize)> {
    let count = (atom.end - atom.payload).min(N as u64) as usize;
    let mut data = [0; N];
    reader.seek(SeekFrom::Start(atom.payload))?;
    reader.read_exact(&mut data[..count])?;
    Ok((data, count))
}

type MovieDetails = (Option<u64>, Option<(u32, u32)>, bool);

fn ebml_number(bytes: &[u8], keep_marker: bool) -> Option<(u64, usize)> {
    let first = *bytes.first()?;
    let length = first.leading_zeros() as usize + 1;
    if length > 8 || length > bytes.len() || keep_marker && length > 4 {
        return None;
    }
    let value = if keep_marker {
        first
    } else {
        first & ((0xff_u16 >> length) as u8)
    };
    Some((
        bytes[1..length]
            .iter()
            .fold(u64::from(value), |number, &next| {
                (number << 8) | u64::from(next)
            }),
        length,
    ))
}

fn ebml_fields(mut bytes: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    std::iter::from_fn(move || {
        let (id, id_len) = ebml_number(bytes, true)?;
        let (declared, size_len) = ebml_number(&bytes[id_len..], false)?;
        let available = &bytes[id_len + size_len..];
        let length = declared.min(available.len() as u64) as usize;
        let (value, rest) = available.split_at(length);
        bytes = rest;
        Some((id, value))
    })
}

fn ebml_uint(bytes: &[u8]) -> Option<u64> {
    (!bytes.is_empty() && bytes.len() <= 8).then(|| {
        bytes
            .iter()
            .fold(0, |acc, &byte| (acc << 8) | u64::from(byte))
    })
}

fn matroska_details(header: &[u8]) -> (MovieDetails, bool) {
    let mut duration = None;
    let mut dimensions = None;
    let mut audio = false;
    let mut video = false;
    let mut reached_cluster = false;
    if let Some((_, segment)) = ebml_fields(header).find(|(id, _)| *id == 0x1853_8067) {
        for (id, data) in ebml_fields(segment) {
            match id {
                0x1549_A966 => {
                    let scale = ebml_fields(data)
                        .find(|(id, _)| *id == 0x2a_d7b1)
                        .and_then(|(_, value)| ebml_uint(value))
                        .unwrap_or(1_000_000);
                    duration = ebml_fields(data)
                        .find(|(id, _)| *id == 0x4489)
                        .and_then(|(_, value)| match value.len() {
                            4 => Some(f64::from(f32::from_be_bytes(value.try_into().ok()?))),
                            8 => Some(f64::from_be_bytes(value.try_into().ok()?)),
                            _ => None,
                        })
                        .map(|value| value * (scale as f64 / 1_000_000.0))
                        .filter(|value| {
                            value.is_finite() && *value >= 1.0 && *value < u64::MAX as f64
                        })
                        .map(|value| value as u64);
                }
                0x1654_AE6B => {
                    for (_, track) in ebml_fields(data).filter(|(id, _)| *id == 0xae) {
                        let kind = ebml_fields(track)
                            .find(|(id, _)| *id == 0x83)
                            .and_then(|(_, value)| ebml_uint(value));
                        audio |= kind == Some(2);
                        video |= kind == Some(1);
                        if dimensions.is_none()
                            && kind == Some(1)
                            && let Some((_, props)) = ebml_fields(track).find(|(id, _)| *id == 0xe0)
                        {
                            let dimension = |key| {
                                ebml_fields(props)
                                    .find(|(id, _)| *id == key)
                                    .and_then(|(_, data)| ebml_uint(data))
                                    .and_then(|v| usize::try_from(v).ok())
                                    .unwrap_or(0)
                            };
                            dimensions = resolution(dimension(0xb0), dimension(0xba));
                        }
                    }
                }
                0x1f43_b675 => {
                    reached_cluster = true;
                    break;
                }
                _ => {}
            }
        }
    }
    ((duration, dimensions, audio && !video), reached_cluster)
}

fn mp4_details(reader: &mut (impl Read + Seek), size: u64) -> io::Result<MovieDetails> {
    // ponytail: inspect movie and track headers. Fragmented files without a movie duration need a separate duration pass.
    let mut atoms = 512;
    let Some(movie) = find_atom(reader, 0, size, *b"moov", &mut atoms)? else {
        return Ok((None, None, false));
    };
    let duration = match find_atom(reader, movie.payload, movie.end, *b"mvhd", &mut atoms)? {
        Some(atom) => movie_duration(atom_data::<32>(reader, atom)?),
        None => None,
    };
    let mut dimensions = None;
    let mut audio = false;
    let mut video = false;
    let mut cursor = movie.payload;
    while let Some(track) = next_atom(reader, &mut cursor, movie.end, &mut atoms)? {
        if track.name != *b"trak" {
            continue;
        }
        let Some(media) = find_atom(reader, track.payload, track.end, *b"mdia", &mut atoms)? else {
            continue;
        };
        let Some(handler) = find_atom(reader, media.payload, media.end, *b"hdlr", &mut atoms)?
        else {
            continue;
        };
        let (data, have) = atom_data::<12>(reader, handler)?;
        if have < 12 {
            continue;
        }
        if &data[8..12] == b"soun" {
            audio = true;
        }
        if &data[8..12] == b"vide" {
            video = true;
            if dimensions.is_none()
                && let Some(header) =
                    find_atom(reader, track.payload, track.end, *b"tkhd", &mut atoms)?
            {
                dimensions = track_size(atom_data::<96>(reader, header)?);
            }
        }
    }
    Ok((duration, dimensions, audio && !video))
}

fn big32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

fn movie_duration((data, have): ([u8; 32], usize)) -> Option<u64> {
    let (scale, duration) = match (data[0], have) {
        (0, 20..) => (big32(&data[12..]), u64::from(big32(&data[16..]))),
        (1, 32..) => (
            big32(&data[20..]),
            u64::from_be_bytes(data[24..32].try_into().unwrap()),
        ),
        _ => return None,
    };
    if duration == 0 || duration == u64::MAX || data[0] == 0 && duration == u64::from(u32::MAX) {
        return None;
    }
    duration
        .saturating_mul(1000)
        .checked_div(u64::from(scale))
        .filter(|value| *value > 0)
}

fn track_size((data, have): ([u8; 96], usize)) -> Option<(u32, u32)> {
    let (width, matrix) = match (data[0], have) {
        (0, 84..) => (76, 40),
        (1, 96..) => (88, 52),
        _ => return None,
    };
    let width_px = big32(&data[width..]) >> 16;
    let height_px = big32(&data[width + 4..]) >> 16;
    let rotated = big32(&data[matrix..]) == 0
        && big32(&data[matrix + 16..]) == 0
        && big32(&data[matrix + 4..]) != 0
        && big32(&data[matrix + 12..]) != 0;
    (width_px > 0 && height_px > 0).then_some(if rotated {
        (height_px, width_px)
    } else {
        (width_px, height_px)
    })
}
