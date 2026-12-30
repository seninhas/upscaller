//! Dynamic HDR metadata multiplexer (`Dolby Vision` & `HDR10+`) and frequency-decoupled
//! BT.2100 `ICtCp` intensity AI super-resolution.
//!
//! All bitstream parsing, interleaving, and perceptual color math run in 100% safe Rust
//! (`#![forbid(unsafe_code)]`) using `dolby_vision` and `hdr10plus`.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use dolby_vision::rpu::ConversionMode;
use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::rpu::extension_metadata::{CmV40DmData, DmData};
use dolby_vision::rpu::rpu_data_mapping::RpuDataMapping;
use dolby_vision::rpu::rpu_data_nlq::DoviELType;
use dolby_vision::rpu::vdr_dm_data::VdrDmData;
use dolby_vision::utils::{add_start_code_emulation_prevention_3_byte, clear_start_code_emulation_prevention_3_byte};
use hdr10plus::metadata::{Hdr10PlusMetadata, Hdr10PlusMetadataEncOpts};

use crate::media::Dynamic;
use crate::mkv;
use crate::options::{Codec, Container};

/// ITU-T T.35 country code (United States) shared by Dolby Vision and HDR10+ metadata.
pub const ITU_T35_COUNTRY_CODE_US: u8 = 0xB5;
/// ITU-T T.35 terminal provider code for Samsung / HDR10+ (SMPTE ST 2094-40).
pub const HDR10PLUS_PROVIDER_CODE: u16 = 0x003C;
/// ITU-T T.35 terminal provider code for Dolby Laboratories.
pub const DOVI_PROVIDER_CODE: u16 = 0x003B;
/// AV1 `OBU_METADATA` type for ITU-T T.35 (`METADATA_TYPE_ITUT_T35`).
pub const AV1_METADATA_TYPE_ITUT_T35: u8 = 4;
/// Mandatory AV1 `trailing_bits()` byte (`trailing_one_bit = 1` followed by 7 zero bits).
pub const AV1_TRAILING_BITS_BYTE: u8 = 0x80;

/// Default Gaussian blur sigma for frequency-decoupled `ICtCp` high-pass detail extraction.
pub const ICTCP_HIGHPASS_SIGMA: f32 = 3.0;

// ---------------------------------------------------------------------------------------------
// Dynamic HDR metadata of a video, by the time each frame is shown

/// One frame's metadata, as short as the file had it: a film has some 200,000 of these.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FrameMetadata {
    /// When the frame is shown, in seconds.
    at: f64,
    /// An HEVC `UNSPEC62` NALU, already converted to Profile 8.1.
    dovi: Option<Box<[u8]>>,
    /// A T.35 payload.
    hdr10plus: Option<Box<[u8]>>,
}

impl FrameMetadata {
    /// Into the frame of an HEVC stream, whose NALUs have a length of `len` bytes in front:
    /// HDR10+ before the picture, Dolby Vision after it. Older metadata makes way.
    fn put_in_hevc(&self, frame: &[u8], len: usize) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(frame.len() + 1024);
        let mut push = |nalu: &[u8]| -> Result<()> {
            ensure!(len == 4 || nalu.len() < 1 << (8 * len), "the metadata doesn't fit in this HEVC stream");
            out.extend_from_slice(&(nalu.len() as u32).to_be_bytes()[4 - len..]);
            out.extend_from_slice(nalu);
            Ok(())
        };
        let nalus = hevc_nalus(frame, len)?;
        let is_vcl = |n: &&[u8]| hevc_nal_type(n).is_some_and(is_hevc_vcl);
        let (first, last) = (nalus.iter().position(is_vcl), nalus.iter().rposition(is_vcl));
        for (i, nalu) in nalus.iter().enumerate() {
            if Some(i) == first
                && let Some(t35) = &self.hdr10plus
            {
                push(&hevc_prefix_sei(t35))?;
            }
            let replaced = match hevc_nal_type(nalu) {
                Some(HEVC_NAL_UNSPEC63) => true,
                Some(HEVC_NAL_UNSPEC62) => self.dovi.is_some(),
                Some(HEVC_NAL_PREFIX_SEI) => self.hdr10plus.is_some() && hdr10plus_in_sei(nalu).is_some(),
                _ => false,
            };
            if !replaced {
                push(nalu)?;
            }
            if Some(i) == last
                && let Some(rpu) = &self.dovi
            {
                push(rpu)?;
            }
        }
        Ok(out)
    }

    /// Into the frame of an AV1 stream: after the sequence header, before the picture.
    fn put_in_av1(&self, frame: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(frame.len() + 1024);
        let (head, rest): (Vec<_>, Vec<_>) =
            parse_av1_obus(frame)?.into_iter().partition(|o| matches!(o.obu_type, AV1_OBU_TEMPORAL_DELIMITER | AV1_OBU_SEQUENCE_HEADER));
        for obu in head {
            out.extend_from_slice(obu.raw);
        }
        if let Some(t35) = &self.hdr10plus {
            out.extend(wrap_av1_t35_metadata_obu(t35));
        }
        if let Some(nalu) = &self.dovi {
            let rpu = DoviRpu::parse_unspec62_nalu(nalu).context("reading the Dolby Vision metadata again")?;
            let t35 = rpu.write_av1_rpu_metadata_obu_t35_complete().context("writing the Dolby Vision metadata for AV1")?;
            out.extend(wrap_av1_t35_metadata_obu(&t35));
        }
        for obu in rest {
            let replaced = obu.obu_type == AV1_OBU_METADATA
                && match classify_av1_metadata_obu(obu.payload) {
                    Av1T35Kind::Dovi(_) => self.dovi.is_some(),
                    Av1T35Kind::Hdr10Plus(_) => self.hdr10plus.is_some(),
                    Av1T35Kind::Other => false,
                };
            if !replaced {
                out.extend_from_slice(obu.raw);
            }
        }
        Ok(out)
    }
}

/// The dynamic HDR metadata of a video, in the order its frames are shown.
#[derive(Debug, Clone, Default)]
pub struct DynamicHdrTrack {
    frames: Vec<FrameMetadata>,
}

impl DynamicHdrTrack {
    /// Reads it from the video stream of a file, as [`read_video_args`] gives it. `tick` is
    /// called for every frame and can stop it with an error.
    pub fn read(from: impl std::io::Read, codec: &str, mut tick: impl FnMut() -> Result<()>) -> Result<Self> {
        let hevc = match codec {
            "hevc" => true,
            "av1" => false,
            other => bail!("dynamic HDR metadata can be kept from HEVC and AV1 video (got {other})"),
        };
        let mut frames = Vec::new();
        let mut dovi = DoviSoFar::default();
        mkv::rewrite(from, std::io::sink(), |stream, at, data| {
            tick()?;
            let mut found = if hevc { from_hevc(data, nalu_length(stream), &mut dovi)? } else { from_av1(data, &mut dovi)? };
            if found.dovi.is_some() || found.hdr10plus.is_some() {
                found.at = at;
                frames.push(found);
            }
            Ok(None)
        })?;
        // They are stored in the order they are decoded in, which B-frames make a different one.
        frames.sort_by(|a, b| a.at.total_cmp(&b.at));
        Ok(Self { frames })
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn has_dovi(&self) -> bool {
        self.frames.iter().any(|f| f.dovi.is_some())
    }

    pub fn has_hdr10plus(&self) -> bool {
        self.frames.iter().any(|f| f.hdr10plus.is_some())
    }

    /// The metadata for picture `n` of an output that starts at `start` in the source and has
    /// `rate` pictures a second. It picks the source's frame as FFmpeg's `fps` filter does.
    fn at_picture(&self, n: u64, to: &Timeline) -> Option<&FrameMetadata> {
        // Matroska's times are up to half a millisecond off.
        let cut = if to.cut { self.frames.partition_point(|f| f.at < to.start - 0.0006) } else { 0 };
        let after = self.frames.partition_point(|f| ((f.at - to.start) * to.rate).round() <= n as f64);
        self.frames.get(after.saturating_sub(1).max(cut)).or(self.frames.last())
    }

    /// Puts the metadata into an encoded video stream on its way from `from` to `out`. Each frame
    /// gets that of the source's frame shown at the same time.
    pub fn write(&self, from: impl std::io::Read, out: impl std::io::Write, to: &Timeline, mut tick: impl FnMut() -> Result<()>) -> Result<()> {
        let mut first = None;
        mkv::rewrite(from, out, |stream, at, data| {
            tick()?;
            // The encoder starts with the frame that is shown first.
            let first = *first.get_or_insert(at);
            let n = ((at - first) * to.rate * to.repeats as f64).round().max(0.0) as u64 / to.repeats;
            let Some(meta) = self.at_picture(n, to) else { return Ok(None) };
            Ok(Some(match to.codec {
                Codec::Hevc => meta.put_in_hevc(data, nalu_length(stream))?,
                Codec::Av1 => meta.put_in_av1(data)?,
                other => bail!("{other:?} can't carry dynamic HDR metadata"),
            }))
        })
    }
}

/// How an output's frames follow from the source's.
#[derive(Debug, Clone, Copy)]
pub struct Timeline {
    pub codec: Codec,
    /// The time in the source that the output starts at, in seconds.
    pub start: f64,
    /// Frames before that were dropped, even one that is nearest to the first picture's time.
    pub cut: bool,
    /// Pictures a second, before smoothing.
    pub rate: f64,
    /// 2 when smoothing made a second picture after each; it takes the first one's metadata.
    pub repeats: u64,
}

/// Converts a Dolby Vision RPU for single-layer HDR10-compatible output (Profile 8.1):
/// - Profile `7` (`dvhe.07` MEL/FEL) → Profile `8.1` (`ConversionMode::To81`, dropping residual/EL).
/// - Profile `5` (`dvhe.05` `IPTPQc2`) → Profile `8.1` (mode 3 / `ConversionMode::To81`).
/// - Profile `8` → kept as Profile 8.
pub fn convert_rpu_to_profile81(rpu: &mut DoviRpu) -> Result<()> {
    match rpu.dovi_profile {
        7 => rpu.convert_with_mode(ConversionMode::To81).context("converting DV Profile 7 RPU to Profile 8.1")?,
        5 => rpu.convert_with_mode(ConversionMode::from(3u8)).context("converting DV Profile 5 RPU to Profile 8.1")?,
        8 => {}
        other => bail!("unsupported Dolby Vision RPU profile {other} for Profile 8.1 conversion"),
    }
    Ok(())
}

/// What Dolby Vision metadata refers back to. To save space a frame's may say that a part is as
/// before; by itself, or after another frame's, it would mean something else or nothing.
#[derive(Default)]
struct DoviSoFar {
    mappings: BTreeMap<u64, (RpuDataMapping, Option<DoviELType>)>,
    display: Option<VdrDmData>,
}

impl DoviSoFar {
    /// Fills in what `rpu`, the next one in the stream, refers to. False: that wasn't there.
    fn complete(&mut self, rpu: &mut DoviRpu) -> bool {
        if rpu.header.use_prev_vdr_rpu_flag {
            let Some((mapping, el_type)) = self.mappings.get(&rpu.header.prev_vdr_rpu_id) else { return false };
            (rpu.rpu_data_mapping, rpu.el_type) = (Some(mapping.clone()), el_type.clone());
            rpu.header.use_prev_vdr_rpu_flag = false;
            rpu.modified = true;
        } else if let Some(mapping) = &rpu.rpu_data_mapping {
            self.mappings.insert(mapping.vdr_rpu_id, (mapping.clone(), rpu.el_type.clone()));
        }
        if let Some(new) = rpu.vdr_dm_data.as_mut() {
            if new.compressed {
                let Some(old) = &self.display else { return false };
                let mut whole = VdrDmData {
                    scene_refresh_flag: new.scene_refresh_flag,
                    cmv29_metadata: new.cmv29_metadata.take(),
                    cmv40_metadata: new.cmv40_metadata.take(),
                    ..old.clone()
                };
                // The blocks that describe the whole video are left out too.
                if whole.cmv40_metadata.is_none() && old.cmv40_metadata.is_some() {
                    whole.cmv40_metadata = Some(DmData::V40(CmV40DmData::default()));
                }
                for level in [254, 6, 10] {
                    if whole.level_blocks_iter(level).next().is_none() {
                        for block in old.level_blocks_iter(level) {
                            if whole.add_metadata_block(block.clone()).is_err() {
                                return false;
                            }
                        }
                    }
                }
                *new = whole;
                rpu.header.reserved_zero_3bits = 0;
                rpu.modified = true;
            }
            self.display = Some(new.clone());
        }
        true
    }

