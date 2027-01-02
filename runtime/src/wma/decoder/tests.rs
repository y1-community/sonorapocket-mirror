// SPDX-License-Identifier: AGPL-3.0-only

//! An encoder that is as good as it needs to be to hold what comes out of the
//! decoder against what went in, and files made with it.

use std::io::Cursor;
use std::ops::Range;

use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::{Duration, Time, Timestamp};

use super::*;
use crate::wma::asf::{AUDIO, DATA, FILE, HEADER, SPREAD, STREAM};
use crate::wma::{CODECS, CONTAINERS};

/// One way to write a song: the version, the channels, samples and bytes a
/// second, the bytes of a superframe, and the format's own flags.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Way {
    version: u32,
    channels: usize,
    rate: u32,
    bytes: u32,
    align: usize,
    flags: u32,
}

const CODED: u32 = 1;
const RESERVOIR: u32 = 2;
/// Blocks of more than one length, three of them.
const VARIED: u32 = 4 | 1 << 3;

/// (At these rates nothing is left to noise, which can't be held against
/// anything.)
pub(crate) const WAYS: [Way; 9] = [
    Way { version: 2, channels: 2, rate: 8_000, bytes: 8_000, align: 1400, flags: CODED | RESERVOIR | VARIED },
    Way { version: 2, channels: 1, rate: 8_000, bytes: 4_000, align: 640, flags: RESERVOIR | VARIED },
    Way { version: 2, channels: 1, rate: 8_000, bytes: 4_000, align: 2100, flags: CODED | RESERVOIR },
    Way { version: 2, channels: 2, rate: 8_000, bytes: 12_500, align: 800, flags: CODED },
    Way { version: 1, channels: 2, rate: 8_000, bytes: 12_500, align: 800, flags: CODED },
    Way { version: 1, channels: 1, rate: 8_000, bytes: 6_250, align: 400, flags: 0 },
    Way { version: 2, channels: 1, rate: 44_100, bytes: 3_600, align: 900, flags: CODED | RESERVOIR },
    Way { version: 2, channels: 1, rate: 44_100, bytes: 5_000, align: 1000, flags: CODED | RESERVOIR },
    // (Some bands of its shortest blocks have no width.)
    Way { version: 1, channels: 1, rate: 44_100, bytes: 6_000, align: 1200, flags: CODED | VARIED },
];

impl Way {
    /// The same as a file says it, in Microsoft's WAVEFORMATEX.
    fn format(&self) -> Vec<u8> {
        let own = if self.version == 1 { [(0, 2), (self.flags, 2), (0, 0)] } else { [(0, 4), (self.flags, 2), (0, 4)] };
        let size = own.iter().map(|(_, bytes)| *bytes as u32).sum();
        let all = [(0x15f + self.version, 2), (self.channels as u32, 2), (self.rate, 4), (self.bytes, 4), (self.align as u32, 2), (16, 2), (size, 2)];
        all.iter().chain(&own).flat_map(|(value, bytes)| fields(&[(u64::from(*value), *bytes)])).collect()
    }
}

fn fields(all: &[(u64, usize)]) -> Vec<u8> {
    all.iter().flat_map(|(value, bytes)| value.to_le_bytes().into_iter().take(*bytes)).collect()
}

/// Bits written one after another.
#[derive(Default)]
struct Written {
    bytes: Vec<u8>,
    at: usize,
}

impl Written {
    fn put(&mut self, value: u32, wide: u32) {
        for i in (0..wide).rev() {
            if self.at.is_multiple_of(8) {
                self.bytes.push(0);
            }
            self.bytes[self.at / 8] |= ((value >> i & 1) as u8) << (7 - self.at % 8);
            self.at += 1;
        }
    }

    fn code(&mut self, codes: &Codes, number: u16) {
        let (word, _, length) = codes.all.iter().find(|code| code.1 == number).unwrap();
        self.put(word >> (32 - length), u32::from(*length));
    }

