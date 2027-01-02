// SPDX-License-Identifier: LGPL-2.1-or-later

//! Windows Media Audio, versions 1 and 2, taken apart into samples.
//!
//! The format is as FFmpeg worked it out, and this is its decoder written
//! again in Rust, and changed, in 2027: `libavcodec/wma.c` and `wmadec.c` of
//! n7.1, Copyright (c) 2002 The FFmpeg Project.
//!
//! The sound is cut into overlapping blocks, and each block is written as how
//! much of every pitch is in it (an MDCT). The pitches are in bands. A curve
//! says how loud each band is at most, and the rest is small whole numbers,
//! most of them zero, in codes that are shorter for those that come up more.
//! At low bit rates, high bands that are as good as noise are written only as
//! how loud a noise to make.
//!
//! Blocks make up frames of one length, and frames superframes, whose length
//! in bytes never changes. In most files a frame may begin in one superframe
//! and end in the next (the reservoir).

use symphonia::core::audio::layouts::{CHANNEL_LAYOUT_MONO, CHANNEL_LAYOUT_STEREO};
use symphonia::core::audio::{AsGenericAudioBufferRef, Audio, AudioBuffer, AudioMut, AudioSpec, GenericAudioBufferRef};
use symphonia::core::codecs::CodecInfo;
use symphonia::core::codecs::audio::well_known::CODEC_ID_WMA;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions, FinalizeResult};
use symphonia::core::codecs::registry::{RegisterableAudioDecoder, SupportedAudioCodec};
use symphonia::core::dsp::mdct::Imdct;
use symphonia::core::errors::{Result, decode_error, unsupported_error};
use symphonia::core::packet::PacketRef;

use super::tables::{BANDS, CRITICAL, CURVE, GAINS, PITCHES, SHAPES};

#[cfg(test)]
pub(super) mod tests;

/// The shortest block is 2 to this.
const SHORTEST: u32 = 7;
/// How much noise there is before it comes again.
const NOISE: usize = 8192;
/// Louder than any sound is, in the steps that loudness is written in.
const LOUDEST: u32 = 400;

/// What a file says of the sound in it.
#[derive(Clone, Debug)]
pub(super) struct About {
    version: u32,
    pub(super) channels: usize,
    pub(super) rate: u32,
    /// Bits a second.
    pub(super) bit_rate: u32,
    /// The bytes of one superframe.
    pub(super) align: usize,
    /// The curve is written in codes, and not as ten numbers.
    coded: bool,
    /// A frame may begin in one superframe and end in the next.
    pub(super) reservoir: bool,
    /// The samples of a frame, as a power of 2.
    bits: u32,
    /// How many lengths a block may have: a frame's, half of that, and so on.
    sizes: usize,
}

impl About {
    /// Reads Microsoft's WAVEFORMATEX: fixed fields, and then a few bytes
    /// that are the format's own.
    pub(super) fn new(format: &[u8]) -> Result<About> {
        let two = |at: usize| format.get(at..at + 2).map_or(0, |b| u32::from(u16::from_le_bytes([b[0], b[1]])));
        let four = |at: usize| two(at) | two(at + 2) << 16;
        let (version, own) = match two(0) {
            0x160 => (1, 18 + 2),
            0x161 => (2, 18 + 4),
            _ => return unsupported_error("wma: not version 1 or 2"),
        };
        let (channels, rate, align) = (two(2), four(4), two(12) as usize);
        let bit_rate = four(8).saturating_mul(8);
        if !(1..=2).contains(&channels) || !(1..=50_000).contains(&rate) || bit_rate == 0 || align == 0 {
            return unsupported_error("wma: not a sound that is known");
        }
        // (Each sample of a channel takes a few bits. Of more there are only
        // files that aren't what they say.)
        if bit_rate / channels / rate > 32 {
            return unsupported_error("wma: more bits than a sound has");
        }
        let flags = two(own);
        let extra = two(16);
        let coded = flags & 1 != 0;
        let varied = flags & 4 != 0 && !(version == 2 && extra >= 8 && flags == 0xd);
        let bits = match rate {
            ..=16_000 => 9,
            ..=22_050 => 10,
            ..=32_000 if version == 1 => 10,
            _ => 11,
        };
        let shorter = (flags >> 3 & 3) + 1 + if bit_rate / channels >= 32_000 { 2 } else { 0 };
        let sizes = if varied { shorter.min(bits - SHORTEST) as usize + 1 } else { 1 };
        Ok(About { version, channels: channels as usize, rate, bit_rate, align, coded, reservoir: flags & 2 != 0, bits, sizes })
    }