    /// The next frame's metadata in the form that [`FrameMetadata`] keeps.
    fn next(&mut self, mut rpu: DoviRpu) -> Result<Option<Box<[u8]>>> {
        Ok(if self.complete(&mut rpu) { Some(for_output(rpu)?) } else { None })
    }
}

// ---------------------------------------------------------------------------------------------
// HEVC frames, as Matroska keeps them: each NALU with its length in front

const HEVC_NAL_PREFIX_SEI: u8 = 39;
const HEVC_NAL_UNSPEC62: u8 = 62;
const HEVC_NAL_UNSPEC63: u8 = 63;

/// How many bytes hold a NALU's length, from the decoder configuration (`hvcC`).
fn nalu_length(stream: &mkv::Stream) -> usize {
    stream.codec_private.get(21).map_or(4, |b| usize::from(b & 3) + 1)
}

fn hevc_nalus(mut frame: &[u8], len: usize) -> Result<Vec<&[u8]>> {
    let mut nalus = Vec::new();
    while !frame.is_empty() {
        let size = frame.get(..len).context("a damaged HEVC frame")?.iter().fold(0usize, |v, &b| v << 8 | usize::from(b));
        nalus.push(frame[len..].get(..size).context("a damaged HEVC frame")?);
        frame = &frame[len + size..];
    }
    Ok(nalus)
}

#[inline]
fn hevc_nal_type(nalu: &[u8]) -> Option<u8> {
    nalu.first().map(|b| (b >> 1) & 0x3F)
}

#[inline]
fn is_hevc_vcl(nal_type: u8) -> bool {
    nal_type <= 31
}

fn from_hevc(frame: &[u8], len: usize, dovi: &mut DoviSoFar) -> Result<FrameMetadata> {
    let mut found = FrameMetadata::default();
    for nalu in hevc_nalus(frame, len)? {
        match hevc_nal_type(nalu) {
            Some(HEVC_NAL_UNSPEC62) => {
                if let Ok(rpu) = DoviRpu::parse_unspec62_nalu(nalu) {
                    found.dovi = dovi.next(rpu)?;
                }
            }
            Some(HEVC_NAL_PREFIX_SEI) => found.hdr10plus = hdr10plus_in_sei(nalu).or(found.hdr10plus),
            _ => {}
        }
    }
    Ok(found)
}

/// A frame's Dolby Vision metadata in the form that [`FrameMetadata`] keeps.
fn for_output(mut rpu: DoviRpu) -> Result<Box<[u8]>> {
    convert_rpu_to_profile81(&mut rpu)?;
    Ok(rpu.write_hevc_unspec62_nalu().context("writing the Dolby Vision metadata")?.into())
}

fn hdr10plus_payload(meta: &Hdr10PlusMetadata) -> Option<Box<[u8]>> {
    meta.encode_with_opts(&Hdr10PlusMetadataEncOpts { validate: false, with_country_code: true }).ok().map(Into::into)
}

/// The HDR10+ (SMPTE 2094-40) T.35 payload in an HEVC `NAL_PREFIX_SEI` NALU, if it has one.
fn hdr10plus_in_sei(nalu: &[u8]) -> Option<Box<[u8]>> {
    if nalu.len() < 8 || hevc_nal_type(nalu) != Some(HEVC_NAL_PREFIX_SEI) {
        return None;
    }
    let rbsp = clear_start_code_emulation_prevention_3_byte(&nalu[2..]);
    let mut pos = 0usize;
    while pos < rbsp.len() && rbsp[pos] != 0x80 {
        let mut payload_type = 0usize;
        while pos < rbsp.len() && rbsp[pos] == 0xFF {
            payload_type += 255;
            pos += 1;
        }
        if pos >= rbsp.len() {
            break;
        }
        payload_type += usize::from(rbsp[pos]);
        pos += 1;

        let mut payload_size = 0usize;
        while pos < rbsp.len() && rbsp[pos] == 0xFF {
            payload_size += 255;
            pos += 1;
        }
        if pos >= rbsp.len() {
            break;
        }
        payload_size += usize::from(rbsp[pos]);
        pos += 1;

        let end = pos.checked_add(payload_size)?;
        if end > rbsp.len() {
            break;
        }
        let payload = &rbsp[pos..end];
        if payload_type == 4
            && payload.len() >= 5
            && payload[0] == ITU_T35_COUNTRY_CODE_US
            && u16::from_be_bytes([payload[1], payload[2]]) == HDR10PLUS_PROVIDER_CODE
            && let Ok(meta) = Hdr10PlusMetadata::parse(payload)
        {
            return hdr10plus_payload(&meta);
        }
        pos = end;
    }
    None
}

/// An HEVC `NAL_PREFIX_SEI` with this T.35 payload.
fn hevc_prefix_sei(payload: &[u8]) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(payload.len() + 8);
    // payloadType = 4 (user_data_registered_itu_t_t35)
    rbsp.push(4);
    let mut rem = payload.len();
    while rem >= 255 {
        rbsp.push(0xFF);
        rem -= 255;
    }
    rbsp.push(rem as u8);
    rbsp.extend_from_slice(payload);
    rbsp.push(0x80); // rbsp_trailing_bits
    add_start_code_emulation_prevention_3_byte(&mut rbsp);
    let mut nalu = Vec::with_capacity(2 + rbsp.len());
    nalu.push((HEVC_NAL_PREFIX_SEI << 1) & 0x7E); // 0x4E
    nalu.push(0x01); // nuh_temporal_id_plus1 = 1
    nalu.extend_from_slice(&rbsp);
    nalu
}

// ---------------------------------------------------------------------------------------------
// AV1 frames

const AV1_OBU_SEQUENCE_HEADER: u8 = 1;
const AV1_OBU_TEMPORAL_DELIMITER: u8 = 2;
const AV1_OBU_METADATA: u8 = 5;

#[derive(Debug, Clone, Copy)]
struct Av1Obu<'a> {
    obu_type: u8,
    raw: &'a [u8],
    payload: &'a [u8],
}

fn read_leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut val = 0u64;
    for (i, &byte) in data.iter().take(8).enumerate() {
        val |= u64::from(byte & 0x7F) << (i * 7);
        if (byte & 0x80) == 0 {
            return Some((val, i + 1));
        }
    }
    None
}

fn write_leb128(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn parse_av1_obus(stream: &[u8]) -> Result<Vec<Av1Obu<'_>>> {
    let mut obus = Vec::new();
    let mut pos = 0usize;
    while pos < stream.len() {
        let start = pos;
        let hdr = stream[pos];
        pos += 1;
        ensure!((hdr & 0x80) == 0, "invalid AV1 OBU forbidden bit at offset {start}");
        let obu_type = (hdr >> 3) & 0x0F;
        let has_ext = (hdr & 0x04) != 0;
        let has_size = (hdr & 0x02) != 0;
        if has_ext {
            ensure!(pos < stream.len(), "truncated AV1 OBU extension header at offset {start}");
            pos += 1;
        }
        let payload_len = if has_size {
            let (sz, consumed) = read_leb128(&stream[pos..]).context("reading AV1 OBU LEB128 size")?;
            pos += consumed;
            usize::try_from(sz).context("AV1 OBU size overflows usize")?
        } else {
            stream.len() - pos
        };
        let end = pos.checked_add(payload_len).context("AV1 OBU end overflow")?;
        ensure!(end <= stream.len(), "truncated AV1 OBU payload at offset {start} (need {payload_len}, have {})", stream.len() - pos);
        obus.push(Av1Obu { obu_type, raw: &stream[start..end], payload: &stream[pos..end] });
        pos = end;
    }
    Ok(obus)
}