    fn copy(&mut self, other: &Written, bits: Range<usize>) {
        for at in bits {
            self.put(u32::from(other.bytes[at / 8] >> (7 - at % 8) & 1), 1);
        }
    }

    /// Fills it up with what means nothing.
    fn up_to(mut self, bytes: usize) -> Vec<u8> {
        assert!(self.at <= bytes * 8, "{} bits don't go into {bytes} bytes", self.at);
        while self.at < bytes * 8 {
            self.put(u32::from(self.at.is_multiple_of(3)), 1);
        }
        self.bytes
    }
}

/// How much of every pitch is in a block: the sum that `Imdct` undoes.
fn turned(block: &[f32]) -> Vec<f32> {
    let length = block.len() / 2;
    let waves: Vec<f32> = (0..length * 8).map(|i| (std::f64::consts::PI * i as f64 / (4 * length) as f64).cos() as f32).collect();
    (0..length).map(|k| {
        let (mut sum, mut at) = (0.0, (1 + length) * (2 * k + 1) % waves.len());
        for value in block {
            sum += value * waves[at];
            at += 2 * (2 * k + 1);
            at -= if at >= waves.len() { waves.len() } else { 0 };
        }
        sum
    }).collect()
}

struct Encoder<'a> {
    /// Only for its tables.
    tables: Stream,
    /// Each channel's samples.
    song: &'a [Vec<f32>],
    /// The blocks of each frame, by their lengths.
    frames: Vec<&'static [usize]>,
    /// The last curve of each channel, and the length of its block.
    curves: Vec<Option<(Vec<f32>, usize, f32)>>,
}

