//! Synthetic streams for the carve tests: every container shape the
//! carve must recover whole, built byte by byte so no real evidence is
//! needed, plus junk that must never become an artifact. Planted bytes
//! are compared with carved bytes by SHA-256.

use super::CarvedArtifact;
use std::fs;
use std::path::PathBuf;

/// Deterministic xorshift64* generator: the fixture is the same bytes on
/// every run, so a regression is reproducible.
pub(super) struct Rng(u64);

impl Rng {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    pub(super) fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub(super) fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// Fully random bytes (junk regions).
    pub(super) fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            out.extend_from_slice(&self.next().to_le_bytes());
        }
        out.truncate(len);
        out
    }

    /// Random bytes without 0x00: compressed-video payload stand-in that
    /// can never form a start code by accident, so every start code in a
    /// stream is one the fixture put there.
    pub(super) fn payload(&mut self, len: usize) -> Vec<u8> {
        self.bytes(len)
            .into_iter()
            .map(|b| if b == 0 { 0x80 } else { b })
            .collect()
    }
}

/// Minimal H.264 SPS/PPS (profile Main, level 4, pic_order_cnt_type 0,
/// log2_max_frame_num 4): enough for a parameter-set walker to recognise.
pub(super) const SPS: &[u8] = &[0x67, 0x4d, 0x40, 0x28, 0x95, 0xa0, 0x14, 0x01, 0x6e, 0x40];
pub(super) const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0x80];
/// IDR slice header bits: first_mb 0, slice_type 7 (I), pps 0.
const IDR_HEAD: &[u8] = &[0x65, 0x88, 0x80];
/// P slice header bits: first_mb 0, slice_type 5 (P), pps 0.
const P_HEAD: &[u8] = &[0x41, 0x9a];

/// One Annex-B access unit (start codes), key frames carry SPS/PPS.
pub(super) fn annexb_frame(rng: &mut Rng, key: bool, body: usize) -> Vec<u8> {
    let mut out = Vec::new();
    if key {
        for set in [SPS, PPS] {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(set);
        }
    }
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(if key { IDR_HEAD } else { P_HEAD });
    out.extend(rng.payload(body));
    out
}

/// One length-prefixed (AVCC, 4-byte lengths) access unit, key frames
/// carry in-band SPS/PPS as their own NAL units.
pub(super) fn avcc_frame(rng: &mut Rng, key: bool, body: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut nal = |bytes: &[u8]| {
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(bytes);
    };
    if key {
        nal(SPS);
        nal(PPS);
    }
    let mut slice = if key { IDR_HEAD } else { P_HEAD }.to_vec();
    slice.extend(rng.payload(body));
    nal(&slice);
    out
}

/// A Dahua DHAV frame: 24-byte header, extension TLVs, payload, and the
/// `dhav` + length footer FFmpeg's demuxer checks.
pub(super) fn dhav_frame(kind: u8, channel: u8, number: u32, date: u32, payload: &[u8]) -> Vec<u8> {
    let ext: &[u8] = match kind {
        0xF0 => &[0x83, 0x01, 0x1a, 0x04],
        _ => &[0x81, 0x00, 0x08, 0x1e, 0x80, 0x00, 0xf0, 0x87],
    };
    let length = (24 + ext.len() + payload.len() + 8) as u32;
    let mut out = b"DHAV".to_vec();
    out.push(kind);
    out.push(0);
    out.push(channel);
    out.push(0);
    out.extend_from_slice(&number.to_le_bytes());
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&date.to_le_bytes());
    out.extend_from_slice(&0x1234u16.to_le_bytes());
    out.push(ext.len() as u8);
    out.push(0);
    out.extend_from_slice(ext);
    out.extend_from_slice(payload);
    out.extend_from_slice(b"dhav");
    out.extend_from_slice(&length.to_le_bytes());
    out
}

/// A DVR recording: `frames` video frames (key every 30th, H.264 Annex-B
/// payload) with an audio frame every third frame, one channel.
pub(super) fn dav_stream(rng: &mut Rng, frames: u32, channel: u8) -> Vec<u8> {
    let mut out = Vec::new();
    let date = (26 << 26) | (12 << 22) | (22 << 17) | (10 << 12) | (30 << 6);
    for n in 0..frames {
        let key = n % 30 == 0;
        let body = if key { 20_000 } else { 3_000 } + rng.below(2_000) as usize;
        let payload = annexb_frame(rng, key, body);
        out.extend(dhav_frame(
            if key { 0xFD } else { 0xFC },
            channel,
            n,
            date + n / 30,
            &payload,
        ));
        if n % 3 == 0 {
            out.extend(dhav_frame(
                0xF0,
                channel,
                n,
                date + n / 30,
                &rng.payload(320),
            ));
        }
    }
    out
}