    /// The samples of a frame.
    pub(super) fn frame(&self) -> usize {
        1 << self.bits
    }

    /// Bits to a sample of one channel. (What is worked out from it has to
    /// come out the same as in the encoder, to the last digit.)
    fn each(&self) -> f64 {
        f64::from(self.bit_rate as f32 / (self.channels as f32 * self.rate as f32))
    }

    /// The same, as it is reckoned with for two channels, which share much.
    fn apart(&self) -> f64 {
        if self.channels == 2 { f64::from((self.each() * 1.6) as f32) } else { self.each() }
    }

    /// How many bits say how long the end of a frame is.
    fn rest_bits(&self) -> u32 {
        let bytes = (self.each() * self.frame() as f64 / 8.0 + 0.5) as u32;
        bytes.max(1).ilog2() + 5
    }

    /// From which pitch on bands may be left to noise, in Hz, where any are.
    fn noisy_from(&self) -> Option<f64> {
        let (each, apart) = (self.each(), self.apart());
        let near = if self.version == 2 {
            [44_100, 22_050, 16_000, 11_025, 8_000].into_iter().find(|near| self.rate >= *near).unwrap_or(self.rate)
        } else {
            self.rate
        };
        let share = match near {
            44_100 if apart >= 0.61 => return None,
            44_100 => 0.4,
            22_050 if apart >= 1.16 => return None,
            22_050 if apart >= 0.72 => 0.7,
            22_050 => 0.6,
            16_000 if each > 0.5 => 0.5,
            16_000 => 0.3,
            11_025 => 0.7,
            8_000 if each <= 0.625 => 0.5,
            8_000 if each > 0.75 => return None,
            8_000 => 0.65,
            _ if each >= 0.8 => 0.75,
            _ if each >= 0.6 => 0.6,
            _ => 0.5,
        };
        Some(f64::from(self.rate) * 0.5 * share)
    }
}

/// Bytes read bit by bit. Beyond their end there are zeros.
struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    /// The next bits, from the top of a word: 25 of them at least.
    fn look(&self) -> u32 {
        let next = self.bytes.get(self.at >> 3..).unwrap_or_default();
        let word = match next.first_chunk() {
            Some(four) => u32::from_be_bytes(*four),
            None => next.iter().enumerate().fold(0, |word, (i, byte)| word | u32::from(*byte) << (24 - 8 * i)),
        };
        word << (self.at & 7)
    }

    /// The next `n` bits as a number: 1 to 25 of them.
    fn take(&mut self, n: u32) -> u32 {
        let value = self.look() >> (32 - n);
        self.at += n as usize;
        value
    }

    fn one(&mut self) -> bool {
        self.take(1) == 1
    }

    fn left(&self) -> usize {
        (self.bytes.len() * 8).saturating_sub(self.at)
    }
}

/// How many bits of a code are looked up at once: few codes are longer.
const QUICK: u32 = 9;

/// A table of codes, none of which begins another.
struct Codes {
    /// By the next bits: the number a code stands for, and the code's length,
    /// or none where it is a longer one.
    quick: Vec<(u16, u8)>,
    /// Each code from the top of a word, in order, with the same.
    all: Vec<(u32, u16, u8)>,
}

impl Codes {
    /// From a string of `tables.rs`.
    fn new(written: &str) -> Codes {
        let digit = |c: u8| match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'z' => c - b'a' + 10,
            _ => c - b'A' + 36,
        };
        let mut next = 0u32;
        let mut all = Vec::with_capacity(written.len() / 3);
        for code in written.as_bytes().chunks_exact(3) {
            let length = digit(code[0]);
            all.push((next, u16::from(digit(code[1])) * 62 + u16::from(digit(code[2])), length));
            // (After the last one this comes around to zero.)
            next = next.wrapping_add(1 << (32 - u32::from(length)));
        }
        let mut codes = Codes { quick: Vec::new(), all };
        codes.quick = (0..1 << QUICK)
            .map(|begins| codes.find(begins << (32 - QUICK)))
            .map(|(number, length)| if u32::from(length) <= QUICK { (number, length) } else { (0, 0) })
            .collect();
        codes
    }

    /// The code that a word begins with.
    fn find(&self, word: u32) -> (u16, u8) {
        let after = self.all.partition_point(|(code, ..)| *code <= word);
        let (_, number, length) = self.all[after - 1];
        (number, length)
    }

    fn read(&self, bits: &mut Bits) -> u16 {
        let word = bits.look();
        let (number, length) = match self.quick[(word >> (32 - QUICK)) as usize] {
            (_, 0) => self.find(word),
            found => found,
        };
        bits.at += usize::from(length);
        number
    }
}