impl Encoder<'_> {
    /// Writes a frame. The first to begin in a superframe is read without the
    /// one before it, and so says more.
    fn frame(&mut self, n: usize, first: bool) -> Written {
        let (sizes, length) = (self.tables.about.sizes, self.tables.about.frame());
        let wide = if sizes > 1 { (sizes - 1).ilog2() + 1 } else { 0 };
        let blocks = self.frames[n];
        let mut before = n.checked_sub(1).map_or(0, |n| *self.frames[n].last().unwrap());
        let mut bits = Written::default();
        let mut place = 0;
        for (b, now) in blocks.iter().copied().enumerate() {
            let next = blocks.get(b + 1).or(self.frames.get(n + 1).map(|blocks| &blocks[0])).copied().unwrap_or(0);
            let first = first && b == 0;
            if first {
                bits.put(before as u32, wide);
                bits.put(now as u32, wide);
                // Nor are the curves from before known.
                self.curves.fill(None);
            }
            bits.put(next as u32, wide);
            self.block(&mut bits, n * length + length / 2 + place, [before, now, next], (n + b).is_multiple_of(2));
            place += length >> now;
            before = now;
        }
        bits
    }

    /// Writes the block whose own samples begin there. A new curve may be
    /// called for.
    fn block(&mut self, bits: &mut Written, place: usize, [before, now, next]: [usize; 3], renew: bool) {
        let about = &self.tables.about;
        let shape = &self.tables.shapes[now];
        let (length, lowest) = (shape.length, self.tables.first);
        let fades = [before, next].map(|size| &self.tables.shapes[size.max(now)].window[..]);
        let mut pitches: Vec<Vec<f32>> = self.song.iter().map(|song| {
            // (Two frames of silence come before a song.)
            let from = place - length / 2;
            let sound = (from..from + length * 2).map(|at| at.checked_sub(about.frame() * 2).and_then(|at| song.get(at)).copied().unwrap_or(0.0));
            let mut faded = vec![0.0; length * 2];
            lay(&mut faded, &sound.collect::<Vec<f32>>(), fades);
            turned(&faded)
        }).collect();
        let joined = match &mut pitches[..] {
            [one, two] if !place.is_multiple_of(3) => {
                for (one, two) in one.iter_mut().zip(two) {
                    (*one, *two) = ((*one + *two) / 2.0, (*one - *two) / 2.0);
                }
                true
            }
            _ => false,
        };
        if about.channels == 2 {
            bits.put(u32::from(joined), 1);
        }
        let full = 32_768.0 / if about.version == 1 { (length as f32 / 2.0).sqrt() } else { 1.0 };
        let here: Vec<usize> = (0..about.channels).filter(|n| pitches[*n].iter().any(|pitch| pitch.abs() * full > 1.0)).collect();
        for n in 0..about.channels {
            bits.put(u32::from(here.contains(&n)), 1);
        }
        // The curves go in after how loud it all is, and that goes by them.
        let renew = now == 0 || renew || here.iter().any(|n| self.curves[*n].is_none());
        let mut curves = Written::default();
        for n in here.iter().filter(|_| renew) {
            let mut curve = vec![0.0; length];
            let most = if about.coded {
                let from = curves.at;
                for band in 0..shape.bands.len() {
                    match band {
                        0 if about.version == 1 => curves.put(26, 5),
                        _ => curves.code(&self.tables.curve, [60, 61, 59, 63, 57][(band + place) % 5]),
                    }
                }
                coded_curve(&mut Bits { bytes: &curves.bytes, at: from }, &mut curve, shape, &self.tables.curve, &self.tables.levels, about.version).unwrap()
            } else {
                // Points that lie evenly make a curve that is nearly flat.
                let from = curves.at;
                for (i, known) in SHAPES.iter().enumerate() {
                    let (even, wide) = (2.0 * (std::f32::consts::PI * (i + 1) as f32 / 11.0).cos(), if i == 0 || i >= 8 { 3 } else { 4 });
                    let nearest = (0..1 << wide).min_by(|a: &usize, b: &usize| (known[*a] - even).abs().total_cmp(&(known[*b] - even).abs()));
                    curves.put(nearest.unwrap() as u32, wide);
                }
                drawn_curve(&mut Bits { bytes: &curves.bytes, at: from }, &mut curve, &self.tables.waves)
            };
            self.curves[*n] = Some((curve, now, most));
        }
        // Each pitch by how much of its curve it is.
        let count = shape.end - lowest;
        let parts: Vec<Vec<f32>> = here.iter().map(|n| {
            let (curve, of, most) = self.curves[*n].as_ref().unwrap();
            (0..count).map(|i| -pitches[*n][lowest + i] * full / (curve[(i << now) >> of] / most)).collect()
        }).collect();
        if here.is_empty() {
            return;
        }
        let most = parts.iter().flatten().fold(0.0, |most: f32, part| most.max(part.abs()));
        let loud = (20.0 * (most / 400.0).log10()).ceil().max(1.0) as u32;
        let wide = match loud {
            ..15 => 13,
            ..32 => 12,
            ..40 => 11,
            ..45 => 10,
            _ => 9,
        };
        assert!(loud < 128);
        bits.put(loud - 1, 7);
        if now > 0 {
            bits.put(u32::from(renew), 1);
        }
        bits.copy(&curves, 0..curves.at);
        for n in 0..about.channels {
            if let Some(part) = here.iter().position(|here| *here == n).map(|at| &parts[at]) {
                let codes = &self.tables.codes[usize::from(n == 1 && joined)];
                let mut run = 0u16;
                for part in part {
                    let number = (part / 10f32.powf(loud as f32 * 0.05)).round() as i32;
                    let level = number.unsigned_abs() as u16;
                    if level == 0 {
                        run += 1;
                        continue;
                    }
                    match codes.runs.iter().skip(2).position(|known| *known == (run, level)) {
                        Some(at) => bits.code(&codes.codes, at as u16 + 2),
                        None => {
                            bits.code(&codes.codes, WRITTEN_OUT);
                            bits.put(u32::from(level), wide);
                            bits.put(u32::from(run), about.bits);
                        }
                    }
                    bits.put(u32::from(number > 0), 1);
                    run = 0;
                }
                if run > 0 {
                    bits.code(&codes.codes, NO_MORE);
                }
            }
            if about.version == 1 && about.channels == 2 {
                bits.put(0, bits.at.next_multiple_of(8) as u32 - bits.at as u32);
            }
        }
    }
}