fn wrap_av1_t35_metadata_obu(t35_payload: &[u8]) -> Vec<u8> {
    // OBU payload = metadata_type (LEB128 = 4) + T.35 payload + mandatory AV1 trailing_bits (0x80).
    let payload_len = 1 + t35_payload.len() + 1;
    let mut obu = Vec::with_capacity(1 + 4 + payload_len);
    // obu_type = 5 (OBU_METADATA), obu_extension_flag = 0, obu_has_size_field = 1 -> 0x2A
    obu.push((AV1_OBU_METADATA << 3) | 0x02);
    write_leb128(payload_len as u64, &mut obu);
    obu.push(AV1_METADATA_TYPE_ITUT_T35);
    obu.extend_from_slice(t35_payload);
    obu.push(AV1_TRAILING_BITS_BYTE);
    obu
}

enum Av1T35Kind {
    Dovi(Box<DoviRpu>),
    Hdr10Plus(Box<Hdr10PlusMetadata>),
    Other,
}

fn classify_av1_metadata_obu(payload: &[u8]) -> Av1T35Kind {
    let Some((meta_type, consumed)) = read_leb128(payload) else {
        return Av1T35Kind::Other;
    };
    if meta_type != u64::from(AV1_METADATA_TYPE_ITUT_T35) {
        return Av1T35Kind::Other;
    }
    let body = &payload[consumed..];
    // Strip trailing 0x80 (AV1 trailing_bits) and any zero padding before passing to parsers.
    let mut trimmed = body;
    while trimmed.last() == Some(&0x00) {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    if trimmed.last() == Some(&AV1_TRAILING_BITS_BYTE) && trimmed.len() > 1 {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    if trimmed.len() >= 4 && trimmed[0] == ITU_T35_COUNTRY_CODE_US {
        let provider = u16::from_be_bytes([trimmed[1], trimmed[2]]);
        if provider == DOVI_PROVIDER_CODE
            && let Ok(rpu) = DoviRpu::parse_itu_t35_dovi_metadata_obu(trimmed)
        {
            return Av1T35Kind::Dovi(Box::new(rpu));
        }
        if provider == HDR10PLUS_PROVIDER_CODE
            && let Ok(meta) = Hdr10PlusMetadata::parse(trimmed)
        {
            return Av1T35Kind::Hdr10Plus(Box::new(meta));
        }
    }
    Av1T35Kind::Other
}

fn from_av1(frame: &[u8], dovi: &mut DoviSoFar) -> Result<FrameMetadata> {
    let mut found = FrameMetadata::default();
    for obu in parse_av1_obus(frame)?.iter().filter(|o| o.obu_type == AV1_OBU_METADATA) {
        match classify_av1_metadata_obu(obu.payload) {
            Av1T35Kind::Dovi(rpu) => found.dovi = dovi.next(*rpu)?,
            Av1T35Kind::Hdr10Plus(meta) => found.hdr10plus = hdr10plus_payload(&meta),
            Av1T35Kind::Other => {}
        }
    }
    Ok(found)
}

// ---------------------------------------------------------------------------------------------
// FFmpeg arguments

/// Reads the video stream of `input`, still encoded, for [`mkv::rewrite`]. Frames keep the times
/// they have in the file. `part`: from and to where, in seconds from its start.
pub fn read_video_args(input: &Path, part: (f64, Option<f64>)) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-v", "error"].map(String::from).into();
    // `fps` can take a frame from a little earlier, and metadata can refer back to the keyframe.
    let from = (part.0 - 10.0).max(0.0);
    if from > 0.0 {
        a.extend(["-ss".into(), format!("{from:.3}")]);
    }
    if let Some(to) = part.1 {
        a.extend(["-t".into(), format!("{:.3}", to + 1.0 - from)]);
    }
    a.extend(["-copyts", "-i"].map(String::from));
    a.push(input.display().to_string());
    a.extend(["-map", "0:v:0", "-c", "copy", "-f", "matroska", "pipe:1"].map(String::from));
    a
}

/// Joins a video stream from [`DynamicHdrTrack::write`], on standard input, with everything else
/// of `encoded`, the file it was read from. Both keep their times, or picture and sound that
/// don't start together would move apart. `rate`: the output's frames a second, as FFmpeg
/// writes it. FFmpeg would leave out frames it can't handle and call it a success; it is told not to.
pub fn join_args(encoded: &Path, codec: Codec, container: Container, has_dovi: bool, rate: &str, output: &Path) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-y", "-loglevel", "error", "-xerror", "-copyts", "-f", "matroska", "-i", "pipe:0", "-i"].map(String::from).into();
    a.push(encoded.display().to_string());
    a.extend(["-map", "0:v:0", "-map", "1:a?"].map(String::from));
    if container == Container::Mkv {
        a.extend(["-map", "1:s?", "-map", "1:t?"].map(String::from));
    }
    a.extend(["-map_metadata", "1", "-map_chapters", "1", "-c", "copy"].map(String::from));
    let mut filters = Vec::new();
    if has_dovi {
        // Also writes the container's Dolby Vision record.
        filters.push("dovi_rpu=compression=none".to_string());
    }
    // Matroska rounds times to milliseconds; MP4 has room for the exact ones.
    let (num, den) = rate.split_once('/').unwrap_or((rate, "1"));
    if container == Container::Mp4
        && let (Ok(num), Ok(den)) = (num.parse::<u32>(), den.parse::<u32>())
        && num > 0
        && den > 0
    {
        let exact = |t: &str| format!("STARTPTS+round(({t}-STARTPTS)/{den})*{den}");
        filters.push(format!("setts=pts={}:dts={}:duration={den}:time_base=1/{num}:prescale=1", exact("PTS"), exact("DTS")));
    }
    if !filters.is_empty() {
        a.extend(["-bsf:v:0".into(), filters.join(",")]);
    }
    if container == Container::Mp4 {
        if codec == Codec::Hevc {
            a.extend(["-tag:v:0", "hvc1"].map(String::from));
        }
        a.extend(["-strict", "unofficial", "-movflags", "+faststart"].map(String::from));
    }
    a.push(output.display().to_string());
    a
}

// ---------------------------------------------------------------------------------------------
// Frequency-decoupled BT.2100 ICtCp intensity AI super-resolution

/// HDR transfer function supported by the BT.2100 `ICtCp` pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrTransfer {
    /// SMPTE ST 2084 Perceptual Quantizer (HDR10 / Dolby Vision 8.1 / HDR10+).
    Pq,
    /// ARIB STD-B67 Hybrid Log-Gamma (HLG / Dolby Vision 8.4).
    Hlg,
}

impl HdrTransfer {
    pub fn from_dynamic(dynamic: Dynamic) -> Option<Self> {
        match dynamic {
            Dynamic::Hdr10 => Some(Self::Pq),
            Dynamic::Hlg => Some(Self::Hlg),
            Dynamic::Sdr => None,
        }
    }
}

/// Planar BT.2100 `ICtCp` frame (`I` in `[0, 1]`, `Ct` and `Cp` in `[-0.5, 0.5]`).
#[derive(Debug, Clone)]
pub struct IctcpFrame {
    pub width: u32,
    pub height: u32,
    pub transfer: HdrTransfer,
    pub i: Vec<f32>,
    pub ct: Vec<f32>,
    pub cp: Vec<f32>,
}

impl IctcpFrame {
    /// Maximum perceptual intensity `I` across the frame (used to clamp high-pass detail so
    /// peak highlights never overshoot the source).
    pub fn max_intensity(&self) -> f32 {
        self.i.iter().copied().fold(0.0f32, f32::max).clamp(0.0, 1.0)
    }
}

// SMPTE ST 2084 (PQ) constants.
const PQ_M1: f64 = 2610.0 / 16384.0;
const PQ_M2: f64 = 2523.0 / 4096.0 * 128.0;
const PQ_C1: f64 = 3424.0 / 4096.0;
const PQ_C2: f64 = 2413.0 / 4096.0 * 32.0;
const PQ_C3: f64 = 2392.0 / 4096.0 * 32.0;

// ARIB STD-B67 (HLG) constants.
const HLG_A: f64 = 0.178_832_77;
const HLG_B: f64 = 0.284_668_92;
const HLG_C: f64 = 0.559_910_73;
/// Nominal HLG display peak (1,000 nits) normalized to PQ's 10,000-nit reference.
const HLG_PEAK_SCALE: f64 = 0.1;

/// SMPTE ST 2084 PQ EOTF: maps non-linear PQ signal `[0, 1]` to linear light `[0, 1]`
/// where `1.0` equals `10,000 cd/m²`.
#[inline]
pub fn pq_eotf(e: f64) -> f64 {
    let e = e.clamp(0.0, 1.0);
    if e <= 0.0 {
        return 0.0;
    }
    let ep = e.powf(1.0 / PQ_M2);
    let num = (ep - PQ_C1).max(0.0);
    let den = (PQ_C2 - PQ_C3 * ep).max(1e-12);
    (num / den).powf(1.0 / PQ_M1)
}

/// SMPTE ST 2084 PQ inverse EOTF (OETF): maps linear light `[0, 1]` (`1.0 = 10,000 nits`) to
/// non-linear PQ signal `[0, 1]`.
#[inline]
pub fn pq_inv_eotf(y: f64) -> f64 {
    let y = y.clamp(0.0, 1.0);
    if y <= 0.0 {
        return 0.0;
    }
    let ym = y.powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * ym) / (1.0 + PQ_C3 * ym)).powf(PQ_M2)
}

/// HLG inverse OETF: maps HLG signal `[0, 1]` to scene linear `[0, 1]`.
#[inline]
pub fn hlg_inv_oetf(e: f64) -> f64 {
    let e = e.clamp(0.0, 1.0);
    if e <= 0.5 {
        (e * e) / 3.0
    } else {
        (((e - HLG_C) / HLG_A).exp() + HLG_B) / 12.0
    }
}

/// HLG OETF: maps scene linear `[0, 1]` to HLG signal `[0, 1]`.
#[inline]
pub fn hlg_oetf(y: f64) -> f64 {
    let y = y.clamp(0.0, 1.0);
    if y <= 1.0 / 12.0 {
        (3.0 * y).sqrt()
    } else {
        HLG_A * (12.0 * y - HLG_B).ln() + HLG_C
    }
}