/// The codes of the pitches: each stands for how many zeros come first, and
/// how loud the pitch after them is. Two of them mean something else: that
/// both are written out, and that there are no more.
struct Pitches {
    codes: Codes,
    runs: Vec<(u16, u16)>,
}

const WRITTEN_OUT: u16 = 0;
const NO_MORE: u16 = 1;

impl Pitches {
    fn new((codes, levels): (&str, &[u16])) -> Pitches {
        let runs = (1..).zip(levels).flat_map(|(level, many)| (0..*many).map(move |run| (run, level)));
        Pitches { codes: Codes::new(codes), runs: [(0, 0); 2].into_iter().chain(runs).collect() }
    }
}

/// What goes with one length of block.
struct Shape {
    length: usize,
    /// How wide each band is.
    bands: Vec<usize>,
    /// From here on a band may be left to noise, and from `end` on all is.
    start: usize,
    end: usize,
    /// How much of each band is between the two.
    highs: Vec<usize>,
    /// How it fades in.
    window: Vec<f32>,
    turn: Imdct,
}

impl Shape {
    /// The `n`th, which is as long as a frame halved that many times.
    fn new(about: &About, n: usize) -> Shape {
        let (length, rate) = (about.frame() >> n, u64::from(about.rate));
        let known = BANDS.iter().find(|(from, _)| about.version == 2 && about.rate >= *from);
        let known = known.and_then(|(_, bands)| bands.get((about.bits - SHORTEST) as usize - n));
        let mut bands = known.map_or(Vec::new(), |bands| bands.to_vec());
        if known.is_none() {
            let mut last = 0;
            for hz in CRITICAL {
                let at = length as u64 * 2 * u64::from(hz);
                let ends = if about.version == 1 { (at + rate / 2) / rate } else { (at + rate * 2) / (4 * rate) * 4 };
                let ends = length.min(ends as usize);
                if about.version == 1 || ends > last {
                    bands.push(ends - last);
                }
                if ends == length {
                    break;
                }
                last = ends;
            }
        }
        let end = (about.frame() - about.frame() * 9 / 100) >> n;
        let start = about.noisy_from().map_or(end, |hz| ((length * 2) as f64 * hz / f64::from(about.rate) + 0.5) as usize);
        let mut place = 0;
        let highs = bands.iter().filter_map(|band| {
            let from = start.max(place);
            place += band;
            place.min(end).checked_sub(from).filter(|wide| *wide > 0)
        });
        Shape {
            highs: highs.collect(),
            window: (0..length).map(|i| ((i as f64 + 0.5) * std::f64::consts::PI / (2 * length) as f64).sin() as f32).collect(),
            // (A sample is a 32,768th of what it is written as, and upside
            // down by the library's reckoning.)
            turn: Imdct::new_scaled(length, -1.0 / 32_768.0),
            length,
            bands,
            start,
            end,
        }
    }
}

/// One channel's.
struct Part {
    /// Two frames of samples: the first is done once its last block is laid,
    /// and the second is what the next frame is laid upon.
    out: Vec<f32>,
    /// How loud each pitch may be, for a block of the length `curve_of` names,
    /// and the loudest of them.
    curve: Vec<f32>,
    curve_of: Option<usize>,
    most: f32,
    /// The pitches as they are written, and then as they are.
    numbers: Vec<f32>,
    pitches: Vec<f32>,
    /// It has anything in this block.
    here: bool,
    /// How many pitches are written.
    count: usize,
    /// Of each high band, how loud the noise in it is, if that is all there is.
    noise: Vec<Option<i32>>,
}