/// A song as superframes, each with the first frame that begins in it or
/// after it.
fn encoded(way: &Way, song: &[Vec<f32>]) -> Vec<(usize, Vec<u8>)> {
    let about = About::new(&way.format()).unwrap();
    assert!(about.noisy_from().is_none());
    let count = 2 + song[0].len().div_ceil(about.frame());
    let blocks: [&[usize]; 5] = [&[0], &[1, 2, 2], &[2, 2, 2, 2], &[1, 1], &[2, 2, 1]];
    let frames = (0..count).map(|n| if about.sizes > 1 { blocks[n % 5] } else { blocks[0] }).collect();
    let (rest_bits, reservoir) = (about.rest_bits(), about.reservoir);
    let mut encoder = Encoder { tables: Stream::new(about), song, frames, curves: vec![None; song.len()] };
    if !reservoir {
        return (0..count).map(|n| (n, encoder.frame(n, n == 0).up_to(way.align))).collect();
    }
    let mut all = Vec::new();
    let (mut next, mut rest) = (0, Written::default());
    while next < count || rest.at > 0 {
        // Now and then no frame begins in one, though there is room.
        let most = if rest.at > 0 && all.len() % 5 == 3 { 0 } else { 15 };
        let mut bits = Written::default();
        bits.copy(&rest, 0..rest.at);
        let (before, room) = (std::mem::take(&mut rest).at, way.align * 8 - 8 - rest_bits as usize);
        let first = next;
        while next < count && next - first < most && bits.at < room {
            let frame = encoder.frame(next, next == first);
            let here = frame.at.min(room - bits.at);
            bits.copy(&frame, 0..here);
            rest.copy(&frame, here..frame.at);
            next += 1;
        }
        let mut whole = Written::default();
        whole.put(all.len() as u32 % 16, 4);
        whole.put((next - first) as u32, 4);
        assert!(before < 1 << rest_bits, "an end of {before} bits is too long");
        whole.put(before as u32, rest_bits);
        whole.copy(&bits, 0..bits.at);
        all.push((first, whole.up_to(way.align)));
    }
    all
}

/// How a file is put together.
#[derive(Clone, Copy, Debug)]
struct Put {
    /// The bytes of a packet.
    packet: usize,
    /// When its first object is due, in ms.
    begins: u64,
    /// It is what was kept of a broadcast, and says nothing of its length.
    live: bool,
    /// So many superframes to an object, and their pieces dealt out.
    spread: usize,
    /// Objects are packed several to a payload, without their sizes.
    small: bool,
}

const PLAIN: Put = Put { packet: 1600, begins: 3000, live: false, spread: 1, small: false };