/// An MPEG-2 program stream: 2048-byte packs (pack header + one video
/// PES) carrying an H.264 Annex-B payload, closed by the program end code.
pub(super) fn ps_stream(rng: &mut Rng, packs: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for n in 0..packs {
        // Pack header (MPEG-2): 00 00 01 BA, '01' marker, SCR, mux rate.
        out.extend_from_slice(&[0, 0, 1, 0xBA, 0x44, 0x00, 0x04, 0x00, 0x04, 0x01]);
        out.extend_from_slice(&[0x01, 0x89, 0xC3, 0xF8]);
        // Video PES: header 3 + PTS 5, payload fills the pack.
        let payload_len = 2048 - 14 - 6 - 8;
        let pes_len = (8 + payload_len) as u16;
        out.extend_from_slice(&[0, 0, 1, 0xE0]);
        out.extend_from_slice(&pes_len.to_be_bytes());
        out.extend_from_slice(&[0x80, 0x80, 0x05, 0x21, 0x00, 0x01, 0x00, 0x01]);
        let frame = annexb_frame(rng, n % 40 == 0, payload_len);
        out.extend_from_slice(&frame[..payload_len]);
    }
    out.extend_from_slice(&[0, 0, 1, 0xB9]);
    out
}

pub(super) fn bx(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(typ);
    v.extend_from_slice(payload);
    v
}

/// A moov with the mandatory mvhd (version 0, 108 bytes) and a udta.
pub(super) fn moov(rng: &mut Rng) -> Vec<u8> {
    let mut inner = bx(b"mvhd", &[0u8; 100]);
    inner.extend(bx(b"udta", &rng.payload(300)));
    bx(b"moov", &inner)
}

pub(super) fn ftyp() -> Vec<u8> {
    bx(b"ftyp", b"isom\0\0\x02\0isomiso2avc1mp41")
}

/// An mdat holding `frames` AVCC access units (key every 30th).
pub(super) fn mdat(rng: &mut Rng, frames: usize) -> Vec<u8> {
    let mut samples = Vec::new();
    for n in 0..frames {
        let key = n % 30 == 0;
        samples.extend(avcc_frame(rng, key, if key { 12_000 } else { 2_500 }));
    }
    bx(b"mdat", &samples)
}

/// A BDAV/M2TS stream: 192-byte packets (4-byte arrival timestamp before
/// each 188-byte TS packet), one PID with a running continuity counter.
pub(super) fn m2ts_stream(rng: &mut Rng, packets: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(packets * 192);
    for n in 0..packets {
        let ts = (n as u32 * 1_000) & 0x3fff_ffff;
        out.extend_from_slice(&ts.to_be_bytes());
        out.push(0x47);
        out.push(0x01);
        out.push(0x00);
        out.push(0x10 | (n as u8 & 0x0f));
        out.extend(rng.payload(184));
    }
    out
}

/// Real DEFLATE bytes (a gzip of English-like text), tiled to `len`:
/// compressed data must not read as video.
pub(super) fn compressed(len: usize) -> Vec<u8> {
    const GZ: &[u8] = include_bytes!("fixtures/deflate-text.gz");
    GZ.iter().copied().cycle().take(len).collect()
}