/// What can be read, one superframe after another.
struct Stream {
    about: About,
    shapes: Vec<Shape>,
    /// The lowest pitch that is written.
    first: usize,
    codes: [Pitches; 2],
    curve: Codes,
    gains: Codes,
    /// Each pitch's part in the curve, where that is ten numbers.
    waves: Vec<f32>,
    /// Every level a band of a coded curve may have.
    levels: Vec<f32>,
    /// Some bands may be only noise, and the rest has a little of it.
    noisy: bool,
    noise: Vec<f32>,
    noise_at: usize,
    noise_level: f64,
    parts: Vec<Part>,
    block: Vec<f32>,
    /// The lengths of the block before, of this one, and of the next, and
    /// whether they are to be told from the start.
    sizes: [usize; 3],
    fresh: bool,
    /// The beginning of a frame that ends in the next superframe, where one is
    /// known, and how many bits of its first byte aren't its own.
    kept: Option<Vec<u8>>,
    skip: usize,
}

/// The levels of a coded curve go from this one up.
const QUIETEST: i32 = -60;

impl Stream {
    fn new(about: About) -> Stream {
        let frame = about.frame();
        let apart = about.apart();
        let kind = match about.rate {
            32_000.. if apart < 0.72 => 0,
            32_000.. if apart < 1.16 => 1,
            _ => 2,
        };
        let noise_level = if about.coded { 0.02 } else { 0.04 };
        let mut seed = 1i32;
        let noise = || {
            seed = seed.wrapping_mul(314_159).wrapping_add(1);
            (f64::from(seed) / 2f64.powi(31) * 3f64.sqrt() * noise_level) as f32
        };
        let part = || Part {
            out: vec![0.0; frame * 2],
            curve: vec![0.0; frame],
            curve_of: None,
            most: 1.0,
            numbers: vec![0.0; frame],
            pitches: vec![0.0; frame],
            here: false,
            count: 0,
            noise: Vec::new(),
        };
        Stream {
            shapes: (0..about.sizes).map(|n| Shape::new(&about, n)).collect(),
            first: if about.version == 1 { 3 } else { 0 },
            codes: PITCHES[kind].map(Pitches::new),
            curve: Codes::new(CURVE),
            gains: Codes::new(GAINS),
            waves: (0..frame).map(|i| (2.0 * (std::f64::consts::PI * i as f64 / frame as f64).cos()) as f32).collect(),
            levels: (QUIETEST..=95).map(|level| 10f64.powf(f64::from(level) / 16.0) as f32).collect(),
            noisy: about.noisy_from().is_some(),
            noise: std::iter::repeat_with(noise).take(NOISE).collect(),
            noise_at: 0,
            noise_level,
            parts: (0..about.channels).map(|_| part()).collect(),
            block: vec![0.0; frame * 2],
            sizes: [0; 3],
            fresh: true,
            kept: None,
            skip: 0,
            about,
        }
    }

    /// Forgets what came before, to go on from somewhere else.
    fn reset(&mut self) {
        self.kept = None;
        self.fresh = true;
        for part in &mut self.parts {
            part.out.fill(0.0);
            part.curve_of = None;
        }
    }

    /// Reads one superframe and gives the frames that end in it, one after
    /// another. Where the first began before, and that isn't known, there is
    /// nothing to give in its place.
    fn superframe(&mut self, bytes: &[u8], mut give: impl FnMut(&[Part])) -> Result<()> {
        let mut bits = Bits { bytes, at: 0 };
        if !self.about.reservoir {
            self.frame(&mut bits)?;
            give(&self.parts);
            self.on();
            return Ok(());
        }
        // Its number, how many frames begin in it, and how many of its bits
        // are the end of one that began before. The last to begin is only
        // whole with the next superframe. (FFmpeg takes that number for the
        // frames that end in it, and so loses one where none begins.)
        bits.at = 4;
        let begin = bits.take(4);
        let rest = bits.take(self.about.rest_bits()) as usize;
        if rest > bits.left() || begin == 0 && rest == 0 {
            return decode_error("wma: a superframe that can't be");
        }
        let start = bits.at + rest;
        if let Some(mut whole) = self.kept.take().filter(|kept| rest > 0 || !kept.is_empty()) {
            for from in (0..rest).step_by(8) {
                let some = (rest - from).min(8) as u32;
                whole.push((bits.take(some) << (8 - some)) as u8);
            }
            self.frame(&mut Bits { bytes: &whole, at: self.skip })?;
            give(&self.parts);
            self.on();
        }
        bits.at = start;
        self.fresh = true;
        for _ in 1..begin {
            self.frame(&mut bits)?;
            give(&self.parts);
            self.on();
        }
        if begin > 0 {
            self.skip = bits.at & 7;
            self.kept = Some(bytes.get(bits.at >> 3..).unwrap_or_default().to_vec());
        }
        Ok(())
    }