// Exact BT.2100 1/4096 matrices for linear BT.2020 RGB -> LMS and PQ(LMS) -> ICtCp.
const RGB2020_TO_LMS: [[f64; 3]; 3] = [
    [1688.0 / 4096.0, 2146.0 / 4096.0, 262.0 / 4096.0],
    [683.0 / 4096.0, 2951.0 / 4096.0, 462.0 / 4096.0],
    [99.0 / 4096.0, 309.0 / 4096.0, 3688.0 / 4096.0],
];

const LMSP_TO_ICTCP: [[f64; 3]; 3] = [
    [2048.0 / 4096.0, 2048.0 / 4096.0, 0.0],
    [6610.0 / 4096.0, -13613.0 / 4096.0, 7003.0 / 4096.0],
    [17933.0 / 4096.0, -17390.0 / 4096.0, -543.0 / 4096.0],
];

const fn invert_3x3(m: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let c00 = m[1][1] * m[2][2] - m[1][2] * m[2][1];
    let c01 = -(m[1][0] * m[2][2] - m[1][2] * m[2][0]);
    let c02 = m[1][0] * m[2][1] - m[1][1] * m[2][0];
    let c10 = -(m[0][1] * m[2][2] - m[0][2] * m[2][1]);
    let c11 = m[0][0] * m[2][2] - m[0][2] * m[2][0];
    let c12 = -(m[0][0] * m[2][1] - m[0][1] * m[2][0]);
    let c20 = m[0][1] * m[1][2] - m[0][2] * m[1][1];
    let c21 = -(m[0][0] * m[1][2] - m[0][2] * m[1][0]);
    let c22 = m[0][0] * m[1][1] - m[0][1] * m[1][0];
    let det = m[0][0] * c00 + m[0][1] * c01 + m[0][2] * c02;
    [
        [c00 / det, c10 / det, c20 / det],
        [c01 / det, c11 / det, c21 / det],
        [c02 / det, c12 / det, c22 / det],
    ]
}

const LMS_TO_RGB2020: [[f64; 3]; 3] = invert_3x3(RGB2020_TO_LMS);
const ICTCP_TO_LMSP: [[f64; 3]; 3] = invert_3x3(LMSP_TO_ICTCP);

#[inline]
fn mul3(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

/// Converts linear BT.2020 RGB (`1.0 = 10,000 nits`) to BT.2100 `ICtCp`.
#[inline]
pub fn linear_bt2020_to_ictcp(rgb: [f64; 3]) -> [f64; 3] {
    let lms = mul3(&RGB2020_TO_LMS, [rgb[0].max(0.0), rgb[1].max(0.0), rgb[2].max(0.0)]);
    let lmsp = [pq_inv_eotf(lms[0]), pq_inv_eotf(lms[1]), pq_inv_eotf(lms[2])];
    mul3(&LMSP_TO_ICTCP, lmsp)
}

/// Converts BT.2100 `ICtCp` back to linear BT.2020 RGB (`1.0 = 10,000 nits`).
#[inline]
pub fn ictcp_to_linear_bt2020(ictcp: [f64; 3]) -> [f64; 3] {
    let lmsp = mul3(&ICTCP_TO_LMSP, ictcp);
    let lms = [pq_eotf(lmsp[0]), pq_eotf(lmsp[1]), pq_eotf(lmsp[2])];
    let rgb = mul3(&LMS_TO_RGB2020, lms);
    [rgb[0].clamp(0.0, 1.0), rgb[1].clamp(0.0, 1.0), rgb[2].clamp(0.0, 1.0)]
}

/// Converts non-linear BT.2020 PQ or HLG RGB `[0, 1]` to BT.2100 `ICtCp`.
#[inline]
pub fn rgb2020_signal_to_ictcp(rgb: [f64; 3], transfer: HdrTransfer) -> [f64; 3] {
    let lin = match transfer {
        HdrTransfer::Pq => [pq_eotf(rgb[0]), pq_eotf(rgb[1]), pq_eotf(rgb[2])],
        HdrTransfer::Hlg => [
            hlg_inv_oetf(rgb[0]) * HLG_PEAK_SCALE,
            hlg_inv_oetf(rgb[1]) * HLG_PEAK_SCALE,
            hlg_inv_oetf(rgb[2]) * HLG_PEAK_SCALE,
        ],
    };
    linear_bt2020_to_ictcp(lin)
}

/// Converts BT.2100 `ICtCp` back to non-linear BT.2020 PQ or HLG RGB `[0, 1]`.
#[inline]
pub fn ictcp_to_rgb2020_signal(ictcp: [f64; 3], transfer: HdrTransfer) -> [f64; 3] {
    let lin = ictcp_to_linear_bt2020(ictcp);
    match transfer {
        HdrTransfer::Pq => [pq_inv_eotf(lin[0]), pq_inv_eotf(lin[1]), pq_inv_eotf(lin[2])],
        HdrTransfer::Hlg => [
            hlg_oetf((lin[0] / HLG_PEAK_SCALE).clamp(0.0, 1.0)),
            hlg_oetf((lin[1] / HLG_PEAK_SCALE).clamp(0.0, 1.0)),
            hlg_oetf((lin[2] / HLG_PEAK_SCALE).clamp(0.0, 1.0)),
        ],
    }
}

// ITU-R BT.2020 NCL YCbCr limited-range 10-bit conversion helpers (Y: 64..=940, Cb/Cr: 64..=960).
const BT2020_KR: f64 = 0.2627;
const BT2020_KG: f64 = 0.6780;
const BT2020_KB: f64 = 0.0593;

#[inline]
fn ycbcr10_bt2020_to_rgb_signal(y10: u16, cb10: u16, cr10: u16) -> [f64; 3] {
    let y = (f64::from(y10) - 64.0) / 876.0;
    let cb = (f64::from(cb10) - 512.0) / 896.0;
    let cr = (f64::from(cr10) - 512.0) / 896.0;
    let r = y + 2.0 * (1.0 - BT2020_KR) * cr;
    let b = y + 2.0 * (1.0 - BT2020_KB) * cb;
    let g = (y - BT2020_KR * r - BT2020_KB * b) / BT2020_KG;
    [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)]
}

#[inline]
fn rgb_signal_to_ycbcr10_bt2020(rgb: [f64; 3]) -> (u16, u16, u16) {
    let (r, g, b) = (rgb[0].clamp(0.0, 1.0), rgb[1].clamp(0.0, 1.0), rgb[2].clamp(0.0, 1.0));
    let y = BT2020_KR * r + BT2020_KG * g + BT2020_KB * b;
    let cb = (b - y) / (2.0 * (1.0 - BT2020_KB));
    let cr = (r - y) / (2.0 * (1.0 - BT2020_KR));
    let y10 = (y * 876.0 + 64.0).round().clamp(64.0, 940.0) as u16;
    let cb10 = (cb * 896.0 + 512.0).round().clamp(64.0, 960.0) as u16;
    let cr10 = (cr * 896.0 + 512.0).round().clamp(64.0, 960.0) as u16;
    (y10, cb10, cr10)
}

#[inline]
fn read_p010_u10(buf: &[u8], byte_offset: usize) -> u16 {
    u16::from_le_bytes([buf[byte_offset], buf[byte_offset + 1]]) >> 6
}

#[inline]
fn write_p010_u10(buf: &mut [u8], byte_offset: usize, val10: u16) {
    let shifted = (val10 & 0x03FF) << 6;
    let bytes = shifted.to_le_bytes();
    buf[byte_offset] = bytes[0];
    buf[byte_offset + 1] = bytes[1];
}

/// Expected byte length of a 10-bit `p010le` frame (`Y` 16-bit plane + half-height interleaved `UV`).
pub fn p010_frame_bytes(width: u32, height: u32) -> usize {
    let w = width as usize;
    let h = height as usize;
    let y_bytes = w * h * 2;
    let uv_h = h.div_ceil(2);
    let uv_w = w.div_ceil(2) * 2; // pairs of u16 (Cb, Cr)
    y_bytes + uv_h * uv_w * 2
}

/// Converts a 10-bit BT.2020 `p010le` frame to planar BT.2100 `ICtCp`.
pub fn ictcp_from_p010(p010: &[u8], width: u32, height: u32, transfer: HdrTransfer) -> Result<IctcpFrame> {
    let need = p010_frame_bytes(width, height);
    ensure!(p010.len() >= need, "p010le buffer too short: need {need} bytes, got {}", p010.len());
    ictcp_from_p010_roi(p010, (width, height), (0, 0, width, height), transfer)
}

/// Converts an `(x0, y0, rw, rh)` ROI of a 10-bit BT.2020 `p010le` frame to planar BT.2100 `ICtCp`.
pub fn ictcp_from_p010_roi(
    p010: &[u8],
    (w, h): (u32, u32),
    (x0, y0, rw, rh): (u32, u32, u32, u32),
    transfer: HdrTransfer,
) -> Result<IctcpFrame> {
    let need = p010_frame_bytes(w, h);
    ensure!(p010.len() >= need, "p010le buffer too short: need {need} bytes, got {}", p010.len());
    ensure!(x0 + rw <= w && y0 + rh <= h, "ROI out of bounds");
    let wu = w as usize;
    let hu = h as usize;
    let uv_offset = wu * hu * 2;
    let uv_stride = wu.div_ceil(2) * 4; // bytes per UV row (2 u16 per 2x2 chroma cell)
    let n = rw as usize * rh as usize;
    let mut i_plane = vec![0.0f32; n];
    let mut ct_plane = vec![0.0f32; n];
    let mut cp_plane = vec![0.0f32; n];

    for ry in 0..rh as usize {
        let sy = y0 as usize + ry;
        let uv_row = uv_offset + (sy / 2) * uv_stride;
        for rx in 0..rw as usize {
            let sx = x0 as usize + rx;
            let y10 = read_p010_u10(p010, (sy * wu + sx) * 2);
            let uv_cell = uv_row + (sx / 2) * 4;
            let cb10 = read_p010_u10(p010, uv_cell);
            let cr10 = read_p010_u10(p010, uv_cell + 2);
            let rgb = ycbcr10_bt2020_to_rgb_signal(y10, cb10, cr10);
            let [iv, ct, cp] = rgb2020_signal_to_ictcp(rgb, transfer);
            let idx = ry * rw as usize + rx;
            i_plane[idx] = iv as f32;
            ct_plane[idx] = ct as f32;
            cp_plane[idx] = cp as f32;
        }
    }
    Ok(IctcpFrame { width: rw, height: rh, transfer, i: i_plane, ct: ct_plane, cp: cp_plane })
}

