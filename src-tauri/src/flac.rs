//! Lossless compression for kept recordings: a small FLAC encoder and a decoder for what it
//! writes. No dependency, and the files are standard FLAC, so any player opens them.
//!
//! The encoder uses FLAC's fixed predictors (orders 0-4) with partitioned Rice coding, the same
//! tools `flac -0`..`-2` use. On speech that roughly halves a 16-bit WAV (measured on real takes:
//! zip saves ~22%, this ~45%), with every sample coming back bit for bit.
//!
//! Only what the app records is supported: 16-bit PCM WAV, 1 to 8 channels. The decoder reads
//! exactly the subset the encoder writes and refuses anything else rather than guess.

use anyhow::{anyhow, bail, ensure, Result};

const BLOCK: usize = 4096;
const MAX_PARTITION_ORDER: u32 = 6;
const BPS: u32 = 16;
/// 15 is FLAC's escape code for a partition stored without Rice coding.
const MAX_RICE_PARAM: u32 = 14;
/// The header of a 34-byte STREAMINFO block that no other metadata follows.
const LAST_BLOCK_STREAMINFO: u64 = 0x8000_0022;

/// Interleaved 16-bit samples and their format.
#[derive(Debug, Clone, PartialEq)]
pub struct Pcm {
    pub rate: u32,
    pub channels: u16,
    pub samples: Vec<i16>,
}

/// Reads a 16-bit PCM WAV, walking its chunks rather than assuming a fixed 44-byte header.
pub fn parse_wav(wav: &[u8]) -> Result<Pcm> {
    ensure!(wav.len() >= 12 && &wav[0..4] == b"RIFF" && &wav[8..12] == b"WAVE", "not a WAV file");
    let mut at = 12;
    let mut format: Option<(u16, u16, u32, u16)> = None;
    while at + 8 <= wav.len() {
        let id = &wav[at..at + 4];
        let len = u32::from_le_bytes(wav[at + 4..at + 8].try_into().unwrap()) as usize;
        let body = &wav[at + 8..(at + 8 + len).min(wav.len())];
        if id == b"fmt " {
            ensure!(body.len() >= 16, "short fmt chunk");
            let u16_at = |i: usize| u16::from_le_bytes([body[i], body[i + 1]]);
            let rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            format = Some((u16_at(0), u16_at(2), rate, u16_at(14)));
        } else if id == b"data" {
            let (tag, channels, rate, bits) = format.ok_or_else(|| anyhow!("data before fmt"))?;
            ensure!(tag == 1 && bits == 16, "only 16-bit PCM is compressed (format {tag}, {bits} bits)");
            ensure!((1..=8).contains(&channels), "unsupported channel count {channels}");
            ensure!(rate > 0 && rate < 1 << 20, "unsupported sample rate {rate}");
            let samples = body.as_chunks().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
            return Ok(Pcm { rate, channels, samples });
        }
        at += 8 + len + (len & 1);
    }
    bail!("no audio data in WAV")
}