/// Writes a file of it.
fn file(way: &Way, song: &[Vec<f32>], put: Put) -> Vec<u8> {
    let about = About::new(&way.format()).unwrap();
    let (frame, rate) = (about.frame() as u64, u64::from(way.rate));
    let superframes = encoded(way, song);
    let mut objects: Vec<(u64, Vec<u8>)> = superframes.chunks(put.spread).map(|all| {
        let begins = if about.reservoir { (all[0].0 as u64).saturating_sub(2) } else { all[0].0 as u64 };
        (put.begins + begins * frame * 1000 / rate, all.iter().flat_map(|(_, bytes)| bytes.clone()).collect())
    }).collect();
    let piece = way.align / 10;
    if put.spread > 1 {
        // Read by rows and written by columns.
        for (_, object) in objects.iter_mut().filter(|object| object.1.len() == put.spread * way.align) {
            let across = way.align / piece;
            let pieces = (0..put.spread * across).map(|n| &object[n * piece..][..piece]);
            let mut dealt: Vec<(usize, &[u8])> = pieces.enumerate().map(|(n, piece)| (n / put.spread + n % put.spread * across, piece)).collect();
            dealt.sort();
            *object = dealt.iter().flat_map(|(_, piece)| piece.iter().copied()).collect();
        }
    }

    let mut packets: Vec<Vec<u8>> = Vec::new();
    let (mut payloads, mut count) = (Vec::new(), 0);
    let mut close = |payloads: &mut Vec<u8>, count: &mut u64| {
        let empty = put.packet - 14 - payloads.len();
        let mut packet = fields(&[(0x82, 1), (0, 2), (0x11, 1), (0x5d, 1), (empty as u64, 2), (0, 4), (0, 2), (0x80 | *count, 1)]);
        packet.append(payloads);
        packet.resize(put.packet, 0);
        packets.push(packet);
        *count = 0;
    };
    if put.small {
        for (n, two) in objects.chunks(2).enumerate() {
            let step = two.get(1).map_or(0, |next| next.0 - two[0].0);
            let size: usize = two.iter().map(|object| object.1.len() + 1).sum();
            if payloads.len() + 10 + size > put.packet - 14 {
                close(&mut payloads, &mut count);
            }
            payloads.extend(fields(&[(0x81, 1), (n as u64, 1), (two[0].0, 4), (1, 1), (step, 1), (size as u64, 2)]));
            for (_, object) in two {
                payloads.push(object.len() as u8);
                payloads.extend(object);
            }
            count += 1;
        }
    } else {
        for (n, (when, object)) in objects.iter().enumerate() {
            let mut at = 0;
            while at < object.len() {
                let Some(room) = (put.packet - 14).checked_sub(payloads.len() + 17).filter(|room| *room > 0) else {
                    close(&mut payloads, &mut count);
                    continue;
                };
                let some = room.min(object.len() - at);
                payloads.extend(fields(&[(0x81, 1), (n as u64, 1), (at as u64, 4), (8, 1), (object.len() as u64, 4), (*when, 4), (some as u64, 2)]));
                payloads.extend(&object[at..at + some]);
                (at, count) = (at + some, count + 1);
            }
        }
    }
    close(&mut payloads, &mut count);

    let format = way.format();
    let told = if put.live { [0; 3] } else {
        let plays = (song[0].len() as u64 + 2 * frame) * 10_000_000 / rate;
        [packets.len() as u64, plays + put.begins * 10_000, plays]
    };
    let spread = fields(&[(put.spread as u64, 1), (way.align as u64, 2), (piece as u64, 2), (1, 2), (0, 1)]);
    let size = put.packet as u64;
    let facts = [(told[0], 8), (told[1], 8), (told[2], 8), (put.begins, 8), (u64::from(put.live), 4), (size, 4), (size, 4), (0, 4)];
    let object = |kind: [u8; 16], parts: &[&[u8]]| {
        let own = parts.concat();
        [&kind[..], &fields(&[(own.len() as u64 + 24, 8)]), &own].concat()
    };
    let facts = [vec![0; 32], fields(&facts)].concat();
    let sound = fields(&[(0, 8), (format.len() as u64, 4), (spread.len() as u64, 4), (1, 2), (0, 4)]);
    let header = [
        // (One of a kind that nobody knows comes first.)
        object([7; 16], &[&[1, 2, 3]]),
        object(FILE, &[&facts]),
        object(STREAM, &[&AUDIO, &SPREAD, &sound, &format, &spread]),
    ];
    let inside = header.concat();
    let data = fields(&[(50 + packets.len() as u64 * size, 8), (0, 8), (0, 8), (told[0], 8), (0x101, 2)]);
    [&HEADER[..], &fields(&[(inside.len() as u64 + 30, 8), (3, 4), (0x201, 2)]), &inside, &DATA, &data, &packets.concat()].concat()
}

