// SPDX-License-Identifier: AGPL-3.0-only

//! The container Windows Media is kept in, read for the sound in it.
//!
//! Written from Microsoft's published description, the Advanced Systems
//! Format Specification. After its header, a file is cut into packets of one
//! length. A packet holds one or more payloads, and a payload a whole object,
//! several small ones, or a piece of one. An object of the sound is one or
//! more superframes (`decoder.rs`).

use std::collections::VecDeque;
use std::io::{ErrorKind, Seek, SeekFrom};

use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::AudioCodecParameters;
use symphonia::core::codecs::audio::well_known::CODEC_ID_WMA;
use symphonia::core::common::FourCc;
use symphonia::core::errors::{Result, SeekErrorKind, decode_error, seek_error, unsupported_error};
use symphonia::core::formats::probe::{ProbeDataMatchSpec, ProbeFormatData, ProbeableFormat, Score, Scoreable};
use symphonia::core::formats::{FormatId, FormatInfo, FormatOptions, FormatReader, MediaInfo, SeekMode, SeekTo, SeekedTo, Track};
use symphonia::core::io::{MediaSource, MediaSourceStream, ReadBytes, ScopedStream};
use symphonia::core::meta::{Metadata, MetadataLog};
use symphonia::core::packet::Packet;
use symphonia::core::units::{Duration, TimeBase, Timestamp};

use super::decoder::About;

/// What the parts of a file begin with.
pub(super) const HEADER: [u8; 16] = 0x3026b275_8e66cf11_a6d900aa_0062ce6c_u128.to_be_bytes();
pub(super) const FILE: [u8; 16] = 0xa1dcab8c_47a9cf11_8ee400c0_0c205365_u128.to_be_bytes();
pub(super) const STREAM: [u8; 16] = 0x9107dcb7_b7a9cf11_8ee600c0_0c205365_u128.to_be_bytes();
pub(super) const DATA: [u8; 16] = 0x3626b275_8e66cf11_a6d900aa_0062ce6c_u128.to_be_bytes();
/// What is in a stream, and how its pieces are dealt out.
pub(super) const AUDIO: [u8; 16] = 0x409e69f8_4d5bcf11_a8fd0080_5f5c442b_u128.to_be_bytes();
pub(super) const SPREAD: [u8; 16] = 0x50cdc3bf_8f61cf11_8bb200aa_00b4e220_u128.to_be_bytes();

/// No packet and no object of a sound is larger than this, in bytes, and no
/// part of the header that is read.
const MOST: usize = 1 << 20;
/// How often a place is guessed at before the last guess will do.
const TRIES: usize = 12;

const INFO: FormatInfo = FormatInfo { format: FormatId::new(FourCc::new(*b"ASF ")), short_name: "asf", long_name: "Advanced Systems Format" };

/// The fields of a header or a packet, one after another.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let (bytes, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(bytes)
    }

    /// A number of so many bytes, up to eight.
    fn number(&mut self, bytes: usize) -> Option<u64> {
        Some(self.bytes(bytes)?.iter().rev().fold(0, |number, byte| number << 8 | u64::from(*byte)))
    }

    /// A number whose length the lowest two bits of `kind` say: none, or one,
    /// two, or four bytes.
    fn sized(&mut self, kind: u8) -> Option<usize> {
        Some(self.number([0, 1, 2, 4][usize::from(kind & 3)])? as usize)
    }
}

/// Pieces of several superframes, dealt out in turn so that the loss of a
/// packet is heard less: how many superframes, how long each is, and how long
/// a piece.
#[derive(Default)]
struct Spread {
    span: usize,
    row: usize,
    piece: usize,
}

impl Spread {
    fn undo(&self, object: Vec<u8>) -> Vec<u8> {
        let Spread { span, row, piece } = *self;
        if span < 2 || piece == 0 || row % piece != 0 || object.len() != span * row {
            return object;
        }
        let across = row / piece;
        (0..span * across).flat_map(|n| &object[(n / span + n % span * across) * piece..][..piece]).copied().collect()
    }
}