/// Converts a planar BT.2100 `ICtCp` frame back to 10-bit BT.2020 `p010le`.
pub fn ictcp_to_p010(frame: &IctcpFrame) -> Vec<u8> {
    let mut out = vec![0u8; p010_frame_bytes(frame.width, frame.height)];
    write_ictcp_to_p010_roi(&mut out, (frame.width, frame.height), (0, 0), frame, None);
    out
}

/// Writes a planar `IctcpFrame` back into `(x0, y0)` of a 10-bit BT.2020 `p010le` frame.
/// When `mask` is `Some(m)`, pixels with `m[idx] <= 1e-4` leave the original `p010` bytes untouched.
pub fn write_ictcp_to_p010_roi(
    p010: &mut [u8],
    (w, h): (u32, u32),
    (x0, y0): (u32, u32),
    frame: &IctcpFrame,
    mask: Option<&[f32]>,
) {
    let wu = w as usize;
    let hu = h as usize;
    let rw = frame.width as usize;
    let rh = frame.height as usize;
    let uv_offset = wu * hu * 2;
    let uv_stride = wu.div_ceil(2) * 4;

    // First write Y samples and accumulate 2x2 Cb/Cr averages per chroma cell.
    let mut cb_tmp = vec![0u16; rw * rh];
    let mut cr_tmp = vec![0u16; rw * rh];
    let mut touched = vec![false; rw * rh];
    for ry in 0..rh {
        let sy = y0 as usize + ry;
        if sy >= hu {
            continue;
        }
        for rx in 0..rw {
            let sx = x0 as usize + rx;
            if sx >= wu {
                continue;
            }
            let idx = ry * rw + rx;
            if let Some(m) = mask
                && m[idx] <= 1e-4
            {
                continue;
            }
            let rgb = ictcp_to_rgb2020_signal([f64::from(frame.i[idx]), f64::from(frame.ct[idx]), f64::from(frame.cp[idx])], frame.transfer);
            let (y10, cb10, cr10) = rgb_signal_to_ycbcr10_bt2020(rgb);
            write_p010_u10(p010, (sy * wu + sx) * 2, y10);
            cb_tmp[idx] = cb10;
            cr_tmp[idx] = cr10;
            touched[idx] = true;
        }
    }

    // Write chroma for 2x2 blocks that had at least one touched pixel.
    let cy_start = (y0 as usize) / 2;
    let cy_end = (y0 as usize + rh).div_ceil(2).min(hu.div_ceil(2));
    let cx_start = (x0 as usize) / 2;
    let cx_end = (x0 as usize + rw).div_ceil(2).min(wu.div_ceil(2));
    for cy in cy_start..cy_end {
        let uv_row = uv_offset + cy * uv_stride;
        for cx in cx_start..cx_end {
            let (mut cb_sum, mut cr_sum, mut cnt) = (0u32, 0u32, 0u32);
            for dy in 0..2 {
                let sy = cy * 2 + dy;
                if sy < y0 as usize || sy >= y0 as usize + rh {
                    continue;
                }
                let ry = sy - y0 as usize;
                for dx in 0..2 {
                    let sx = cx * 2 + dx;
                    if sx < x0 as usize || sx >= x0 as usize + rw {
                        continue;
                    }
                    let rx = sx - x0 as usize;
                    let idx = ry * rw + rx;
                    if touched[idx] {
                        cb_sum += u32::from(cb_tmp[idx]);
                        cr_sum += u32::from(cr_tmp[idx]);
                        cnt += 1;
                    }
                }
            }
            if let (Some(cb_avg), Some(cr_avg)) = ((cb_sum + cnt / 2).checked_div(cnt), (cr_sum + cnt / 2).checked_div(cnt)) {
                let uv_cell = uv_row + cx * 4;
                write_p010_u10(p010, uv_cell, cb_avg as u16);
                write_p010_u10(p010, uv_cell + 2, cr_avg as u16);
            }
        }
    }
}

/// Converts an interleaved 16-bit BT.2020 RGB frame (`rgb48` as `&[u16]`) to BT.2100 `ICtCp`.
pub fn ictcp_from_rgb16(rgb16: &[u16], width: u32, height: u32, transfer: HdrTransfer) -> Result<IctcpFrame> {
    let n = width as usize * height as usize;
    ensure!(rgb16.len() >= n * 3, "rgb16 buffer too short: need {} samples, got {}", n * 3, rgb16.len());
    let mut i_plane = vec![0.0f32; n];
    let mut ct_plane = vec![0.0f32; n];
    let mut cp_plane = vec![0.0f32; n];
    for idx in 0..n {
        let rgb = [
            f64::from(rgb16[idx * 3]) / 65535.0,
            f64::from(rgb16[idx * 3 + 1]) / 65535.0,
            f64::from(rgb16[idx * 3 + 2]) / 65535.0,
        ];
        let [iv, ct, cp] = rgb2020_signal_to_ictcp(rgb, transfer);
        i_plane[idx] = iv as f32;
        ct_plane[idx] = ct as f32;
        cp_plane[idx] = cp as f32;
    }
    Ok(IctcpFrame { width, height, transfer, i: i_plane, ct: ct_plane, cp: cp_plane })
}

/// Converts a planar BT.2100 `ICtCp` frame back to interleaved 16-bit BT.2020 RGB (`rgb48`).
pub fn ictcp_to_rgb16(frame: &IctcpFrame) -> Vec<u16> {
    let n = frame.width as usize * frame.height as usize;
    let mut out = vec![0u16; n * 3];
    for idx in 0..n {
        let rgb = ictcp_to_rgb2020_signal([f64::from(frame.i[idx]), f64::from(frame.ct[idx]), f64::from(frame.cp[idx])], frame.transfer);
        out[idx * 3] = (rgb[0] * 65535.0).round().clamp(0.0, 65535.0) as u16;
        out[idx * 3 + 1] = (rgb[1] * 65535.0).round().clamp(0.0, 65535.0) as u16;
        out[idx * 3 + 2] = (rgb[2] * 65535.0).round().clamp(0.0, 65535.0) as u16;
    }
    out
}

/// Replicates `I in [0, 1]` from an [`IctcpFrame`] into a 3-channel `[I, I, I]` RGB24 buffer
/// suitable for 8-bit ONNX super-resolution models.
pub fn ictcp_intensity_to_rgb24(frame: &IctcpFrame) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(frame.i.len() * 3);
    for &iv in &frame.i {
        let v = (iv.clamp(0.0, 1.0) * 255.0).round() as u8;
        rgb.push(v);
        rgb.push(v);
        rgb.push(v);
    }
    rgb
}

/// Converts a 10-bit BT.2020 `p010le` frame to `ICtCp` and extracts its 3-channel `[I, I, I]`
/// RGB24 intensity image for ONNX SR.
pub fn ictcp_extract_intensity_rgb24(p010: &[u8], width: u32, height: u32, transfer: HdrTransfer) -> Result<(Vec<u8>, IctcpFrame)> {
    let frame = ictcp_from_p010(p010, width, height, transfer)?;
    let rgb = ictcp_intensity_to_rgb24(&frame);
    Ok((rgb, frame))
}

/// Converts a 16-bit BT.2020 RGB frame to `ICtCp` and extracts its 3-channel `[I, I, I]` RGB24
/// intensity image for ONNX SR.
pub fn ictcp_extract_intensity_rgb24_from_rgb16(rgb16: &[u16], width: u32, height: u32, transfer: HdrTransfer) -> Result<(Vec<u8>, IctcpFrame)> {
    let frame = ictcp_from_rgb16(rgb16, width, height, transfer)?;
    let rgb = ictcp_intensity_to_rgb24(&frame);
    Ok((rgb, frame))
}

/// Separable 2D Gaussian blur `G_sigma` with clamp-to-edge boundaries.
pub fn gaussian_blur_f32(plane: &[f32], width: usize, height: usize, sigma: f32) -> Vec<f32> {
    if width == 0 || height == 0 || plane.len() < width * height {
        return Vec::new();
    }
    if sigma <= 1e-4 {
        return plane[..width * height].to_vec();
    }
    let radius = (sigma * 3.0).ceil().max(1.0) as usize;
    let inv_2s2 = 1.0 / (2.0 * sigma * sigma);
    let mut kernel = Vec::with_capacity(radius * 2 + 1);
    let mut sum = 0.0f32;
    for k in -(radius as isize)..=(radius as isize) {
        let w = (-((k * k) as f32) * inv_2s2).exp();
        kernel.push(w);
        sum += w;
    }
    for w in &mut kernel {
        *w /= sum;
    }

    let n = width * height;
    let mut tmp = vec![0.0f32; n];
    let mut out = vec![0.0f32; n];
    let w_max = (width - 1) as isize;
    let h_max = (height - 1) as isize;

    // Horizontal pass.
    for y in 0..height {
        let row = y * width;
        for x in 0..width {
            let mut acc = 0.0f32;
            for (ki, &kw) in kernel.iter().enumerate() {
                let sx = (x as isize + ki as isize - radius as isize).clamp(0, w_max) as usize;
                acc += plane[row + sx] * kw;
            }
            tmp[row + x] = acc;
        }
    }
    // Vertical pass.
    for y in 0..height {
        let row = y * width;
        for x in 0..width {
            let mut acc = 0.0f32;
            for (ki, &kw) in kernel.iter().enumerate() {
                let sy = (y as isize + ki as isize - radius as isize).clamp(0, h_max) as usize;
                acc += tmp[sy * width + x] * kw;
            }
            out[row + x] = acc;
        }
    }
    out
}