/// Notes that come and go with every quarter of a second, louder and softer, and
/// in the second channel now the same ones, and now others.
fn song(way: &Way, seconds: f32) -> Vec<Vec<f32>> {
    let rate = way.rate as f32;
    let note = |at: usize, other: usize| {
        let quarter = at * 4 / way.rate as usize;
        let fade = (std::f32::consts::PI * (at * 4 % way.rate as usize) as f32 / rate).sin();
        let hz = 250.0 + 170.0 * ((quarter * 3 + other) % 11) as f32;
        let loud = if quarter % 6 == 4 { 0.005 } else { 0.1 + 0.05 * (quarter % 5) as f32 };
        loud * fade * (std::f32::consts::TAU * hz * at as f32 / rate).sin()
    };
    let other = |channel: usize, at: usize| if at * 2 / way.rate as usize % 2 == 1 { channel * 4 } else { 0 };
    (0..way.channels).map(|channel| (0..(rate * seconds) as usize).map(|at| note(at, other(channel, at))).collect()).collect()
}

/// The same as a plain file of it.
pub(crate) fn made(way: &Way, seconds: f32) -> Vec<u8> {
    file(way, &song(way, seconds), PLAIN)
}

/// What is heard of a file from a place in it, each channel by itself, and
/// which sample that begins with.
fn heard(file: &[u8], from: Option<f64>) -> (usize, Vec<Vec<f32>>) {
    let stream = MediaSourceStream::new(Box::new(Cursor::new(file.to_vec())), Default::default());
    let mut hint = Hint::new();
    hint.mime_type("audio/x-ms-wma");
    let mut reader = CONTAINERS.probe(&hint, stream, FormatOptions::default(), MetadataOptions::default()).unwrap();
    let params = reader.default_track(TrackType::Audio).unwrap().codec_params.as_ref().unwrap().audio().unwrap().clone();
    let mut decoder = CODECS.make_audio_decoder(&params, &AudioDecoderOptions::default()).unwrap();
    let mut begins = 0;
    if let Some(from) = from {
        let to = SeekTo::Time { time: Time::try_from_secs_f64(from).unwrap(), track_id: None };
        begins = reader.seek(SeekMode::Accurate, to).unwrap().actual_ts.get() as usize;
        decoder.reset();
    }
    (begins, all(&mut *reader, &mut *decoder))
}

/// All that comes, with no end of it in the middle of a sample.
fn all(reader: &mut dyn FormatReader, decoder: &mut dyn AudioDecoder) -> Vec<Vec<f32>> {
    let mut sound: Vec<Vec<f32>> = Vec::new();
    let mut block: Vec<f32> = Vec::new();
    while let Some(packet) = reader.next_packet().unwrap() {
        let decoded = decoder.decode(&packet).unwrap();
        let channels = decoded.spec().channels().count();
        sound.resize(channels, Vec::new());
        decoded.copy_to_vec_interleaved(&mut block);
        for (n, value) in block.iter().enumerate() {
            assert!(value.is_finite());
            sound[n % channels].push(*value);
        }
    }
    sound
}

/// How much of one sound isn't in another, as a share of the one.
fn apart(one: &[f32], other: &[f32]) -> f32 {
    let (off, whole) = one.iter().zip(other).fold((0.0, 0.0), |(off, whole), (a, b)| (off + (a - b).powi(2), whole + a * a));
    (off / whole).sqrt()
}

#[test]
fn every_table_of_codes_is_whole() {
    let pitches = PITCHES.iter().flatten().map(|(codes, levels)| (*codes, 2 + levels.iter().map(|many| usize::from(*many)).sum::<usize>()));
    for (written, count) in pitches.chain([(CURVE, 121), (GAINS, 37)]) {
        let codes = Codes::new(written);
        let mut numbers: Vec<usize> = codes.all.iter().map(|code| usize::from(code.1)).collect();
        numbers.sort();
        assert_eq!(numbers, (0..count).collect::<Vec<_>>());
        // No code is missing: together they take up all there is.
        assert_eq!(codes.all.iter().map(|code| 1u64 << (32 - code.2)).sum::<u64>(), 1 << 32);
        // And each is found again, however long it is.
        for (word, number, length) in &codes.all {
            let mut bits = Written::default();
            bits.put(word >> (32 - length), u32::from(*length));
            let mut bits = Bits { bytes: &bits.bytes, at: 0 };
            assert_eq!((codes.read(&mut bits), bits.at), (*number, usize::from(*length)));
        }
    }
}