    /// Reads the last frame to begin, if the rest of it isn't to come: what
    /// there is may be all of it. Nothing is changed where it isn't.
    fn last(&mut self) -> bool {
        let Some(whole) = self.kept.take() else { return false };
        let before: Vec<Vec<f32>> = self.parts.iter().map(|part| part.out.clone()).collect();
        let mut bits = Bits { bytes: &whole, at: self.skip };
        let read = self.frame(&mut bits).is_ok() && bits.at <= whole.len() * 8;
        if !read {
            for (part, out) in self.parts.iter_mut().zip(before) {
                part.out = out;
            }
        }
        read
    }

    /// Makes room for the next frame.
    fn on(&mut self) {
        let frame = self.about.frame();
        for part in &mut self.parts {
            part.out.copy_within(frame.., 0);
            part.out[frame..].fill(0.0);
        }
    }

    fn frame(&mut self, bits: &mut Bits) -> Result<()> {
        let mut place = 0;
        while place < self.about.frame() {
            place += self.block(bits, place)?;
        }
        Ok(())
    }

    /// Reads the block that begins at `place` in its frame, and says how long
    /// it is.
    fn block(&mut self, bits: &mut Bits, place: usize) -> Result<usize> {
        if self.about.sizes > 1 {
            let wide = (self.about.sizes - 1).ilog2() + 1;
            if std::mem::take(&mut self.fresh) {
                self.sizes = [0, bits.take(wide) as usize, bits.take(wide) as usize];
            }
            let [_, before, now] = self.sizes;
            self.sizes = [before, now, bits.take(wide) as usize];
            if self.sizes.iter().any(|size| *size >= self.shapes.len()) {
                return decode_error("wma: a block of no known length");
            }
        }
        let [before, now, next] = self.sizes;
        let length = self.shapes[now].length;
        if place + length > self.about.frame() {
            return decode_error("wma: a block too many");
        }
        let joined = self.parts.len() == 2 && bits.one();
        for part in &mut self.parts {
            part.here = bits.one();
        }
        if self.parts.iter().any(|part| part.here) {
            self.pitches(bits, now, joined)?;
        }
        for n in 0..self.parts.len() {
            let part = &mut self.parts[n];
            if part.here {
                self.shapes[now].turn.imdct(&part.pitches[..length], &mut self.block[..length * 2]);
            } else if !(joined && n == 1) {
                self.block[..length * 2].fill(0.0);
            }
            // (With the two joined, a second that is silent is the same as the
            // first.)
            let from = self.about.frame() / 2 + place - length / 2;
            let fades = [before, next].map(|size| &self.shapes[size.max(now)].window[..]);
            lay(&mut part.out[from..from + length * 2], &self.block[..length * 2], fades);
        }
        Ok(length)
    }