/// Frequency-decoupled high-pass detail injection:
/// `I_out = clamp(I_lanczos + (I_sr - G_sigma(I_sr)), 0.0, source_max_i)` with `sigma = 3.0`.
///
/// Guarantees zero low-frequency tone drift on flat patches (`I_sr == G_sigma(I_sr)`) and zero
/// peak-luminance overshoot above `source_max_i`.
pub fn ictcp_inject_high_pass(
    base_lanczos_i: &[f32],
    sr_i: &[f32],
    width: usize,
    height: usize,
    source_max_i: f32,
) -> Vec<f32> {
    let n = width * height;
    if n == 0 || base_lanczos_i.len() < n || sr_i.len() < n {
        return Vec::new();
    }
    let sr_low = gaussian_blur_f32(&sr_i[..n], width, height, ICTCP_HIGHPASS_SIGMA);
    let max_i = source_max_i.clamp(0.0, 1.0);
    let mut out = Vec::with_capacity(n);
    for idx in 0..n {
        let hp = sr_i[idx] - sr_low[idx];
        out.push((base_lanczos_i[idx] + hp).clamp(0.0, max_i));
    }
    out
}

/// Extracts normalized `[0, 1]` intensity from an RGB24 `[I, I, I]` SR output frame.
pub fn rgb24_to_intensity(rgb24: &[u8]) -> Vec<f32> {
    rgb24
        .as_chunks::<3>()
        .0
        .iter()
        .map(|px| (f32::from(px[0]) + f32::from(px[1]) + f32::from(px[2])) / (3.0 * 255.0))
        .collect()
}

/// Extracts normalized `[0, 1]` intensity `I_sr` from plane 0 (`Y`, limited-range BT.709
/// `16 + 219 * I_sr`) of an ONNX `yuv444p` or `nv12` output produced from neutral `[I, I, I]` input.
pub fn y_plane_to_intensity(y_plane: &[u8]) -> Vec<f32> {
    y_plane.iter().map(|&y| ((f32::from(y) - 16.0) / 219.0).clamp(0.0, 1.0)).collect()
}

/// Separable bilinear resize of a single `f32` plane from `(src_w, src_h)` to `(dst_w, dst_h)`.
/// Strictly monotone (zero ringing / zero overshoot).
pub fn resize_plane_bilinear_f32(src: &[f32], src_w: usize, src_h: usize, dst_w: usize, dst_h: usize) -> Vec<f32> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || src.len() < src_w * src_h {
        return Vec::new();
    }
    if src_w == dst_w && src_h == dst_h {
        return src[..src_w * src_h].to_vec();
    }
    // Precompute horizontal interpolation taps.
    let mut x_taps: Vec<(usize, usize, f32)> = Vec::with_capacity(dst_w);
    let sx_scale = src_w as f32 / dst_w as f32;
    let max_x = (src_w - 1) as f32;
    for dx in 0..dst_w {
        let sx = ((dx as f32 + 0.5) * sx_scale - 0.5).clamp(0.0, max_x);
        let x0 = sx.floor() as usize;
        let x1 = (x0 + 1).min(src_w - 1);
        x_taps.push((x0, x1, sx - x0 as f32));
    }
    // Horizontal pass: (src_w, src_h) -> (dst_w, src_h).
    let mut tmp = vec![0.0f32; dst_w * src_h];
    for sy in 0..src_h {
        let srow = &src[sy * src_w..(sy + 1) * src_w];
        let drow = &mut tmp[sy * dst_w..(sy + 1) * dst_w];
        for (dx, &(x0, x1, fx)) in x_taps.iter().enumerate() {
            drow[dx] = srow[x0] + (srow[x1] - srow[x0]) * fx;
        }
    }
    // Vertical pass: (dst_w, src_h) -> (dst_w, dst_h).
    let mut out = vec![0.0f32; dst_w * dst_h];
    let sy_scale = src_h as f32 / dst_h as f32;
    let max_y = (src_h - 1) as f32;
    for dy in 0..dst_h {
        let sy = ((dy as f32 + 0.5) * sy_scale - 0.5).clamp(0.0, max_y);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(src_h - 1);
        let fy = sy - y0 as f32;
        let r0 = &tmp[y0 * dst_w..(y0 + 1) * dst_w];
        let r1 = &tmp[y1 * dst_w..(y1 + 1) * dst_w];
        let dst_row = &mut out[dy * dst_w..(dy + 1) * dst_w];
        for dx in 0..dst_w {
            dst_row[dx] = r0[dx] + (r1[dx] - r0[dx]) * fy;
        }
    }
    out
}

/// Upscales all three planes (`I`, `Ct`, `Cp`) of an [`IctcpFrame`] to `(dst_w, dst_h)` using
/// separable monotone bilinear interpolation.
pub fn ictcp_upscale(frame: &IctcpFrame, dst_w: u32, dst_h: u32) -> IctcpFrame {
    let (sw, sh, dw, dh) = (frame.width as usize, frame.height as usize, dst_w as usize, dst_h as usize);
    IctcpFrame {
        width: dst_w,
        height: dst_h,
        transfer: frame.transfer,
        i: resize_plane_bilinear_f32(&frame.i, sw, sh, dw, dh),
        ct: resize_plane_bilinear_f32(&frame.ct, sw, sh, dw, dh),
        cp: resize_plane_bilinear_f32(&frame.cp, sw, sh, dw, dh),
    }
}

/// Injects high-pass `I` detail from normalized `sr_i` (`[0, 1]`) onto `base_lanczos` (keeping
/// `Ct_lanczos` and `Cp_lanczos` intact) and inverts back to 10-bit BT.2020 `p010le`.
pub fn ictcp_reconstruct_p010_from_intensity(base_lanczos: &IctcpFrame, sr_i: &[f32], source_max_i: f32) -> Result<Vec<u8>> {
    let n = base_lanczos.width as usize * base_lanczos.height as usize;
    ensure!(sr_i.len() >= n, "SR intensity buffer too short: need {n}, got {}", sr_i.len());
    let i_out = ictcp_inject_high_pass(&base_lanczos.i, &sr_i[..n], base_lanczos.width as usize, base_lanczos.height as usize, source_max_i);
    let merged = IctcpFrame {
        width: base_lanczos.width,
        height: base_lanczos.height,
        transfer: base_lanczos.transfer,
        i: i_out,
        ct: base_lanczos.ct.clone(),
        cp: base_lanczos.cp.clone(),
    };
    Ok(ictcp_to_p010(&merged))
}

/// End-to-end HDR `ICtCp` AI frame reconstruction from an ONNX `Y` plane (`sr_y_plane`, limited
/// BT.709 `16 + 219 * I_sr` at `dst_w × dst_h`) and the source [`IctcpFrame`]:
/// upscales base `(I, Ct, Cp)` to `(dst_w, dst_h)`, extracts `I_sr`, injects high-pass detail
/// clamped to `src_base.max_intensity()`, and encodes back to 10-bit BT.2020 `p010le`.
pub fn ictcp_reconstruct_p010_from_y_plane(src_base: &IctcpFrame, sr_y_plane: &[u8], dst_w: u32, dst_h: u32) -> Result<Vec<u8>> {
    let n = dst_w as usize * dst_h as usize;
    ensure!(sr_y_plane.len() >= n, "SR Y plane buffer too short: need {n}, got {}", sr_y_plane.len());
    let source_max_i = src_base.max_intensity();
    let up_base = if (src_base.width, src_base.height) == (dst_w, dst_h) {
        src_base.clone()
    } else {
        ictcp_upscale(src_base, dst_w, dst_h)
    };
    let sr_i = y_plane_to_intensity(&sr_y_plane[..n]);
    ictcp_reconstruct_p010_from_intensity(&up_base, &sr_i, source_max_i)
}

/// Injects high-pass `I` detail from `sr_rgb24` onto `base_lanczos` (keeping `Ct_lanczos` and
/// `Cp_lanczos` intact) and inverts back to 10-bit BT.2020 `p010le`.
pub fn ictcp_reconstruct_p010(base_lanczos: &IctcpFrame, sr_rgb24: &[u8], source_max_i: f32) -> Result<Vec<u8>> {
    let n = base_lanczos.width as usize * base_lanczos.height as usize;
    ensure!(sr_rgb24.len() >= n * 3, "SR RGB24 buffer too short");
    let sr_i = rgb24_to_intensity(&sr_rgb24[..n * 3]);
    ictcp_reconstruct_p010_from_intensity(base_lanczos, &sr_i, source_max_i)
}