/// A canonical 44-byte-header 16-bit PCM WAV, the same layout the recorder writes.
pub fn to_wav(pcm: &Pcm) -> Vec<u8> {
    let data_len = (pcm.samples.len() * 2) as u32;
    let block_align = pcm.channels as u32 * 2;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&pcm.channels.to_le_bytes());
    out.extend_from_slice(&pcm.rate.to_le_bytes());
    out.extend_from_slice(&(pcm.rate * block_align).to_le_bytes());
    out.extend_from_slice(&(block_align as u16).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in &pcm.samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// FLAC in, WAV out.
pub fn decode_to_wav(flac: &[u8]) -> Result<Vec<u8>> {
    Ok(to_wav(&decode(flac)?))
}

pub fn encode(pcm: &Pcm) -> Result<Vec<u8>> {
    let ch = pcm.channels as usize;
    ensure!((1..=8).contains(&ch), "unsupported channel count {ch}");
    ensure!(pcm.samples.len().is_multiple_of(ch), "sample count is not a multiple of the channel count");
    let frames = pcm.samples.len() / ch;
    ensure!(frames >= 16, "too short to compress");
    let block = BLOCK.min(frames);

    let mut w = BitWriter::default();
    w.out.extend_from_slice(b"fLaC");
    // STREAMINFO, the only metadata block, flagged as the last one.
    w.put(32, LAST_BLOCK_STREAMINFO);
    w.put(16, block as u64);
    w.put(16, block as u64);
    w.put(24, 0); // min frame size: unknown
    w.put(24, 0); // max frame size: unknown
    w.put(20, pcm.rate as u64);
    w.put(3, ch as u64 - 1);
    w.put(5, BPS as u64 - 1);
    w.put(36, frames as u64);
    for _ in 0..4 {
        w.put(32, 0); // MD5 of the audio: optional, left as "not computed"
    }

    let mut channel = vec![0i32; block];
    for (number, start) in (0..frames).step_by(block).enumerate() {
        let n = block.min(frames - start);
        let frame_start = w.out.len();
        frame_header(&mut w, n, pcm.rate, ch, number as u64);
        for c in 0..ch {
            for (i, s) in channel[..n].iter_mut().enumerate() {
                *s = pcm.samples[(start + i) * ch + c] as i32;
            }
            subframe(&mut w, &channel[..n]);
        }
        w.align();
        let crc = crc16(&w.out[frame_start..]);
        w.put(16, crc as u64);
    }
    Ok(w.out)
}

fn frame_header(w: &mut BitWriter, n: usize, rate: u32, channels: usize, number: u64) {
    let start = w.out.len();
    w.put(14, 0x3FFE); // sync code
    w.put(1, 0);
    w.put(1, 0); // fixed block size; the header carries the frame number
    let (size_code, extra) = match n {
        4096 => (12, None),
        1..=256 => (6, Some((8, n as u64 - 1))),
        _ => (7, Some((16, n as u64 - 1))),
    };
    w.put(4, size_code);
    w.put(4, rate_code(rate));
    w.put(4, channels as u64 - 1); // independent channels
    w.put(3, 0b100); // 16 bits per sample
    w.put(1, 0);
    for b in utf8_number(number) {
        w.put(8, b as u64);
    }
    if let Some((bits, v)) = extra {
        w.put(bits, v);
    }
    let crc = crc8(&w.out[start..]);
    w.put(8, crc as u64);
}

/// The frame header's code for the rate every take is recorded at. Any other rate defers to
/// STREAMINFO.
fn rate_code(rate: u32) -> u64 {
    if rate == 16_000 { 5 } else { 0 }
}

/// FLAC numbers frames with the UTF-8 byte pattern, extended to 36 bits.
fn utf8_number(v: u64) -> Vec<u8> {
    if v < 0x80 {
        return vec![v as u8];
    }
    let len = match v {
        0..=0x7FF => 2,
        0x800..=0xFFFF => 3,
        0x1_0000..=0x1F_FFFF => 4,
        0x20_0000..=0x3FF_FFFF => 5,
        0x400_0000..=0x7FFF_FFFF => 6,
        _ => 7,
    };
    let mut out = vec![0u8; len];
    let mut v = v;
    for b in out[1..].iter_mut().rev() {
        *b = 0x80 | (v & 0x3F) as u8;
        v >>= 6;
    }
    let lead = (0xFF00u16 >> len) as u8; // len ones followed by a zero
    out[0] = if len == 7 { 0xFE } else { lead | v as u8 };
    out
}

/// One channel of one frame. Silence becomes a CONSTANT subframe; otherwise the best fixed
/// predictor with Rice-coded residuals, or the raw samples if coding would not help.
fn subframe(w: &mut BitWriter, x: &[i32]) {
    let n = x.len();
    if x.iter().all(|&s| s == x[0]) {
        w.put(8, 0); // padding bit, CONSTANT, no wasted bits
        w.put_signed(BPS, x[0] as i64);
        return;
    }
    let order = best_fixed_order(x);
    let residual = fixed_residual(x, order);
    let (partition_order, params, residual_bits) = best_partitioning(&residual, n, order);
    let coded = 8 + order as u64 * BPS as u64 + 6 + residual_bits;
    if coded >= 8 + n as u64 * BPS as u64 {
        w.put(8, 0b0000_0010); // VERBATIM
        for &s in x {
            w.put_signed(BPS, s as i64);
        }
        return;
    }
    w.put(8, 0b0001_0000 | (order as u64) << 1); // FIXED: type 001xxx, xxx = order
    for &s in &x[..order] {
        w.put_signed(BPS, s as i64);
    }
    w.put(2, 0); // Rice coding, 4-bit parameters
    w.put(4, partition_order as u64);
    let per = n >> partition_order;
    let mut at = 0;
    for (p, &k) in params.iter().enumerate() {
        let len = if p == 0 { per - order } else { per };
        w.put(4, k as u64);
        for &r in &residual[at..at + len] {
            let u = fold(r);
            w.unary(u >> k);
            w.put(k, (u & ((1 << k) - 1)) as u64);
        }
        at += len;
    }
}

/// Signed to unsigned, interleaving: 0, -1, 1, -2, 2 ... -> 0, 1, 2, 3, 4 ...
fn fold(r: i32) -> u32 {
    ((r << 1) ^ (r >> 31)) as u32
}

fn unfold(u: u32) -> i32 {
    ((u >> 1) as i32) ^ -((u & 1) as i32)
}

/// Picks the predictor order with the smallest total residual, the reference encoder's rule. Up to
/// 4 samples they all cost nothing and order 0 wins, which needs no samples to start from.
fn best_fixed_order(x: &[i32]) -> usize {
    let cost = |order| (4..x.len()).map(|i| (x[i] - predict(order, |back| x[i - back])).unsigned_abs() as u64).sum::<u64>();
    (0..=4).min_by_key(|&order| cost(order)).unwrap_or(0)
}

/// FLAC's fixed predictors: the next sample guessed from the `order` samples before it, where
/// `back(1)` is the one just before.
fn predict(order: usize, back: impl Fn(usize) -> i32) -> i32 {
    match order {
        0 => 0,
        1 => back(1),
        2 => 2 * back(1) - back(2),
        3 => 3 * back(1) - 3 * back(2) + back(3),
        _ => 4 * back(1) - 6 * back(2) + 4 * back(3) - back(4),
    }
}

/// The prediction error for each sample after the `order` warm-up samples.
fn fixed_residual(x: &[i32], order: usize) -> Vec<i32> {
    (order..x.len()).map(|i| x[i] - predict(order, |back| x[i - back])).collect()
}

/// Cheapest Rice parameter for a partition from the sum of its folded residuals, and its cost
/// in bits. Uses the same estimate as the reference encoder: n * (k + 1) + sum >> k.
fn rice_param(sum: u64, len: usize) -> (u32, u64) {
    (0..=MAX_RICE_PARAM)
        .map(|k| (k, len as u64 * (k as u64 + 1) + (sum >> k)))
        .min_by_key(|&(_, bits)| bits)
        .unwrap()
}

/// Tries every allowed partition order and keeps the cheapest: (order, Rice parameters, bits).
fn best_partitioning(residual: &[i32], n: usize, order: usize) -> (u32, Vec<u32>, u64) {
    let mut best: Option<(u32, Vec<u32>, u64)> = None;
    for p in 0..=MAX_PARTITION_ORDER {
        if !n.is_multiple_of(1 << p) || (n >> p) <= order {
            break;
        }
        let per = n >> p;
        let (mut params, mut bits, mut at) = (Vec::with_capacity(1 << p), 0u64, 0usize);
        for i in 0..(1usize << p) {
            let len = if i == 0 { per - order } else { per };
            let sum: u64 = residual[at..at + len].iter().map(|&r| fold(r) as u64).sum();
            let (k, cost) = rice_param(sum, len);
            params.push(k);
            bits += 4 + cost;
            at += len;
        }
        if best.as_ref().is_none_or(|b| bits < b.2) {
            best = Some((p, params, bits));
        }
    }
    best.expect("partition order 0 always fits")
}

pub fn decode(data: &[u8]) -> Result<Pcm> {
    ensure!(data.len() >= 42 && &data[0..4] == b"fLaC", "not a FLAC file");
    let mut r = BitReader::new(&data[4..]);
    ensure!(r.get(32)? == LAST_BLOCK_STREAMINFO, "unsupported FLAC metadata");
    r.skip_bytes(10)?; // block and frame sizes, which every frame repeats
    let rate = r.get(20)? as u32;
    let channels = r.get(3)? as u16 + 1;
    ensure!(r.get(5)? + 1 == BPS as u64, "only 16-bit FLAC is supported");
    let total = r.get(36)?;
    r.skip_bytes(16)?; // MD5, which the encoder leaves out
    let ch = channels as usize;
    let mut samples = Vec::new();
    let mut planes: Vec<Vec<i16>> = vec![Vec::new(); ch];

    while (samples.len() as u64) < total * ch as u64 {
        let frame_start = r.byte_pos();
        ensure!(r.get(14)? == 0x3FFE, "lost frame sync");
        r.get(2)?;
        let size_code = r.get(4)?;
        ensure!(r.get(4)? == rate_code(rate), "sample rate does not match STREAMINFO");
        ensure!(r.get(4)? as usize == ch - 1, "unsupported channel layout");
        ensure!(matches!(r.get(3)?, 0 | 0b100), "unsupported sample size");
        r.get(1)?;
        let lead = r.get(8)?;
        for _ in 0..(lead as u8).leading_ones().saturating_sub(1) {
            r.get(8)?;
        }
        let n = match size_code {
            6 => r.get(8)? as usize + 1,
            7 => r.get(16)? as usize + 1,
            12 => BLOCK,
            other => bail!("unsupported block size {other}"),
        };
        let header_end = r.byte_pos();
        ensure!(r.get(8)? as u8 == crc8(&r.bytes()[frame_start..header_end]), "frame header is damaged");
        for plane in planes.iter_mut() {
            plane.clear();
            read_subframe(&mut r, n, plane)?;
        }
        r.align();
        let body_end = r.byte_pos();
        ensure!(r.get(16)? as u16 == crc16(&r.bytes()[frame_start..body_end]), "frame is damaged");
        for i in 0..n {
            samples.extend(planes.iter().map(|plane| plane[i]));
        }
    }
    ensure!(samples.len() as u64 == total * ch as u64, "sample count does not match STREAMINFO");
    ensure!(r.byte_pos() == r.bytes().len(), "audio left over after the last frame");
    Ok(Pcm { rate, channels, samples })
}

fn read_subframe(r: &mut BitReader, n: usize, out: &mut Vec<i16>) -> Result<()> {
    ensure!(r.get(1)? == 0, "bad subframe padding");
    let kind = r.get(6)?;
    ensure!(r.get(1)? == 0, "wasted bits are not supported");
    match kind {
        0 => {
            let v = r.get(BPS)? as i16;
            out.resize(n, v);
        }
        1 => {
            for _ in 0..n {
                out.push(r.get(BPS)? as i16);
            }
        }
        8..=12 => {
            let order = (kind - 8) as usize;
            ensure!(order <= n, "predictor order longer than the block");
            for _ in 0..order {
                out.push(r.get(BPS)? as i16);
            }
            ensure!(r.get(2)? == 0, "unsupported residual coding");
            let p = r.get(4)? as u32;
            let per = n >> p;
            ensure!(n.is_multiple_of(1 << p) && per >= order, "bad partition order");
            for i in 0..(1usize << p) {
                let len = if i == 0 { per - order } else { per };
                let k = r.get(4)? as u32;
                ensure!(k <= MAX_RICE_PARAM, "unsupported residual coding");
                for _ in 0..len {
                    let q = r.unary()?;
                    let residual = unfold((q << k) | r.get(k)? as u32);
                    let sample = predict(order, |back| out[out.len() - back] as i32).checked_add(residual);
                    let sample = sample.and_then(|s| i16::try_from(s).ok());
                    out.push(sample.ok_or_else(|| anyhow!("sample out of range"))?);
                }
            }
        }
        _ => bail!("unsupported subframe type {kind}"),
    }
    Ok(())
}

fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in data {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 { (crc << 1) ^ 0x07 } else { crc << 1 };
        }
    }
    crc
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x8005 } else { crc << 1 };
        }
    }
    crc
}