#[test]
fn what_comes_out_is_what_went_in() {
    for way in &WAYS {
        let seconds = if way.rate > 8_000 { 0.25 } else { 1.5 };
        let song = song(way, seconds);
        let (_, sound) = heard(&file(way, &song, PLAIN), None);
        assert_eq!(sound.len(), way.channels);
        for (song, sound) in song.iter().zip(&sound) {
            // (The last frame is filled up, and one of silence comes after it.)
            assert!((0..8192).contains(&(sound.len() as i32 - song.len() as i32)), "{way:?}: {} of {}", sound.len(), song.len());
            assert!(apart(song, sound) < 0.02, "{way:?}: {} apart", apart(song, sound));
            assert!(sound[song.len()..].iter().all(|value| value.abs() < 0.01), "{way:?}");
        }
    }
}

#[test]
fn from_any_place_it_sounds_as_it_does_in_passing() {
    for way in WAYS.iter().filter(|way| way.rate == 8_000) {
        let file = file(way, &song(way, 3.0), Put { packet: 400, ..PLAIN });
        let (_, whole) = heard(&file, None);
        for tenth in [0, 1, 7, 12, 19, 28] {
            let wanted = tenth as f64 / 10.0;
            let (begins, sound) = heard(&file, Some(wanted));
            assert!(begins as f64 <= wanted * 8_000.0 && begins as f64 >= (wanted - 1.1) * 8_000.0, "{way:?}: {begins} for {wanted} s");
            for (whole, sound) in whole.iter().zip(&sound) {
                assert_eq!(sound.len(), whole.len() - begins, "{way:?} from {wanted} s");
                let most = whole[begins..].iter().zip(sound).fold(0.0, |most: f32, (a, b)| most.max((a - b).abs()));
                assert!(most < 1e-5, "{way:?} from {wanted} s: {most}");
            }
        }
    }
}

#[test]
fn a_file_may_be_put_together_otherwise() {
    let small = Way { channels: 1, align: 250, bytes: 3_906, ..WAYS[3] };
    let soft: Vec<Vec<f32>> = song(&small, 1.5).iter().map(|song| song.iter().map(|value| value / 100.0).collect()).collect();
    let (_, plain) = heard(&file(&WAYS[1], &song(&WAYS[1], 1.5), PLAIN), None);
    for put in [
        // Pieces of an object in many packets, and many objects in one.
        Put { packet: 200, ..PLAIN },
        Put { packet: 9000, ..PLAIN },
        Put { spread: 4, ..PLAIN },
        // What was kept of a broadcast begins with the time it had then.
        Put { begins: 175_287_309, live: true, ..PLAIN },
    ] {
        let (_, sound) = heard(&file(&WAYS[1], &song(&WAYS[1], 1.5), put), None);
        assert!(sound == plain, "{put:?}");
    }
    let sounds = [PLAIN, Put { small: true, ..PLAIN }].map(|put| heard(&file(&small, &soft, put), None).1);
    assert!(sounds[0] == sounds[1] && apart(&soft[0], &sounds[0][0]) < 0.02);
}

#[test]
fn what_is_missing_is_silent_and_the_rest_comes_at_its_time() {
    let way = &WAYS[1];
    let size = 400;
    let mut file = file(way, &song(way, 6.0), Put { packet: size, ..PLAIN });
    let (_, whole) = heard(&file, None);
    let from = file.len() % size;
    let packets = (file.len() - from) / size;
    // About two seconds in the middle.
    file[from + packets / 3 * size..from + packets * 2 / 3 * size].fill(0);
    let (_, sound) = heard(&file, None);
    assert_eq!(sound[0].len(), whole[0].len());
    let other: Vec<usize> = (0..whole[0].len()).filter(|at| (whole[0][*at] - sound[0][*at]).abs() > 1e-5).collect();
    let (first, last) = (other[0], other[other.len() - 1]);
    assert!(first > 12_000 && last < 36_000, "{first} to {last}");
    assert!(sound[0][first + 2048..last - 2048].iter().all(|value| *value == 0.0));
    // It ends early where the file does.
    file.truncate(from + packets / 3 * size + 100);
    assert!((first..first + 2048).contains(&heard(&file, None).1[0].len()));
}