/// Injects high-pass `I` detail from `sr_rgb24` onto `base_lanczos` (keeping `Ct_lanczos` and
/// `Cp_lanczos` intact) and inverts back to 16-bit BT.2020 RGB (`rgb48`).
pub fn ictcp_reconstruct_rgb16(base_lanczos: &IctcpFrame, sr_rgb24: &[u8], source_max_i: f32) -> Result<Vec<u16>> {
    let n = base_lanczos.width as usize * base_lanczos.height as usize;
    ensure!(sr_rgb24.len() >= n * 3, "SR RGB24 buffer too short");
    let sr_i = rgb24_to_intensity(&sr_rgb24[..n * 3]);
    let i_out = ictcp_inject_high_pass(&base_lanczos.i, &sr_i, base_lanczos.width as usize, base_lanczos.height as usize, source_max_i);
    let merged = IctcpFrame {
        width: base_lanczos.width,
        height: base_lanczos.height,
        transfer: base_lanczos.transfer,
        i: i_out,
        ct: base_lanczos.ct.clone(),
        cp: base_lanczos.cp.clone(),
    };
    Ok(ictcp_to_rgb16(&merged))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use dolby_vision::rpu::generate::{GenerateConfig, GenerateProfile, VideoShot};
    use dolby_vision::rpu::rpu_data_nlq::RpuDataNlq;
    use hdr10plus::metadata::DistributionMaxRgb;

    fn sample_rpu(profile: GenerateProfile) -> DoviRpu {
        let cfg = GenerateConfig {
            profile,
            length: 1,
            shots: vec![VideoShot { start: 0, duration: 1, ..Default::default() }],
            ..Default::default()
        };
        cfg.generate_rpu_list().unwrap().into_iter().next().unwrap()
    }

    fn sample_profile7_rpu() -> DoviRpu {
        let mut rpu = sample_rpu(GenerateProfile::Profile81);
        rpu.dovi_profile = 7;
        rpu.header.vdr_rpu_profile = 1;
        rpu.header.el_spatial_resampling_filter_flag = true;
        rpu.header.disable_residual_flag = false;
        rpu.header.vdr_bit_depth_minus8 = 4;
        if let Some(m) = rpu.rpu_data_mapping.as_mut() {
            m.nlq_method_idc = Some(dolby_vision::rpu::rpu_data_mapping::DoviNlqMethod::LinearDeadzone);
            m.nlq_num_pivots_minus2 = Some(0);
            m.nlq_pred_pivot_value = Some([0, 1023]);
            m.nlq = Some(RpuDataNlq::mel_default());
        }
        rpu.modified = true;
        rpu
    }

    fn sample_hdr10plus() -> Hdr10PlusMetadata {
        let pcts = [1u8, 5, 10, 25, 50, 75, 90, 95, 99];
        Hdr10PlusMetadata {
            profile: "A".into(),
            itu_t_t35_country_code: ITU_T35_COUNTRY_CODE_US,
            itu_t_t35_terminal_provider_code: HDR10PLUS_PROVIDER_CODE,
            itu_t_t35_terminal_provider_oriented_code: 0x0001,
            application_identifier: 4,
            application_version: 1,
            num_windows: 1,
            targeted_system_display_maximum_luminance: 0,
            maxscl: [40_000, 40_000, 40_000],
            average_maxrgb: 8_000,
            num_distribution_maxrgb_percentiles: pcts.len() as u8,
            distribution_maxrgb: pcts.iter().enumerate().map(|(i, &p)| DistributionMaxRgb { percentage: p, percentile: (i as u32 + 1) * 4000 }).collect(),
            fraction_bright_pixels: 0,
            ..Default::default()
        }
    }

    /// Metadata that says which frame it belongs to.
    fn numbered(n: u32) -> FrameMetadata {
        let hdr10plus = Hdr10PlusMetadata { targeted_system_display_maximum_luminance: n, ..sample_hdr10plus() };
        let mut rpu = sample_rpu(GenerateProfile::Profile81);
        if let Some(d) = rpu.vdr_dm_data.as_mut() {
            d.source_max_pq = n as u16;
        }
        rpu.modified = true;
        FrameMetadata { at: 0.0, dovi: Some(for_output(rpu).unwrap()), hdr10plus: hdr10plus_payload(&hdr10plus) }
    }

    fn numbers(f: &FrameMetadata) -> (Option<u32>, Option<u32>) {
        let dovi = f.dovi.as_ref().map(|n| u32::from(DoviRpu::parse_unspec62_nalu(n).unwrap().vdr_dm_data.unwrap().source_max_pq));
        (dovi, f.hdr10plus.as_ref().map(|p| Hdr10PlusMetadata::parse(p).unwrap().targeted_system_display_maximum_luminance))
    }

    /// Puts metadata into each frame of an encoded stream that carries the frame's number.
    pub(crate) fn number_frames(from: impl std::io::Read, out: impl std::io::Write, codec: Codec, rate: f64) -> Result<()> {
        mkv::rewrite(from, out, |stream, at, data| {
            let meta = numbered(100 + (at * rate).round() as u32);
            Ok(Some(if codec == Codec::Av1 { meta.put_in_av1(data)? } else { meta.put_in_hevc(data, nalu_length(stream))? }))
        })
    }

    fn hevc_frame(nalus: &[&[u8]]) -> Vec<u8> {
        nalus.iter().flat_map(|n| [&(n.len() as u32).to_be_bytes()[..], n].concat()).collect()
    }

    #[test]
    fn dv_profile7_and_profile5_convert_to_8_1() {
        let mut p7 = sample_profile7_rpu();
        assert_eq!(p7.dovi_profile, 7);
        convert_rpu_to_profile81(&mut p7).unwrap();
        assert_eq!(p7.dovi_profile, 8);
        assert!(p7.header.disable_residual_flag);
        assert!(!p7.header.el_spatial_resampling_filter_flag);

        let mut p5 = sample_rpu(GenerateProfile::Profile5);
        assert_eq!(p5.dovi_profile, 5);
        convert_rpu_to_profile81(&mut p5).unwrap();
        assert_eq!(p5.dovi_profile, 8);
        assert!(!p5.header.bl_video_full_range_flag);
    }

    #[test]
    fn metadata_that_refers_back_is_filled_in() {
        let whole = sample_rpu(GenerateProfile::Profile81);
        let mut short = whole.clone();
        short.header.use_prev_vdr_rpu_flag = true;
        short.header.reserved_zero_3bits = 1;
        short.rpu_data_mapping = None;
        let mut display = VdrDmData { compressed: true, scene_refresh_flag: 1, cmv29_metadata: whole.vdr_dm_data.as_ref().unwrap().cmv29_metadata.clone(), ..Default::default() };
        display.remove_metadata_level(6);
        short.vdr_dm_data = Some(display);
        short.modified = true;
        // As it is in a file.
        let short = DoviRpu::parse_unspec62_nalu(&short.write_hevc_unspec62_nalu().unwrap()).unwrap();
        assert!(short.rpu_data_mapping.is_none());

        assert_eq!(DoviSoFar::default().next(short.clone()).unwrap(), None, "nothing came before it");
        let mut so_far = DoviSoFar::default();
        so_far.next(whole.clone()).unwrap().unwrap();
        let filled = DoviRpu::parse_unspec62_nalu(&so_far.next(short).unwrap().unwrap()).unwrap();
        assert_eq!(format!("{:?}", filled.rpu_data_mapping), format!("{:?}", whole.rpu_data_mapping));
        let (now, before) = (filled.vdr_dm_data.unwrap(), whole.vdr_dm_data.unwrap());
        assert!(!now.compressed);
        assert_eq!((now.scene_refresh_flag, now.source_max_pq, now.signal_bit_depth), (1, before.source_max_pq, before.signal_bit_depth));
        for level in [254, 6, 10] {
            let blocks = |d: &VdrDmData| format!("{:?}", d.level_blocks_iter(level).collect::<Vec<_>>());
            assert_eq!(blocks(&now), blocks(&before), "level {level}");
        }
    }

    #[test]
    fn hevc_metadata_goes_around_the_picture_and_replaces_older() {
        let (sps, idr, slice, el) = (&[0x42u8, 0x01, 0xBB][..], &[0x26u8, 0x01, 0x80, 0x11][..], &[0x26u8, 0x01, 0x00, 0x22][..], &[0x7Eu8, 0x01, 0xDE, 0xAD][..]);
        let frame = hevc_frame(&[sps, idr, slice, el]);
        let one = numbered(400).put_in_hevc(&frame, 4).unwrap();
        let types = |f: &[u8]| hevc_nalus(f, 4).unwrap().iter().filter_map(|n| hevc_nal_type(n)).collect::<Vec<_>>();
        assert_eq!(types(&one), [33, 39, 19, 19, 62], "the enhancement layer goes");
        assert_eq!(numbers(&from_hevc(&one, 4, &mut DoviSoFar::default()).unwrap()), (Some(400), Some(400)));

        let two = numbered(500).put_in_hevc(&one, 4).unwrap();
        assert_eq!(types(&two), types(&one));
        assert_eq!(numbers(&from_hevc(&two, 4, &mut DoviSoFar::default()).unwrap()), (Some(500), Some(500)));

        // Only what there is something new for makes way.
        let plus = FrameMetadata { dovi: None, ..numbered(600) }.put_in_hevc(&two, 4).unwrap();
        assert_eq!(numbers(&from_hevc(&plus, 4, &mut DoviSoFar::default()).unwrap()), (Some(500), Some(600)));
        assert!(hevc_nalus(&one[..one.len() - 1], 4).is_err());
    }

    #[test]
    fn av1_metadata_goes_after_the_sequence_header_and_replaces_older() {
        let obu = |kind: u8, payload: &[u8]| {
            let mut v = vec![(kind << 3) | 0x02];
            write_leb128(payload.len() as u64, &mut v);
            v.extend_from_slice(payload);
            v
        };
        let frame = [obu(AV1_OBU_SEQUENCE_HEADER, &[1, 2, 3]), obu(6, &[0xAA, 0xBB])].concat();
        let one = numbered(400).put_in_av1(&frame).unwrap();
        let types = |f: &[u8]| parse_av1_obus(f).unwrap().iter().map(|o| o.obu_type).collect::<Vec<_>>();
        assert_eq!(types(&one), [1, 5, 5, 6]);
        for o in parse_av1_obus(&one).unwrap().iter().filter(|o| o.obu_type == AV1_OBU_METADATA) {
            assert_eq!((o.payload[0], o.payload[1]), (AV1_METADATA_TYPE_ITUT_T35, ITU_T35_COUNTRY_CODE_US));
            assert_eq!(o.payload.last(), Some(&AV1_TRAILING_BITS_BYTE));
        }
        assert_eq!(numbers(&from_av1(&one, &mut DoviSoFar::default()).unwrap()), (Some(400), Some(400)));
        let two = numbered(500).put_in_av1(&one).unwrap();
        assert_eq!(types(&two), [1, 5, 5, 6]);
        assert_eq!(numbers(&from_av1(&two, &mut DoviSoFar::default()).unwrap()), (Some(500), Some(500)));
    }

    #[test]
    fn pictures_take_the_metadata_of_the_frame_shown_then() {
        let track = |times: &[f64]| DynamicHdrTrack { frames: times.iter().map(|&at| FrameMetadata { at, ..Default::default() }).collect() };
        let at = |t: &DynamicHdrTrack, n, start, rate| t.at_picture(n, &Timeline { codec: Codec::Hevc, start, cut: false, rate, repeats: 1 }).map(|f| f.at);
        // Times as Matroska rounds them.
        let film = track(&[0.0, 0.042, 0.083, 0.125, 0.167]);
        assert_eq!([0, 1, 4, 9].map(|n| at(&film, n, 0.0, 24000.0 / 1001.0)), [Some(0.0), Some(0.042), Some(0.167), Some(0.167)]);
        // Trimmed: what comes before the start is only there for decoding.
        assert_eq!(at(&film, 0, 0.083, 24.0), Some(0.083));
        let late = |cut| film.at_picture(0, &Timeline { codec: Codec::Hevc, start: 0.05, cut, rate: 24.0, repeats: 1 }).map(|f| f.at);
        assert_eq!((late(false), late(true)), (Some(0.042), Some(0.083)));
        // A frame that is missing, and a picture track that starts late.
        assert_eq!(at(&track(&[0.0, 0.08, 0.12]), 1, 0.0, 25.0), Some(0.0));
        assert_eq!(at(&track(&[0.4, 0.44]), 3, 0.0, 25.0), Some(0.4));
        assert_eq!(at(&track(&[]), 0, 0.0, 25.0), None);
    }

    #[test]
    fn ffmpeg_reads_a_little_more_than_the_part_and_joins_everything_else() {
        let read = |part| read_video_args(Path::new("in.mkv"), part).join(" ");
        assert!(read((0.0, None)).ends_with("-v error -copyts -i in.mkv -map 0:v:0 -c copy -f matroska pipe:1"));
        assert!(read((14.0, Some(19.0))).contains("-ss 4.000 -t 16.000 -copyts -i in.mkv"));

        let mp4 = join_args(Path::new("part.mp4"), Codec::Hevc, Container::Mp4, true, "24000/1001", Path::new("out.mp4")).join(" ");
        assert!(mp4.contains("-i pipe:0 -i part.mp4 -map 0:v:0 -map 1:a? -map_metadata 1"), "{mp4}");
        assert!(mp4.contains("dovi_rpu=compression=none,setts=pts=STARTPTS+round((PTS-STARTPTS)/1001)*1001:"), "{mp4}");
        assert!(mp4.contains("-tag:v:0 hvc1 -strict unofficial"), "{mp4}");
        assert!(!mp4.contains("-shortest"), "sound that ends early would cut the picture: {mp4}");
        let mkv = join_args(Path::new("part.mkv"), Codec::Av1, Container::Mkv, false, "25/1", Path::new("out.mkv")).join(" ");
        assert!(mkv.contains("-map 1:s? -map 1:t?") && !mkv.contains("-bsf") && !mkv.contains("-strict"), "{mkv}");
    }

    #[test]
    fn ictcp_round_trip_flat_patch_chroma_and_4000_nit_ramp_have_zero_overshoot() {
        // 1. Exact analytical matrix + PQ/HLG round-trip accuracy (< 0.5 JND, where 1 JND ~= 1/720 ~= 0.0014 in I).
        let samples = [
            [0.0, 0.0, 0.0],
            [0.25, 0.50, 0.75],
            [0.58, 0.58, 0.58], // ~203 nits
            [0.90, 0.72, 0.40], // ~4000-nit highlight
            [1.0, 1.0, 1.0],
        ];
        for transfer in [HdrTransfer::Pq, HdrTransfer::Hlg] {
            for rgb in samples {
                let ictcp = rgb2020_signal_to_ictcp(rgb, transfer);
                let back = ictcp_to_rgb2020_signal(ictcp, transfer);
                for c in 0..3 {
                    assert!((rgb[c] - back[c]).abs() < 1e-6, "{transfer:?} rgb={rgb:?} back={back:?}");
                }
            }
        }

        // 2. Flat HDR patch through high-pass SR injection: 0.00 chroma drift, < 0.5 JND intensity error.
        let (w, h) = (32u32, 32u32);
        let n = (w * h) as usize;
        let flat_rgb = [pq_inv_eotf(0.15), pq_inv_eotf(0.08), pq_inv_eotf(0.03)]; // saturated BT.2020 orange-red
        let mut rgb16 = vec![0u16; n * 3];
        for px in rgb16.as_chunks_mut::<3>().0 {
            px[0] = (flat_rgb[0] * 65535.0).round() as u16;
            px[1] = (flat_rgb[1] * 65535.0).round() as u16;
            px[2] = (flat_rgb[2] * 65535.0).round() as u16;
        }
        let (sr_in_rgb24, base_frame) = ictcp_extract_intensity_rgb24_from_rgb16(&rgb16, w, h, HdrTransfer::Pq).unwrap();
        // Simulate an 8-bit SR model that shifts overall brightness by +12 levels on a flat patch!
        let shifted_sr: Vec<u8> = sr_in_rgb24.iter().map(|&v| v.saturating_add(12)).collect();
        let out_rgb16 = ictcp_reconstruct_rgb16(&base_frame, &shifted_sr, base_frame.max_intensity()).unwrap();
        let out_frame = ictcp_from_rgb16(&out_rgb16, w, h, HdrTransfer::Pq).unwrap();

        let max_ct_drift = base_frame.ct.iter().zip(&out_frame.ct).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        let max_cp_drift = base_frame.cp.iter().zip(&out_frame.cp).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        let max_i_err = base_frame.i.iter().zip(&out_frame.i).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(max_ct_drift < 1e-4, "flat patch Ct drift={max_ct_drift}");
        assert!(max_cp_drift < 1e-4, "flat patch Cp drift={max_cp_drift}");
        assert!(max_i_err < 0.0005, "flat patch I error={max_i_err} (must be < 0.5 JND)");

        // 3. 4,000-nit synthetic ramp with strong SR overshoot edge: output MUST NOT exceed 4,000 nits!
        let peak_4000_pq = pq_inv_eotf(4000.0 / 10_000.0);
        let (rw, rh) = (64usize, 16usize);
        let mut ramp_rgb16 = vec![0u16; rw * rh * 3];
        for y in 0..rh {
            for x in 0..rw {
                let t = x as f64 / (rw - 1) as f64;
                let sig = t * peak_4000_pq;
                let v = (sig * 65535.0).round() as u16;
                let idx = (y * rw + x) * 3;
                ramp_rgb16[idx] = v;
                ramp_rgb16[idx + 1] = v;
                ramp_rgb16[idx + 2] = v;
            }
        }
        let base_ramp = ictcp_from_rgb16(&ramp_rgb16, rw as u32, rh as u32, HdrTransfer::Pq).unwrap();
        let src_max_i = base_ramp.max_intensity();
        // Inject an aggressive artificial SR spike (1.0 = 10,000 nits) at the bright end of the ramp.
        let mut sr_i = base_ramp.i.clone();
        for y in 0..rh {
            sr_i[y * rw + (rw - 1)] = 1.0;
            sr_i[y * rw + (rw - 2)] = 1.0;
        }
        let injected = ictcp_inject_high_pass(&base_ramp.i, &sr_i, rw, rh, src_max_i);
        let peak_out_i = injected.iter().copied().fold(0.0f32, f32::max);
        assert!(peak_out_i <= src_max_i + 1e-6, "4000-nit ramp overshot: out={peak_out_i} > max={src_max_i}");
        let peak_out_nits = pq_eotf(f64::from(peak_out_i)) * 10_000.0;
        assert!(peak_out_nits <= 4000.5, "peak luminance exceeded 4000 nits: {peak_out_nits}");

        // 4. P010 round-trip sanity check.
        let p010 = ictcp_to_p010(&base_ramp);
        let (p010_rgb24, p010_frame) = ictcp_extract_intensity_rgb24(&p010, rw as u32, rh as u32, HdrTransfer::Pq).unwrap();
        let p010_out = ictcp_reconstruct_p010(&p010_frame, &p010_rgb24, p010_frame.max_intensity()).unwrap();
        assert_eq!(p010_out.len(), p010_frame_bytes(rw as u32, rh as u32));
        let p010_back = ictcp_from_p010(&p010_out, rw as u32, rh as u32, HdrTransfer::Pq).unwrap();
        assert!(p010_back.max_intensity() <= p010_frame.max_intensity() + 0.002);
    }

    #[test]
    fn hdr_ictcp_y_plane_roundtrip_upscales_preserves_chroma_and_clamps_peak() {
        for transfer in [HdrTransfer::Pq, HdrTransfer::Hlg] {
            let (sw, sh) = (16u32, 16u32);
            let (dw, dh) = (32u32, 32u32);
            let mut src_i = vec![0.0f32; (sw * sh) as usize];
            let mut src_ct = vec![0.0f32; (sw * sh) as usize];
            let mut src_cp = vec![0.0f32; (sw * sh) as usize];
            for y in 0..sh as usize {
                for x in 0..sw as usize {
                    let idx = y * sw as usize + x;
                    // Smooth gradient capped at ~1000 nits (PQ I ≈ 0.75) with saturated BT.2020 chroma.
                    src_i[idx] = 0.20 + 0.55 * (x as f32 / (sw - 1) as f32);
                    src_ct[idx] = 0.06;
                    src_cp[idx] = -0.05;
                }
            }
            let src_frame = IctcpFrame { width: sw, height: sh, transfer, i: src_i, ct: src_ct, cp: src_cp };
            let src_p010 = ictcp_to_p010(&src_frame);

            // Simulate the live HDR AI pipeline:
            // 1. Extract [I, I, I] rgb24 + base ICtCp frame from 10-bit p010le.
            let (i_rgb24, base) = ictcp_extract_intensity_rgb24(&src_p010, sw, sh, transfer).unwrap();
            assert_eq!(i_rgb24.len(), (sw * sh * 3) as usize);

            // 2. Simulate ONNX 2x SR emitting BT.709 limited-range Y plane (`16 + 219 * I_sr`),
            //    with an artificial +100% spike on one pixel to test peak clamping.
            let up_base = ictcp_upscale(&base, dw, dh);
            let mut sr_y: Vec<u8> = up_base.i.iter().map(|&iv| (16.0 + 219.0 * iv.clamp(0.0, 1.0)).round() as u8).collect();
            sr_y[16 * dw as usize + 31] = 235; // 10,000-nit artificial SR overshoot spike

            // 3. Reconstruct 10-bit p010le at (dw, dh).
            let out_p010 = ictcp_reconstruct_p010_from_y_plane(&base, &sr_y, dw, dh).unwrap();
            assert_eq!(out_p010.len(), p010_frame_bytes(dw, dh));

            let out_frame = ictcp_from_p010(&out_p010, dw, dh, transfer).unwrap();
            assert!(
                out_frame.max_intensity() <= base.max_intensity() + 0.003,
                "{transfer:?}: peak overshot: out={} > src={}",
                out_frame.max_intensity(),
                base.max_intensity()
            );
            let max_ct_err = up_base.ct.iter().zip(&out_frame.ct).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
            let max_cp_err = up_base.cp.iter().zip(&out_frame.cp).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
            assert!(max_ct_err < 0.015 && max_cp_err < 0.015, "{transfer:?}: chroma drifted ct={max_ct_err} cp={max_cp_err}");
        }
    }
}