/// MSB-first bit packer.
#[derive(Default)]
struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitWriter {
    /// Writes the low `bits` bits of `v`, up to 36 at a time.
    fn put(&mut self, bits: u32, v: u64) {
        if bits > 32 {
            self.put(bits - 32, v >> 32);
            self.put(32, v);
            return;
        }
        if bits == 0 {
            return;
        }
        self.acc = (self.acc << bits) | (v & ((1u64 << bits) - 1));
        self.n += bits;
        while self.n >= 8 {
            self.n -= 8;
            self.out.push((self.acc >> self.n) as u8);
        }
        self.acc &= (1u64 << self.n) - 1;
    }

    fn put_signed(&mut self, bits: u32, v: i64) {
        self.put(bits, v as u64);
    }

    /// `q` zeros then a one.
    fn unary(&mut self, mut q: u32) {
        while q >= 32 {
            self.put(32, 0);
            q -= 32;
        }
        self.put(q + 1, 1);
    }

    fn align(&mut self) {
        if self.n > 0 {
            self.put(8 - self.n, 0);
        }
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn bytes(&self) -> &'a [u8] {
        self.data
    }

    fn byte_pos(&self) -> usize {
        self.bit / 8
    }

    fn get(&mut self, bits: u32) -> Result<u64> {
        ensure!(self.bit + bits as usize <= self.data.len() * 8, "FLAC data ends early");
        let (mut v, mut left) = (0u64, bits as usize);
        while left > 0 {
            let off = self.bit % 8;
            let take = (8 - off).min(left);
            let chunk = (self.data[self.bit / 8] >> (8 - off - take)) as u64 & ((1 << take) - 1);
            v = (v << take) | chunk;
            self.bit += take;
            left -= take;
        }
        Ok(v)
    }

    fn unary(&mut self) -> Result<u32> {
        let mut q = 0;
        loop {
            ensure!(self.bit < self.data.len() * 8, "FLAC data ends early");
            let off = self.bit % 8;
            let rest = self.data[self.bit / 8] << off;
            if rest == 0 {
                q += (8 - off) as u32;
                self.bit += 8 - off;
                continue;
            }
            let zeros = rest.leading_zeros() as usize;
            self.bit += zeros + 1;
            return Ok(q + zeros as u32);
        }
    }

    fn align(&mut self) {
        self.bit = self.bit.div_ceil(8) * 8;
    }

    fn skip_bytes(&mut self, n: usize) -> Result<()> {
        ensure!(self.bit.is_multiple_of(8) && self.byte_pos() + n <= self.data.len(), "FLAC data ends early");
        self.bit += n * 8;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::{collection::vec, prelude::*, sample::Index};

    /// Deterministic speech-like test signal: a few drifting tones plus noise and silent gaps.
    fn signal(frames: usize, channels: u16) -> Pcm {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut noise = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 401) as f64 - 200.0
        };
        let mut samples = Vec::with_capacity(frames * channels as usize);
        for i in 0..frames {
            let t = i as f64 / 16000.0;
            let gate = if (i / 6000) % 3 == 2 { 0.0 } else { 1.0 };
            for c in 0..channels {
                let v = gate
                    * (6000.0 * (t * 220.0 * std::f64::consts::TAU).sin()
                        + 2500.0 * (t * (700.0 + c as f64 * 50.0) * std::f64::consts::TAU).sin()
                        + noise());
                samples.push(v.clamp(-32768.0, 32767.0) as i16);
            }
        }
        Pcm { rate: 16000, channels, samples }
    }

    /// White noise over the whole 16-bit range, the same for the same seed.
    fn noise(seed: u32) -> impl Iterator<Item = i16> {
        let next = |x: &u32| {
            let x = x ^ (x << 13);
            let x = x ^ (x >> 17);
            Some(x ^ (x << 5))
        };
        std::iter::successors(Some(seed | 1), next).map(|x| x as i16)
    }

    #[test]
    fn round_trips_bit_for_bit_and_is_smaller() {
        for (frames, channels) in [(16_000 * 3 + 123, 1), (4096, 1), (4097, 2), (100, 1), (300, 3)] {
            let pcm = signal(frames, channels);
            let flac = encode(&pcm).unwrap();
            assert_eq!(decode(&flac).unwrap(), pcm, "{frames} frames x {channels}");
            if frames > 1000 {
                assert!(flac.len() < pcm.samples.len() * 2 * 3 / 4, "{} vs {}", flac.len(), pcm.samples.len() * 2);
            }
        }
    }

    #[test]
    fn each_predictor_is_chosen_for_the_curve_it_fits_and_round_trips() {
        let curves: [fn(i32) -> i32; 5] =
            [|i| i.rem_euclid(2) * 20_000, |i| i.div_euclid(10) * 1000, |i| i * 7, |i| i * i, |i| i * i * i];
        for (order, curve) in curves.into_iter().enumerate() {
            let x: Vec<i32> = (-30..30).map(curve).collect();
            assert_eq!(best_fixed_order(&x), order);
            let pcm = Pcm { rate: 16_000, channels: 1, samples: x.iter().map(|&s| s as i16).collect() };
            assert_eq!(decode(&encode(&pcm).unwrap()).unwrap(), pcm, "order {order}");
        }
    }

    #[test]
    fn the_quiet_and_loud_parts_of_a_block_are_coded_apart() {
        let samples = noise(1).take(BLOCK).enumerate().map(|(i, s)| s >> if i < BLOCK / 2 { 15 } else { 4 });
        let flac = encode(&Pcm { rate: 16_000, channels: 1, samples: samples.collect() }).unwrap();
        // The quiet half needs 1.5 bits a sample and the loud half 12.5. Coded alike, nearly 12 each.
        assert!(flac.len() < BLOCK * 15 / 2 / 8, "{} bytes", flac.len());
    }

    /// Recordings of every shape: up to 8 channels, any length around the block size, and samples
    /// from pure noise (`rough` 16) to a smooth curve (`rough` 0) at any loudness.
    fn recordings(rate: impl Strategy<Value = u32>) -> impl Strategy<Value = Pcm> {
        let frames = prop_oneof![4 => 16usize..80, 1 => 4080usize..4112, 1 => 8190usize..8200];
        (1u16..=8, rate, frames, any::<u32>(), 0u32..=16, 0.0f64..0.3).prop_map(|(channels, rate, frames, seed, rough, pitch)| {
            let samples = noise(seed)
                .take(frames * channels as usize)
                .enumerate()
                .map(|(i, rustle)| {
                    let smooth = ((i as f64 * pitch).sin() * (1u32 << (16 - rough) >> 1) as f64) as i32;
                    (smooth + (rustle as i32 >> (16 - rough))).clamp(i16::MIN.into(), i16::MAX.into()) as i16
                })
                .collect();
            Pcm { rate, channels, samples }
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn any_recording_comes_back_bit_for_bit(pcm in recordings(prop_oneof![Just(16_000u32), 1u32..1 << 20])) {
            prop_assert_eq!(&decode(&encode(&pcm).unwrap()).unwrap(), &pcm);
            prop_assert_eq!(parse_wav(&to_wav(&pcm)).unwrap(), pcm);
        }

        /// The checksums catch any one flipped bit. Of larger damage they miss 1 in 65,536, so there
        /// the promise is only that the app survives it.
        #[test]
        fn a_damaged_recording_is_refused_or_reads_as_it_was(
            pcm in recordings(Just(16_000u32)),
            at in any::<Index>(),
            bit in 0usize..8,
            gap in 1usize..5000,
        ) {
            let flac = encode(&pcm).unwrap();
            let at = at.index(flac.len());

            let mut flipped = flac.clone();
            flipped[at] ^= 1 << bit;
            if let Ok(read) = decode(&flipped) {
                prop_assert_eq!(&read, &pcm, "bit {} of byte {}", bit, at);
            }
            let mut erased = flac.clone();
            erased[at..(at + gap).min(flac.len())].fill(0);
            let _ = decode(&erased);
            prop_assert!(decode(&flac[..at]).is_err());
        }

        #[test]
        fn a_file_that_is_no_wav_never_crashes_the_parser(body in vec(any::<u8>(), 0..80), chunk in prop_oneof![Just(*b"fmt "), Just(*b"data"), any::<[u8; 4]>()]) {
            let _ = parse_wav(&body);
            let _ = parse_wav(&[b"RIFF....WAVE".as_slice(), &chunk, &body].concat());
        }
    }

    #[test]
    fn extremes_and_silence_survive() {
        let mut samples = vec![0i16; 5000];
        samples.extend((0..5000).map(|i| if i % 2 == 0 { i16::MAX } else { i16::MIN }));
        samples.extend((0..3000).map(|i| (i % 7) as i16 - 3));
        let pcm = Pcm { rate: 44_100, channels: 1, samples };
        assert_eq!(decode(&encode(&pcm).unwrap()).unwrap(), pcm);
        // An odd rate is not in the header table and comes from STREAMINFO instead.
        let odd = Pcm { rate: 11_111, ..pcm };
        assert_eq!(decode(&encode(&odd).unwrap()).unwrap(), odd);
    }

    #[test]
    fn wav_round_trip_is_byte_identical() {
        let wav = to_wav(&signal(20_000, 1));
        let flac = encode(&parse_wav(&wav).unwrap()).unwrap();
        assert_eq!(decode_to_wav(&flac).unwrap(), wav);
        // And the recorder's own WAVs parse.
        let silent = crate::audio::silent_wav(0.5).unwrap();
        assert_eq!(decode_to_wav(&encode(&parse_wav(&silent).unwrap()).unwrap()).unwrap(), silent);
    }

    #[test]
    fn damage_is_detected_not_decoded() {
        let mut flac = encode(&signal(10_000, 1)).unwrap();
        let i = flac.len() / 2;
        flac[i] ^= 0x10;
        assert!(decode(&flac).is_err());
        assert!(decode(&flac[..flac.len() - 3]).is_err());
        let mut endless = encode(&signal(10_000, 1)).unwrap();
        endless[21..26].fill(0xFF); // claims 68 billion samples
        assert!(decode(&endless).is_err(), "refused before making room for them");
        assert!(parse_wav(b"RIFF\0\0\0\0WAVE").is_err());
    }

    /// What other players go by: sync code, block size and rate, channels and sample size, number.
    #[test]
    fn frame_headers_follow_the_format() {
        let header = |rate, channels, frames| encode(&Pcm { rate, ..signal(frames, channels) }).unwrap()[42..48].to_vec();
        assert_eq!(header(16_000, 1, 4096)[..5], [0xFF, 0xF8, 0xC5, 0x08, 0]);
        assert_eq!(header(16_000, 2, 100), [0xFF, 0xF8, 0x65, 0x18, 0, 99]);
        assert_eq!(header(11_111, 1, 300), [0xFF, 0xF8, 0x70, 0x08, 0, 1]);
    }

    #[test]
    fn silence_costs_next_to_nothing_and_noise_no_more_than_the_wav() {
        let size = |samples: Vec<i16>| encode(&Pcm { rate: 16_000, channels: 1, samples }).unwrap().len();
        assert!(size(vec![0; BLOCK * 10]) < 200);
        assert_eq!(size(noise(1).take(BLOCK).collect()), 42 + 6 + 1 + BLOCK * 2 + 2, "stored as it is, with its headers");
    }

    #[test]
    fn chunks_around_the_audio_are_stepped_over() {
        let pcm = signal(100, 1);
        let wav = to_wav(&pcm);
        let (before, data) = wav.split_at(36);
        let tagged = [before, b"LIST\x03\0\0\0abc\0", data, b"id3 \x02\0\0\0ab"].concat();
        assert_eq!(parse_wav(&tagged).unwrap(), pcm);
    }

    #[test]
    fn frame_numbers_use_the_utf8_pattern() {
        assert_eq!(utf8_number(0x41), vec![0x41]);
        assert_eq!(utf8_number(0x80), vec![0xC2, 0x80]);
        assert_eq!(utf8_number(0x20AC), vec![0xE2, 0x82, 0xAC]);
        assert_eq!(utf8_number(0x1F600), vec![0xF0, 0x9F, 0x98, 0x80]);
        assert_eq!(utf8_number(0x20_0000), vec![0xF8, 0x88, 0x80, 0x80, 0x80]);
        assert_eq!(utf8_number(0x400_0000), vec![0xFC, 0x84, 0x80, 0x80, 0x80, 0x80]);
        assert_eq!(utf8_number(0x8000_0000), vec![0xFE, 0x82, 0x80, 0x80, 0x80, 0x80, 0x80]);
    }

    /// Checks the output against a real FLAC decoder when ffmpeg is installed; skipped otherwise.
    #[test]
    fn ffmpeg_decodes_it_identically() {
        if std::process::Command::new("ffmpeg").arg("-version").output().is_err() {
            eprintln!("ffmpeg not installed, skipping");
            return;
        }
        let dir = std::env::temp_dir().join(format!("stfu-flac-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pcm = signal(16_000 * 2 + 77, 2);
        std::fs::write(dir.join("a.flac"), encode(&pcm).unwrap()).unwrap();
        let out = std::process::Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-i"])
            .arg(dir.join("a.flac"))
            .args(["-f", "s16le", "-"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let decoded: Vec<i16> = out.stdout.as_chunks().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
        assert_eq!(decoded, pcm.samples);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Manual check on real recordings: `STFU_FLAC_DIR=<folder of wavs> cargo test --release --lib
/// real_recordings -- --ignored --nocapture`. Prints the size saved and checks every round trip.
#[cfg(test)]
#[test]
#[ignore]
fn real_recordings() {
    let dir = std::env::var("STFU_FLAC_DIR").expect("set STFU_FLAC_DIR");
    let (mut wav_bytes, mut flac_bytes, mut files) = (0usize, 0usize, 0);
    let t = std::time::Instant::now();
    for e in std::fs::read_dir(dir).unwrap().filter_map(|e| e.ok()) {
        if e.path().extension().is_none_or(|x| x != "wav") {
            continue;
        }
        let wav = std::fs::read(e.path()).unwrap();
        let flac = encode(&parse_wav(&wav).unwrap()).unwrap();
        assert_eq!(decode_to_wav(&flac).unwrap(), wav, "{}", e.path().display());
        wav_bytes += wav.len();
        flac_bytes += flac.len();
        files += 1;
    }
    println!(
        "{files} files: {} KB -> {} KB ({:.0}% saved) in {:?} (encode + verify)",
        wav_bytes / 1024,
        flac_bytes / 1024,
        100.0 * (1.0 - flac_bytes as f64 / wav_bytes as f64),
        t.elapsed()
    );
}