/// A baseline JPEG: SOI, APP0, DQT, SOF0, DHT, SOS, stuffed entropy data,
/// EOI — the markers a structural walk follows.
pub(super) fn jpeg(rng: &mut Rng, entropy: usize) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8];
    let segment = |out: &mut Vec<u8>, marker: u8, payload: &[u8]| {
        out.extend_from_slice(&[0xFF, marker]);
        out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(payload);
    };
    segment(&mut out, 0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
    let mut dqt = vec![0u8];
    dqt.extend(std::iter::repeat_n(16u8, 64));
    segment(&mut out, 0xDB, &dqt);
    segment(&mut out, 0xC0, &[8, 0x04, 0x38, 0x07, 0x80, 1, 1, 0x11, 0]);
    let mut dht = vec![0u8];
    dht.extend_from_slice(&[0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0]);
    dht.extend_from_slice(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
    segment(&mut out, 0xC4, &dht);
    segment(&mut out, 0xDA, &[1, 1, 0, 0, 63, 0]);
    // Entropy-coded data: every 0xFF is stuffed with 0x00.
    for byte in rng.bytes(entropy) {
        out.push(byte);
        if byte == 0xFF {
            out.push(0);
        }
    }
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

/// One planted item: where it lies and what its bytes hash to.
#[derive(Debug, Clone)]
pub(super) struct Plant {
    pub(super) name: &'static str,
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) sha256: String,
    /// Junk/compressed regions: no artifact may start inside.
    pub(super) guard: bool,
}

pub(super) struct Image {
    pub(super) bytes: Vec<u8>,
    pub(super) plants: Vec<Plant>,
}

impl Image {
    pub(super) fn new() -> Self {
        Self {
            bytes: Vec::new(),
            plants: Vec::new(),
        }
    }

    pub(super) fn plant(&mut self, name: &'static str, data: Vec<u8>) -> &mut Self {
        self.add(name, data, false)
    }

    pub(super) fn guard(&mut self, name: &'static str, data: Vec<u8>) -> &mut Self {
        self.add(name, data, true)
    }

    fn add(&mut self, name: &'static str, data: Vec<u8>, guard: bool) -> &mut Self {
        let start = self.bytes.len() as u64;
        let sha256 = crate::sha256::digest_bytes(&data);
        self.bytes.extend(data);
        self.plants.push(Plant {
            name,
            start,
            end: self.bytes.len() as u64,
            sha256,
            guard,
        });
        self
    }

    pub(super) fn write(&self, name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "frametrace-carve-rate-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let case_dir = root.join("case");
        fs::create_dir_all(case_dir.join("db")).unwrap();
        let source = root.join("image.raw");
        fs::write(&source, &self.bytes).unwrap();
        (case_dir, source)
    }
}

/// The reference image: every stream shape, each separated by junk.
pub(super) fn reference_image() -> Image {
    let mut rng = Rng::new(0x5eed_cafe_f00d_0001);
    let mut image = Image::new();
    image.guard("junk-head", rng.bytes(1 << 20));
    image.plant("dav-stream", dav_stream(&mut rng, 300, 0));
    image.guard("junk-after-dav", rng.bytes(512 * 1024));
    image.plant("ps-stream", ps_stream(&mut rng, 2000));
    image.guard("junk-after-ps", rng.bytes(300 * 1024 + 17));
    let mut ftyp_first = ftyp();
    ftyp_first.extend(moov(&mut rng));
    ftyp_first.extend(mdat(&mut rng, 90));
    image.plant("mp4-ftyp-first", ftyp_first);
    let mut moov_first = moov(&mut rng);
    moov_first.extend(mdat(&mut rng, 75));
    image.plant("mp4-moov-first", moov_first);
    let mut mdat_first = mdat(&mut rng, 60);
    mdat_first.extend(moov(&mut rng));
    image.plant("mp4-mdat-first", mdat_first);
    image.guard("junk-after-mp4", rng.bytes(200 * 1024 + 5));
    image.plant("m2ts-stream", m2ts_stream(&mut rng, 20_000));
    image.guard("junk-after-m2ts", rng.bytes(128 * 1024 + 3));
    let mut body = Vec::new();
    for n in 0..64 {
        body.extend(avcc_frame(
            &mut rng,
            n % 30 == 0,
            if n % 30 == 0 { 15_000 } else { 3_000 },
        ));
    }
    image.plant("headless-avcc-body", body);
    image.guard("compressed", compressed(1 << 20));
    image.plant("jpeg-still", jpeg(&mut rng, 60_000));
    image.guard("junk-tail", rng.bytes(700 * 1024 + 9));
    image
}

/// Which plants a carve recovered whole (same bytes), and the artifacts
/// that start inside a guard region.
pub(super) fn tally<'a>(
    image: &'a Image,
    artifacts: &'a [CarvedArtifact],
) -> (
    Vec<(&'a Plant, Option<&'a CarvedArtifact>)>,
    Vec<&'a CarvedArtifact>,
) {
    let matched = image
        .plants
        .iter()
        .filter(|plant| !plant.guard)
        .map(|plant| {
            let hit = artifacts
                .iter()
                .find(|artifact| artifact.sha256.eq_ignore_ascii_case(&plant.sha256));
            (plant, hit)
        })
        .collect();
    let in_guards = artifacts
        .iter()
        .filter(|artifact| {
            image.plants.iter().any(|plant| {
                plant.guard && artifact.offset >= plant.start && artifact.offset < plant.end
            })
        })
        .collect();
    (matched, in_guards)
}