#[test]
fn no_damage_makes_it_fail() {
    let mut chance = 7u32;
    let mut some = |most: usize| {
        chance = chance.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (chance >> 8) as usize % most
    };
    for way in WAYS.iter().filter(|way| way.rate == 8_000) {
        let whole = made(way, 1.0);
        for round in 0..20 {
            let mut file = whole.clone();
            for _ in 0..1 + some(30) {
                // (Half of them in its header, or close to it.)
                let at = if some(2) == 0 { some(400) } else { some(file.len()) };
                file[at] ^= 1 << some(8);
            }
            let stream = MediaSourceStream::new(Box::new(Cursor::new(file)), Default::default());
            let Ok(mut reader) = CONTAINERS.probe(&Hint::new(), stream, FormatOptions::default(), MetadataOptions::default()) else { continue };
            let params = reader.default_track(TrackType::Audio).unwrap().codec_params.as_ref().unwrap().audio().unwrap().clone();
            let Ok(mut decoder) = CODECS.make_audio_decoder(&params, &AudioDecoderOptions::default()) else { continue };
            if round % 2 == 1 {
                let to = SeekTo::Time { time: Time::try_from_secs_f64(some(10) as f64 / 10.0).unwrap(), track_id: None };
                let _ = reader.seek(SeekMode::Accurate, to);
                decoder.reset();
            }
            all(&mut *reader, &mut *decoder);
        }
    }
    // Bits that were never a song, in every kind of file there may be.
    for _ in 0..200 {
        let rate = [8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000][some(7)];
        let channels = 1 + some(2);
        let bytes = [rate / 20, rate / 8, rate / 3][some(3)] * channels as u32;
        let way = Way { version: 1 + some(2) as u32, channels, rate, bytes, align: 1 + some(3000), flags: some(32) as u32 };
        let mut params = AudioCodecParameters::new();
        params.for_codec(CODEC_ID_WMA).with_extra_data(way.format().into());
        let mut decoder = CODECS.make_audio_decoder(&params, &AudioDecoderOptions::default()).unwrap();
        for n in 0..4 {
            let superframe: Vec<u8> = (0..way.align).map(|_| some(256) as u8).collect();
            let packet = Packet::new(0, Timestamp::new(n * 2048), Duration::new(2048), superframe);
            let mut block: Vec<f32> = Vec::new();
            decoder.decode(&packet).unwrap().copy_to_vec_interleaved(&mut block);
            assert!(block.iter().all(|value| value.is_finite()), "{way:?}");
        }
    }
}

#[test]
fn only_what_is_known_is_opened() {
    let about = |change: fn(&mut Way)| {
        let mut way = WAYS[0];
        change(&mut way);
        About::new(&way.format()).is_ok()
    };
    assert!(about(|_| {}));
    // Windows Media Audio Professional, and the voice and lossless formats.
    assert!(![3, 4, 10].map(|version| { let mut way = WAYS[0]; way.version = version; About::new(&way.format()).is_ok() }).contains(&true));
    assert!(!about(|way| way.channels = 6));
    assert!(!about(|way| way.channels = 0));
    assert!(!about(|way| way.rate = 96_000));
    assert!(!about(|way| way.rate = 0));
    assert!(!about(|way| way.align = 0));
    assert!(!about(|way| way.bytes = 0));
    assert!(!about(|way| way.bytes = 1_000_000));
    // One that is encrypted says so in the number of its stream.
    let mut file = made(&WAYS[1], 0.3);
    let stream = file.windows(16).position(|mark| mark == STREAM).unwrap();
    file[stream + 24 + 49] |= 0x80;
    let stream = MediaSourceStream::new(Box::new(Cursor::new(file)), Default::default());
    assert!(CONTAINERS.probe(&Hint::new(), stream, FormatOptions::default(), MetadataOptions::default()).is_err());
}