/// An object that hasn't all come.
struct Object {
    number: usize,
    size: usize,
    /// When it is due, in ms.
    when: u64,
    data: Vec<u8>,
}

pub(super) struct AsfReader<'s> {
    stream: MediaSourceStream<'s>,
    media: MediaInfo,
    tracks: Vec<Track>,
    metadata: MetadataLog,
    about: About,
    spread: Spread,
    /// Which of the file's streams the sound is.
    sound: u8,
    /// When the sound's first object is due, in ms. (In what was kept of a
    /// broadcast that may be days.)
    begins: Option<u64>,
    /// Samples of the song, if the file says.
    length: Option<i64>,
    /// Where the packets begin, how many there are, and the next one.
    from: u64,
    packets: u64,
    next: u64,
    packet: Vec<u8>,
    open: Option<Object>,
    ready: VecDeque<Packet>,
    /// The next superframe is the song's first.
    opening: bool,
    /// Where the last superframe ends, if one has come since the last move.
    after: Option<i64>,
    /// What comes after the last one has been told of.
    over: bool,
}

impl<'s> AsfReader<'s> {
    fn new(mut stream: MediaSourceStream<'s>) -> Result<AsfReader<'s>> {
        let mut head = [0; 30];
        stream.read_buf_exact(&mut head)?;
        let mut fields = Fields(&head);
        if fields.bytes(16) != Some(&HEADER) {
            return decode_error("asf: not one");
        }
        let mut left = fields.number(8).unwrap_or(0).saturating_sub(30);
        let (mut file, mut sound) = (None, None);
        while left >= 24 {
            let mut head = [0; 24];
            stream.read_buf_exact(&mut head)?;
            let mut fields = Fields(&head);
            let kind = fields.bytes(16).unwrap_or_default();
            let size = fields.number(8).unwrap_or(0).clamp(24, left);
            left -= size;
            let size = size - 24;
            if (kind == FILE || kind == STREAM && sound.is_none()) && size <= MOST as u64 {
                let own = stream.read_boxed_slice_exact(size as usize)?;
                if kind == FILE {
                    file = file_facts(Fields(&own));
                } else {
                    sound = sound_facts(Fields(&own));
                }
            } else {
                stream.ignore_bytes(size)?;
            }
        }
        stream.ignore_bytes(left)?;
        let mut data = [0; 50];
        stream.read_buf_exact(&mut data)?;
        let (Some([told, plays, lead, packet]), Some((number, format, spread))) = (file, sound) else {
            return unsupported_error("asf: no sound in it");
        };
        if data[..16] != DATA || packet == 0 || packet > MOST as u64 {
            return decode_error("asf: no packets in it");
        }
        // Bit 15 is set where what is in it is encrypted.
        if number & 1 << 15 != 0 {
            return unsupported_error("asf: protected");
        }
        let about = About::new(&format)?;
        let from = stream.pos();
        // How many packets there are is said twice, and the second time beside
        // how many bytes they take. Other things may come after them.
        let mut fields = Fields(&data[16..]);
        let bytes = fields.number(8).unwrap_or(0).saturating_sub(50);
        fields.bytes(16);
        let again = fields.number(8).unwrap_or(0);
        let said = [told, again, bytes / packet].into_iter().find(|n| *n > 0).unwrap_or(u64::MAX);
        let fit = stream.byte_len().map_or(u64::MAX, |bytes| bytes.saturating_sub(from) / packet);

        // The two frames an encoder puts before a song are no part of it.
        let length = plays as f64 / 10_000.0 - lead as f64;
        let length = ((length * f64::from(about.rate) / 1000.0).round() as i64).saturating_sub(2 * about.frame() as i64);
        let length = Some(length).filter(|length| *length > 0);
        let mut params = AudioCodecParameters::new();
        params.for_codec(CODEC_ID_WMA).with_sample_rate(about.rate).with_extra_data(format);
        let mut track = Track::new(0);
        track.with_codec_params(CodecParameters::Audio(params));
        if let Some(base) = TimeBase::try_new(1, about.rate) {
            track.with_time_base(base);
        }
        if let Some(length) = length {
            track.with_num_frames(length as u64).with_duration(Duration::new(length as u64));
        }
        let mut reader = AsfReader {
            media: MediaInfo::from_track(&track),
            tracks: vec![track],
            metadata: MetadataLog::default(),
            about,
            spread,
            sound: number as u8 & 127,
            begins: None,
            length,
            from,
            packets: said.min(fit),
            next: 0,
            packet: vec![0; packet as usize],
            open: None,
            ready: VecDeque::new(),
            opening: true,
            after: None,
            over: false,
            stream,
        };
        // Every time is reckoned from the first object's.
        reader.fill()?;
        Ok(reader)
    }

    /// Reads on until there is a superframe, or nothing more to read.
    fn fill(&mut self) -> Result<()> {
        while self.ready.is_empty() && self.more()? {}
        Ok(())
    }

    /// Reads the next packet, if there is one.
    fn more(&mut self) -> Result<bool> {
        if self.next >= self.packets {
            return Ok(false);
        }
        let mut packet = std::mem::take(&mut self.packet);
        let read = self.stream.read_buf_exact(&mut packet);
        if read.is_ok() {
            self.next += 1;
            if self.take_apart(&packet).is_none() {
                self.open = None;
            }
        }
        self.packet = packet;
        match read {
            Ok(()) => Ok(true),
            // A file that was cut short.
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => {
                self.packets = self.next;
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Finds the pieces of the sound in a packet. None where there is less in
    /// it than it says.
    fn take_apart(&mut self, packet: &[u8]) -> Option<()> {
        let mut fields = Fields(packet);
        // What may be there to mend it with comes first.
        if packet[0] & 0x80 != 0 {
            fields.bytes(1 + usize::from(packet[0] & 15))?;
        }
        let (kinds, sizes) = (fields.number(1)? as u8, fields.number(1)? as u8);
        let length = fields.sized(kinds >> 5)?;
        fields.sized(kinds >> 1)?;
        let empty = fields.sized(kinds >> 3)?;
        let sent = fields.number(4)?;
        fields.number(2)?;
        // What is at its end and no part of it.
        let unused = if length > 0 { packet.len().saturating_sub(length) } else { 0 };
        fields.0 = &fields.0[..fields.0.len().checked_sub(unused)?.checked_sub(empty)?];
        let (count, size) = if kinds & 1 != 0 {
            let both = fields.number(1)? as u8;
            (both & 63, Some(both >> 6))
        } else {
            (1, None)
        };
        for _ in 0..count {
            let stream = fields.number(1)? as u8 & 127;
            let number = fields.sized(sizes >> 4)?;
            let offset = fields.sized(sizes >> 2)?;
            let said = fields.sized(sizes)?;
            let said = fields.bytes(said)?;
            let size = match size {
                Some(kind) => fields.sized(kind)?,
                None => fields.0.len(),
            };
            let data = fields.bytes(size)?;
            if stream != self.sound {
                continue;
            }
            if let [step] = said {
                // Several small objects, each with its length before it, and
                // the time of the first where an offset would be.
                let mut small = Fields(data);
                let mut when = offset as u64;
                while let Some(size) = small.sized(1) {
                    self.add(number, 0, size, when, small.bytes(size)?);
                    when += u64::from(*step);
                }
            } else {
                let mut said = Fields(said);
                match (said.number(4), said.number(4)) {
                    (Some(whole), Some(when)) => self.add(number, offset, whole as usize, when, data),
                    _ => self.add(number, offset, data.len(), sent, data),
                }
            }
        }
        Some(())
    }

    /// Adds a piece to the object it is of. One whose pieces haven't all come
    /// is given up.
    fn add(&mut self, number: usize, offset: usize, size: usize, when: u64, data: &[u8]) {
        if offset == 0 && size <= MOST {
            self.open = Some(Object { number, size, when, data: Vec::with_capacity(size) });
        }
        let Some(mut object) = self.open.take().filter(|object| object.number == number && object.data.len() == offset) else { return };
        object.data.extend_from_slice(data);
        if object.data.len() < object.size {
            self.open = Some(object);
            return;
        }
        object.data.truncate(object.size);
        let data = self.spread.undo(object.data);
        let frame = self.about.frame() as i64;
        let rate = f64::from(self.about.rate);
        let lasts = self.about.align as f64 * 8.0 / f64::from(self.about.bit_rate);
        let samples = (lasts * rate).round() as i64;
        let begins = *self.begins.get_or_insert(object.when);
        for (nth, superframe) in data.chunks_exact(self.about.align).enumerate() {
            // Where what can be read of it from there on belongs. The time it
            // is given is that of its first frame, which is no part of the
            // song for two frames. With a reservoir that one is two later, and
            // a frame is only whole where the one before it was read.
            let time = (object.when as f64 - begins as f64) / 1000.0 + nth as f64 * lasts;
            let reservoir = if self.about.reservoir { 2 * frame } else { 0 };
            let place = (time * rate).round() as i64 - 2 * frame + reservoir + frame;
            let place = if std::mem::take(&mut self.opening) { 0 } else { place };
            // Something is missing before it.
            if let Some(after) = self.after.filter(|after| place - after > i64::from(self.about.rate)) {
                self.give(after, place - after, &[]);
            }
            self.after = Some(place + samples);
            self.give(place, samples, superframe);
        }
    }

    /// An empty one stands for what is missing.
    fn give(&mut self, place: i64, samples: i64, superframe: &[u8]) {
        self.ready.push_back(Packet::new(0, Timestamp::new(place), Duration::new(samples as u64), superframe));
    }

    /// Goes to a packet, and on to the first superframe that begins there or
    /// after it. Says where what can be read from there on belongs.
    fn go(&mut self, packet: u64) -> Result<Option<i64>> {
        self.stream.seek(SeekFrom::Start(self.from + packet * self.packet.len() as u64))?;
        self.ready.clear();
        (self.next, self.open, self.after) = (packet, None, None);
        (self.opening, self.over) = (packet == 0, false);
        self.fill()?;
        Ok(self.ready.front().map(|superframe| superframe.pts.get()))
    }

    /// Goes to the last packet from which `wanted` can be read, or to one that
    /// is not much before it. Packets take the same time each only in a file
    /// of one bit rate, so the place is closed in on.
    fn close_in(&mut self, wanted: i64) -> Result<i64> {
        // (What is no later than this is the song's first superframe, or may
        // be: that is read from the beginning.)
        let first = self.about.frame() as i64;
        let (mut low, mut high) = (0, self.packets.saturating_sub(1));
        let each = match self.length {
            Some(length) => self.packets as f64 / length as f64,
            None => f64::from(self.about.bit_rate) / 8.0 / self.packet.len() as f64 / f64::from(self.about.rate),
        };
        let mut guess = (wanted as f64 * each) as u64;
        for tries in 0..TRIES {
            if low >= high {
                break;
            }
            let at = guess.clamp(low + 1, high);
            let place = self.go(at)?;
            match place.filter(|place| *place > first && *place <= wanted) {
                Some(place) if wanted - place < i64::from(self.about.rate) => return Ok(place),
                Some(_) => low = at,
                None => high = at - 1,
            }
            guess = match place {
                Some(place) if tries < TRIES / 2 => (at as f64 + (wanted - place) as f64 * each).max(0.0) as u64,
                _ => low + (high - low).div_ceil(2),
            };
        }
        match self.go(low)? {
            Some(place) if place > first && place <= wanted => Ok(place),
            _ => self.go(0).map(|_| 0),
        }
    }
}

/// How many packets there are, if that is known, how long the file plays (in
/// units of 100 ns), what of it is before the sound (in ms), and the bytes of
/// a packet.
fn file_facts(mut fields: Fields) -> Option<[u64; 4]> {
    fields.bytes(32)?;
    let packets = fields.number(8)?;
    let plays = fields.number(8)?;
    fields.bytes(8)?;
    let lead = fields.number(8)?;
    let live = fields.number(4)? & 1 != 0;
    let packet = fields.number(4)?;
    // A broadcast that was kept as it came says none of this.
    Some([if live { 0 } else { packets }, if live { 0 } else { plays }, lead, packet])
}

/// If a stream is a sound: its number with its flags, its format, and how it
/// is spread.
fn sound_facts(mut fields: Fields) -> Option<(u64, Box<[u8]>, Spread)> {
    let kind = fields.bytes(16)?;
    let mends = fields.bytes(16)?;
    fields.bytes(8)?;
    let (format, mend) = (fields.number(4)? as usize, fields.number(4)? as usize);
    let number = fields.number(2)?;
    fields.bytes(4)?;
    let format = fields.bytes(format)?;
    if kind != AUDIO {
        return None;
    }
    let mut spread = Spread::default();
    if mends == SPREAD && mend >= 8 {
        spread = Spread { span: fields.number(1)? as usize, row: fields.number(2)? as usize, piece: fields.number(2)? as usize };
    }
    Some((number, format.into(), spread))
}

impl Scoreable for AsfReader<'_> {
    fn score(mut src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        let mut mark = [0; 16];
        src.read_buf_exact(&mut mark)?;
        Ok(if mark == HEADER { Score::Supported(255) } else { Score::Unsupported })
    }
}

impl ProbeableFormat<'_> for AsfReader<'_> {
    fn try_probe_new(stream: MediaSourceStream<'_>, _opts: FormatOptions) -> Result<Box<dyn FormatReader + '_>> {
        Ok(Box::new(AsfReader::new(stream)?))
    }

    fn probe_data() -> &'static [ProbeFormatData] {
        &[ProbeFormatData { spec: ProbeDataMatchSpec { extensions: &["wma", "asf"], mime_types: &["audio/x-ms-wma"], markers: &[&HEADER] }, info: INFO }]
    }
}

impl FormatReader for AsfReader<'_> {
    fn format_info(&self) -> &FormatInfo {
        &INFO
    }

    fn media_info(&self) -> &MediaInfo {
        &self.media
    }

    fn metadata(&mut self) -> Metadata<'_> {
        self.metadata.metadata()
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn seek(&mut self, _mode: SeekMode, to: SeekTo) -> Result<SeekedTo> {
        let wanted = match to {
            SeekTo::Timestamp { ts, .. } => Some(ts),
            SeekTo::Time { time, .. } => self.tracks[0].time_base.and_then(|base| base.calc_timestamp(time)),
        };
        let Some(wanted) = wanted.filter(|wanted| self.length.is_none_or(|length| wanted.get() < length)) else {
            return seek_error(SeekErrorKind::OutOfRange);
        };
        if !self.stream.is_seekable() || self.packets == u64::MAX {
            return seek_error(SeekErrorKind::Unseekable);
        }
        let place = self.close_in(wanted.get())?;
        Ok(SeekedTo { track_id: 0, required_ts: wanted, actual_ts: Timestamp::new(place) })
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        self.fill()?;
        if self.ready.is_empty() && !std::mem::replace(&mut self.over, true) {
            // What is still to sound after the last superframe.
            self.give(self.after.unwrap_or(0), self.about.frame() as i64, &[]);
        }
        Ok(self.ready.pop_front())
    }

    fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
    where
        Self: 's,
    {
        self.stream
    }
}