    /// Reads what is in a block, and works out its pitches.
    fn pitches(&mut self, bits: &mut Bits, size: usize, joined: bool) -> Result<()> {
        let shape = &self.shapes[size];
        let mut loud = 1;
        loop {
            if bits.left() < 7 {
                return decode_error("wma: it ends in a block");
            }
            let more = bits.take(7);
            loud += more;
            if more < 127 {
                break;
            }
        }
        if loud > LOUDEST {
            return decode_error("wma: louder than any sound");
        }
        for part in self.parts.iter_mut().filter(|part| part.here) {
            part.count = shape.end - self.first;
            part.noise.clear();
            if self.noisy {
                for wide in &shape.highs {
                    let left = bits.one();
                    part.noise.push(left.then_some(0));
                    part.count -= if left { *wide } else { 0 };
                }
            }
        }
        for part in self.parts.iter_mut().filter(|part| part.here) {
            let mut last = None;
            for noise in part.noise.iter_mut().flatten() {
                *noise = match last {
                    None => bits.take(7) as i32 - 19,
                    Some(last) => last + i32::from(self.gains.read(bits)) - 18,
                };
                last = Some(*noise);
                if *noise > LOUDEST as i32 / 2 {
                    return decode_error("wma: a noise louder than any");
                }
            }
        }
        // A short block may go by the curve of the one before.
        if size == 0 || bits.one() {
            for part in self.parts.iter_mut().filter(|part| part.here) {
                let curve = &mut part.curve[..shape.length];
                part.most = if self.about.coded {
                    coded_curve(bits, curve, shape, &self.curve, &self.levels, self.about.version)?
                } else {
                    drawn_curve(bits, curve, &self.waves)
                };
                part.curve_of = Some(size);
            }
        }
        let wide = match loud {
            ..15 => 13,
            ..32 => 12,
            ..40 => 11,
            ..45 => 10,
            _ => 9,
        };
        for (n, part) in self.parts.iter_mut().enumerate() {
            if part.here {
                let codes = &self.codes[usize::from(n == 1 && joined)];
                numbers(bits, codes, &mut part.numbers[..shape.length], part.count, [wide, self.about.bits])?;
            }
            if self.about.version == 1 && self.about.channels == 2 {
                bits.at = bits.at.next_multiple_of(8);
            }
        }
        let mut scale = 2.0 / shape.length as f32;
        if self.about.version == 1 {
            scale *= (shape.length as f32 / 2.0).sqrt();
        }
        for part in self.parts.iter_mut().filter(|part| part.here) {
            // One that goes by its last curve is silent where that was before
            // the reading began.
            let Some(curve_of) = part.curve_of else {
                part.pitches[..shape.length].fill(0.0);
                continue;
            };
            let plain = 10f32.powf(loud as f32 * 0.05) / part.most * scale;
            // How far along the curve so many pitches of this block are.
            let along = |i: usize| (i << size) >> curve_of;
            if !self.noisy {
                part.pitches[..shape.length].fill(0.0);
                let out = &mut part.pitches[self.first..];
                for (i, (out, number)) in out.iter_mut().zip(&part.numbers[..part.count]).enumerate() {
                    *out = number * part.curve[along(i)] * plain;
                }
                continue;
            }
            let (noise, noise_at) = (&self.noise, &mut self.noise_at);
            let mut some = || {
                let value = noise[*noise_at];
                *noise_at = (*noise_at + 1) % NOISE;
                value
            };
            let (lowest, out) = part.pitches[..shape.length].split_at_mut(self.first);
            for (i, out) in lowest.iter_mut().enumerate() {
                *out = some() * part.curve[along(i)] * plain;
            }
            // How strong each band that is only noise would be by the curve.
            let mut from = along(shape.start);
            let powers: Vec<f32> = shape.highs.iter().map(|wide| {
                let band = &part.curve[from..];
                from += along(*wide);
                (0..*wide).map(|i| band[along(i)].powi(2)).sum::<f32>() / *wide as f32
            }).collect();
            let last = part.noise.iter().rposition(|noise| noise.is_some()).map_or(1.0, |last| powers[last]);
            let mut from = along(self.first);
            let mut numbers = part.numbers.iter();
            let mut rest = out;
            let bands = shape.highs.iter().zip(&part.noise).zip(&powers).map(|((wide, noise), power)| (*wide, *noise, *power));
            for (wide, noise, power) in std::iter::once((shape.start - self.first, None, 0.0)).chain(bands) {
                let (out, after) = rest.split_at_mut(wide);
                rest = after;
                let band = &part.curve[from..];
                from += along(wide);
                if let Some(gain) = noise {
                    let much = (power / last).sqrt() * 10f32.powf(gain as f32 * 0.05) / (part.most * self.noise_level as f32) * scale;
                    for (i, out) in out.iter_mut().enumerate() {
                        *out = some() * band[along(i)] * much;
                    }
                } else {
                    for ((i, out), number) in out.iter_mut().enumerate().zip(&mut numbers) {
                        *out = (number + some()) * band[along(i)] * plain;
                    }
                }
            }
            let top = plain * part.curve[from.saturating_sub(along(1).max(1))];
            for out in rest {
                *out = some() * top;
            }
        }
        if joined && self.parts[1].here {
            let [one, two] = &mut self.parts[..] else { return Ok(()) };
            if !std::mem::replace(&mut one.here, true) {
                one.pitches[..shape.length].fill(0.0);
            }
            for (one, two) in one.pitches[..shape.length].iter_mut().zip(&mut two.pitches) {
                (*one, *two) = (*one + *two, *one - *two);
            }
        }
        Ok(())
    }
}

/// A curve of steps, one to a band, each written as how much louder it is
/// than the one before. Says how loud the loudest is, and a band too narrow
/// for a pitch of a short block counts as well.
fn coded_curve(bits: &mut Bits, curve: &mut [f32], shape: &Shape, codes: &Codes, levels: &[f32], version: u32) -> Result<f32> {
    let mut level = 36;
    let mut place = 0;
    let mut most = 0.0;
    for (n, wide) in shape.bands.iter().enumerate() {
        if place >= curve.len() {
            break;
        }
        if version == 1 && n == 0 {
            level = bits.take(5) as i32 + 10;
        } else {
            level += i32::from(codes.read(bits)) - 60;
        }
        let Some(loud) = usize::try_from(level - QUIETEST).ok().and_then(|at| levels.get(at)) else {
            return decode_error("wma: a curve out of range");
        };
        curve[place..place + wide].fill(*loud);
        place += wide;
        most = loud.max(most);
    }
    Ok(most)
}

/// A smooth curve, drawn through ten numbers. Says how loud it is at most.
fn drawn_curve(bits: &mut Bits, curve: &mut [f32], waves: &[f32]) -> f32 {
    let points: [f32; 10] = std::array::from_fn(|i| SHAPES[i][bits.take(if i == 0 || i >= 8 { 3 } else { 4 }) as usize]);
    for (level, wave) in curve.iter_mut().zip(waves) {
        let (mut p, mut q) = (0.5, 0.5);
        for two in points.chunks_exact(2) {
            q *= wave - two[0];
            p *= wave - two[1];
        }
        let sum = p * p * (2.0 - wave) + q * q * (2.0 + wave);
        *level = 1.0 / sum.max(f32::MIN_POSITIVE).sqrt().sqrt();
    }
    curve.iter().fold(0.0, |most, level| most.max(*level))
}

/// The pitches of one channel as they are written, `count` at most. Those
/// written out take so many bits for how loud they are, and so many for how
/// many zeros come first.
fn numbers(bits: &mut Bits, codes: &Pitches, out: &mut [f32], count: usize, [loud, far]: [u32; 2]) -> Result<()> {
    out.fill(0.0);
    let mut i = 0;
    while i < count {
        let level = match codes.codes.read(bits) {
            NO_MORE => break,
            WRITTEN_OUT => {
                let level = bits.take(loud);
                i += bits.take(far) as usize;
                level as f32
            }
            code => {
                let (run, level) = codes.runs[usize::from(code)];
                i += usize::from(run);
                f32::from(level)
            }
        };
        let level = if bits.one() { level } else { -level };
        match out.get_mut(i) {
            Some(out) if i < count => *out = level,
            _ => return decode_error("wma: more pitches than fit"),
        }
        i += 1;
    }
    Ok(())
}

/// Lays a block among its neighbors: where two meet, one fades out as the
/// other fades in, over the length of the shorter.
fn lay(out: &mut [f32], block: &[f32], [fade_in, fade_out]: [&[f32]; 2]) {
    let length = block.len() / 2;
    let (first, second) = block.split_at(length);
    let (out_first, out_second) = out.split_at_mut(length);
    let (from, to) = ((length - fade_in.len()) / 2, (length + fade_in.len()) / 2);
    for ((out, value), fade) in out_first[from..to].iter_mut().zip(&first[from..to]).zip(fade_in) {
        *out += value * fade;
    }
    out_first[to..].copy_from_slice(&first[to..]);
    let (from, to) = ((length - fade_out.len()) / 2, (length + fade_out.len()) / 2);
    out_second[..from].copy_from_slice(&second[..from]);
    for ((out, value), fade) in out_second[from..to].iter_mut().zip(&second[from..to]).zip(fade_out.iter().rev()) {
        *out = value * fade;
    }
    out_second[to..].fill(0.0);
}

/// The decoder as Symphonia knows it. Its packets come from `asf.rs`: each is
/// one superframe and says where in the song it belongs, if it is the first
/// to be read. An empty one stands for what isn't there, or comes after the
/// last.
///
/// What can't be read is silent, so that the song goes on at its own time. At
/// its start the first two frames are left out, which an encoder puts before
/// it, and elsewhere the first one, since a frame needs the one before it to
/// be whole.
pub(super) struct WmaDecoder {
    params: AudioCodecParameters,
    stream: Stream,
    buf: AudioBuffer<f32>,
    /// What comes next is the first to be read, or the first again.
    begins: bool,
    /// Frames of it that are not whole, and samples that are left out.
    halves: usize,
    early: usize,
    /// Where in the song the next sample belongs, once one has come.
    at: Option<i64>,
}

const INFO: CodecInfo = CodecInfo { short_name: "wma", long_name: "Windows Media Audio, versions 1 and 2", profiles: &[] };

impl WmaDecoder {
    /// Room for so many more samples, all silent, and where they begin.
    fn silence(buf: &mut AudioBuffer<f32>, samples: usize) -> usize {
        let from = buf.frames();
        buf.grow_capacity(from + samples);
        buf.render_silence(Some(samples));
        from
    }
}

impl AudioDecoder for WmaDecoder {
    fn reset(&mut self) {
        self.stream.reset();
        (self.begins, self.at) = (true, None);
    }

    fn codec_info(&self) -> &CodecInfo {
        &INFO
    }

    fn codec_params(&self) -> &AudioCodecParameters {
        &self.params
    }

    fn decode_ref(&mut self, packet: &PacketRef<'_>) -> Result<GenericAudioBufferRef<'_>> {
        let (frame, rate) = (self.stream.about.frame(), i64::from(self.stream.about.rate));
        self.buf.clear();
        let over = packet.data.is_empty();
        if self.begins && !over {
            // What came before, if anything did, ends somewhere else. (A file
            // is not believed that is silent for more than ten seconds.)
            let place = packet.pts.get();
            let silent = self.at.map_or(0, |at| place.saturating_sub(at).clamp(0, rate * 10));
            Self::silence(&mut self.buf, silent as usize);
            self.at.get_or_insert(place);
            (self.begins, self.halves) = (false, 1);
            self.early = if place <= 0 { frame * 2 } else { frame };
        }
        let (buf, halves) = (&mut self.buf, &mut self.halves);
        let mut give = |parts: &[Part]| {
            let from = Self::silence(buf, frame);
            if *halves > 0 {
                *halves -= 1;
                return;
            }
            for (n, part) in parts.iter().enumerate() {
                if let Some(out) = buf.plane_mut(n) {
                    out[from..].copy_from_slice(&part.out[..frame]);
                }
            }
        };
        if over {
            // What is still to sound after the last one.
            if !self.begins {
                if self.stream.last() {
                    give(&self.stream.parts);
                    self.stream.on();
                }
                give(&self.stream.parts);
            }
        } else if packet.data.len() != self.stream.about.align || self.stream.superframe(packet.data, give).is_err() {
            self.buf.clear();
            self.early = 0;
            self.begins = true;
        }
        if over || self.begins {
            self.stream.reset();
            self.begins = true;
        }
        let early = self.early.min(self.buf.frames());
        self.early -= early;
        self.buf.trim(early, 0);
        if let Some(at) = &mut self.at {
            *at += self.buf.frames() as i64;
        }
        Ok(self.buf.as_generic_audio_buffer_ref())
    }

    fn finalize(&mut self) -> FinalizeResult {
        FinalizeResult::default()
    }

    fn last_decoded(&self) -> GenericAudioBufferRef<'_> {
        self.buf.as_generic_audio_buffer_ref()
    }
}

impl RegisterableAudioDecoder for WmaDecoder {
    fn try_registry_new(params: &AudioCodecParameters, _opts: &AudioDecoderOptions) -> Result<Box<dyn AudioDecoder>> {
        let about = About::new(params.extra_data.as_deref().unwrap_or_default())?;
        let channels = if about.channels == 2 { CHANNEL_LAYOUT_STEREO } else { CHANNEL_LAYOUT_MONO };
        let buf = AudioBuffer::new(AudioSpec::new(about.rate, channels), about.frame() * 4);
        Ok(Box::new(WmaDecoder { params: params.clone(), stream: Stream::new(about), buf, begins: true, halves: 0, early: 0, at: None }))
    }

    fn supported_codecs() -> &'static [SupportedAudioCodec] {
        &[SupportedAudioCodec { id: CODEC_ID_WMA, info: INFO }]
    }
}
