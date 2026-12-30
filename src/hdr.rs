//! Dynamic HDR metadata multiplexer (`Dolby Vision` & `HDR10+`) and frequency-decoupled
//! BT.2100 `ICtCp` intensity AI super-resolution.
//!
//! All bitstream parsing, interleaving, and perceptual color math run in 100% safe Rust
//! (`#![forbid(unsafe_code)]`) using `dolby_vision` and `hdr10plus`.

use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, Result, bail, ensure};
use dolby_vision::rpu::ConversionMode;
use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::utils::{add_start_code_emulation_prevention_3_byte, clear_start_code_emulation_prevention_3_byte};
use hdr10plus::metadata::{Hdr10PlusMetadata, Hdr10PlusMetadataEncOpts};

use crate::media::{Dynamic, Media};
use crate::options::{Codec, Container};
use crate::tools::Tools;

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
// Dynamic HDR metadata track, conversion, and smooth duplication

/// Extracted per-frame dynamic HDR metadata for one video stream.
#[derive(Debug, Clone, Default)]
pub struct DynamicHdrTrack {
    pub dovi_rpus: Vec<DoviRpu>,
    pub hdr10plus: Vec<Hdr10PlusMetadata>,
    pub source_dv_profile: Option<u8>,
}

impl DynamicHdrTrack {
    pub fn is_empty(&self) -> bool {
        self.dovi_rpus.is_empty() && self.hdr10plus.is_empty()
    }

    /// Duplicates every frame's metadata (`M_t -> M_t, M_t`) to stay locked to a 2× smoothed
    /// frame-rate output.
    pub fn duplicate_for_smooth(&self) -> Self {
        Self {
            dovi_rpus: duplicate_for_smooth(&self.dovi_rpus),
            hdr10plus: duplicate_for_smooth(&self.hdr10plus),
            source_dv_profile: self.source_dv_profile,
        }
    }
}

/// Summary of dynamic HDR metadata used when building FFmpeg mux arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DynamicHdrSpec {
    pub transfer: HdrTransfer,
    pub has_dovi: bool,
    pub has_hdr10plus: bool,
    pub dv_profile: Option<u8>,
}

impl DynamicHdrSpec {
    pub fn from_media(media: &Media) -> Option<Self> {
        let transfer = HdrTransfer::from_dynamic(media.dynamic())?;
        Some(Self {
            transfer,
            has_dovi: media.dv_profile().is_some(),
            has_hdr10plus: media.has_hdr10plus(),
            dv_profile: media.dv_profile(),
        })
    }
}

/// Duplicates per-frame dynamic metadata (`M_t -> M_t, M_t`) for 2× motion-smoothed outputs.
pub fn duplicate_for_smooth<T: Clone>(frames: &[T]) -> Vec<T> {
    let mut out = Vec::with_capacity(frames.len().saturating_mul(2));
    for item in frames {
        out.push(item.clone());
        out.push(item.clone());
    }
    out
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

/// Converts every Profile 5 or Profile 7 RPU in `rpus` to Profile 8.1 in place.
pub fn convert_rpus_for_output(rpus: &mut [DoviRpu]) -> Result<()> {
    for rpu in rpus {
        if matches!(rpu.dovi_profile, 5 | 7) {
            convert_rpu_to_profile81(rpu)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// HEVC Annex-B elementary bitstream parser & interleaver

const HEVC_NAL_VPS: u8 = 32;
const HEVC_NAL_SPS: u8 = 33;
const HEVC_NAL_PPS: u8 = 34;
const HEVC_NAL_AUD: u8 = 35;
const HEVC_NAL_PREFIX_SEI: u8 = 39;
const HEVC_NAL_UNSPEC62: u8 = 62;
const HEVC_NAL_UNSPEC63: u8 = 63;

fn split_annexb_nalus(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= stream.len() {
        if stream[i] == 0 && stream[i + 1] == 0 {
            if stream[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
            if i + 4 <= stream.len() && stream[i + 2] == 0 && stream[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let mut nalus = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let payload_start = starts[idx].1;
        let payload_end = starts.get(idx + 1).map_or(stream.len(), |s| s.0);
        if payload_start < payload_end {
            nalus.push(&stream[payload_start..payload_end]);
        }
    }
    nalus
}

#[inline]
fn hevc_nal_type(nalu: &[u8]) -> Option<u8> {
    nalu.first().map(|b| (b >> 1) & 0x3F)
}

#[inline]
fn is_hevc_vcl(nal_type: u8) -> bool {
    nal_type <= 31
}

#[inline]
fn is_hevc_first_slice(nalu: &[u8]) -> bool {
    nalu.get(2).is_some_and(|b| (b & 0x80) != 0)
}

#[inline]
fn is_hevc_prefix_non_vcl(nal_type: u8) -> bool {
    matches!(nal_type, HEVC_NAL_VPS | HEVC_NAL_SPS | HEVC_NAL_PPS | HEVC_NAL_AUD | HEVC_NAL_PREFIX_SEI)
}

/// Checks if an HEVC `NAL_PREFIX_SEI` NALU carries an HDR10+ SMPTE 2094-40 T.35 payload, and
/// returns the parsed metadata if so.
fn parse_hevc_hdr10plus_sei(nalu: &[u8]) -> Option<Hdr10PlusMetadata> {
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
            return Some(meta);
        }
        pos = end;
    }
    None
}

/// Encodes one `Hdr10PlusMetadata` frame into an HEVC `NAL_PREFIX_SEI` (excluding start code).
pub fn build_hevc_hdr10plus_prefix_sei(meta: &Hdr10PlusMetadata) -> Result<Vec<u8>> {
    let payload = meta
        .encode_with_opts(&Hdr10PlusMetadataEncOpts { validate: false, with_country_code: true })
        .context("encoding HDR10+ T.35 payload")?;
    let mut rbsp = Vec::with_capacity(payload.len() + 8);
    // payloadType = 4 (user_data_registered_itu_t_t35)
    rbsp.push(4);
    let mut rem = payload.len();
    while rem >= 255 {
        rbsp.push(0xFF);
        rem -= 255;
    }
    rbsp.push(rem as u8);
    rbsp.extend_from_slice(&payload);
    rbsp.push(0x80); // rbsp_trailing_bits
    add_start_code_emulation_prevention_3_byte(&mut rbsp);
    let mut nalu = Vec::with_capacity(2 + rbsp.len());
    nalu.push((HEVC_NAL_PREFIX_SEI << 1) & 0x7E); // 0x4E
    nalu.push(0x01); // nuh_temporal_id_plus1 = 1
    nalu.extend_from_slice(&rbsp);
    Ok(nalu)
}

/// Extracts Dolby Vision (`NAL_UNSPEC62`) and HDR10+ (`NAL_PREFIX_SEI` T.35) dynamic metadata
/// from a raw HEVC Annex-B elementary bitstream.
pub fn parse_hevc_dynamic_metadata(bitstream: &[u8]) -> DynamicHdrTrack {
    let mut track = DynamicHdrTrack::default();
    for nalu in split_annexb_nalus(bitstream) {
        match hevc_nal_type(nalu) {
            Some(HEVC_NAL_UNSPEC62) => {
                if let Ok(rpu) = DoviRpu::parse_unspec62_nalu(nalu) {
                    if track.source_dv_profile.is_none() {
                        track.source_dv_profile = Some(rpu.dovi_profile);
                    }
                    track.dovi_rpus.push(rpu);
                }
            }
            Some(HEVC_NAL_PREFIX_SEI) => {
                if let Some(meta) = parse_hevc_hdr10plus_sei(nalu) {
                    track.hdr10plus.push(meta);
                }
            }
            _ => {}
        }
    }
    track
}

/// Interleaves per-frame HDR10+ (`NAL_PREFIX_SEI` T.35 `0xB5`/`0x003C`) and Dolby Vision
/// (`NAL_UNSPEC62`) metadata into an HEVC Annex-B elementary bitstream:
/// - Drops any Profile 7 enhancement layer (`NAL_UNSPEC63`).
/// - Inserts HDR10+ `NAL_PREFIX_SEI` immediately **before** the first VCL slice NALU of frame `t`.
/// - Appends Dolby Vision `NAL_UNSPEC62` immediately **after** the access unit's VCL slices.
pub fn interleave_hevc_annexb(bitstream: &[u8], dovi_rpus: &[DoviRpu], hdr10plus: &[Hdr10PlusMetadata]) -> Result<Vec<u8>> {
    let nalus = split_annexb_nalus(bitstream);
    if nalus.is_empty() {
        return Ok(Vec::new());
    }

    // Partition NALUs into Access Units.
    let mut aus: Vec<Vec<&[u8]>> = Vec::new();
    let mut current: Vec<&[u8]> = Vec::new();
    let mut seen_vcl = false;
    for nalu in nalus {
        let Some(nt) = hevc_nal_type(nalu) else { continue };
        // Always drop MEL/FEL enhancement-layer NALUs (UNSPEC63).
        if nt == HEVC_NAL_UNSPEC63 {
            continue;
        }
        // Strip old dynamic metadata being replaced.
        if nt == HEVC_NAL_UNSPEC62 && !dovi_rpus.is_empty() {
            continue;
        }
        if nt == HEVC_NAL_PREFIX_SEI && !hdr10plus.is_empty() && parse_hevc_hdr10plus_sei(nalu).is_some() {
            continue;
        }

        let starts_new_au = !current.is_empty()
            && (nt == HEVC_NAL_AUD || (seen_vcl && (is_hevc_prefix_non_vcl(nt) || (is_hevc_vcl(nt) && is_hevc_first_slice(nalu)))));

        if starts_new_au {
            aus.push(std::mem::take(&mut current));
            seen_vcl = false;
        }
        if is_hevc_vcl(nt) {
            seen_vcl = true;
        }
        current.push(nalu);
    }
    if !current.is_empty() {
        aus.push(current);
    }

    let mut out = Vec::with_capacity(bitstream.len() + dovi_rpus.len() * 256 + hdr10plus.len() * 96);
    let push_nalu = |buf: &mut Vec<u8>, nalu: &[u8]| {
        buf.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        buf.extend_from_slice(nalu);
    };

    let mut frame_idx = 0usize;
    for au in aus {
        let first_vcl = au.iter().position(|n| hevc_nal_type(n).is_some_and(is_hevc_vcl));
        let last_vcl = au.iter().rposition(|n| hevc_nal_type(n).is_some_and(is_hevc_vcl));
        let (Some(first_vcl), Some(last_vcl)) = (first_vcl, last_vcl) else {
            for nalu in au {
                push_nalu(&mut out, nalu);
            }
            continue;
        };

        for nalu in &au[..first_vcl] {
            push_nalu(&mut out, nalu);
        }
        if let Some(meta) = hdr10plus.get(frame_idx) {
            let sei = build_hevc_hdr10plus_prefix_sei(meta)?;
            push_nalu(&mut out, &sei);
        }
        for nalu in &au[first_vcl..=last_vcl] {
            push_nalu(&mut out, nalu);
        }
        if let Some(rpu) = dovi_rpus.get(frame_idx) {
            let rpu_nalu = rpu.write_hevc_unspec62_nalu().context("serializing HEVC DV UNSPEC62 NALU")?;
            push_nalu(&mut out, &rpu_nalu);
        }
        for nalu in &au[last_vcl + 1..] {
            push_nalu(&mut out, nalu);
        }
        frame_idx += 1;
    }

    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// AV1 OBU elementary bitstream parser & interleaver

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

/// Builds a complete AV1 `OBU_METADATA` (`metadata_type = 4`) carrying a Dolby Vision RPU via
/// `write_av1_rpu_metadata_obu_t35_complete()` plus the mandatory `0x80` trailing-bits byte.
pub fn build_av1_dovi_metadata_obu(rpu: &DoviRpu) -> Result<Vec<u8>> {
    let t35 = rpu
        .write_av1_rpu_metadata_obu_t35_complete()
        .context("serializing AV1 Dolby Vision T.35 payload")?;
    Ok(wrap_av1_t35_metadata_obu(&t35))
}

/// Builds a complete AV1 `OBU_METADATA` (`metadata_type = 4`, `0xB5`, `0x003C`) carrying HDR10+
/// metadata plus the mandatory `0x80` trailing-bits byte.
pub fn build_av1_hdr10plus_metadata_obu(meta: &Hdr10PlusMetadata) -> Result<Vec<u8>> {
    let t35 = meta
        .encode_with_opts(&Hdr10PlusMetadataEncOpts { validate: false, with_country_code: true })
        .context("serializing AV1 HDR10+ T.35 payload")?;
    Ok(wrap_av1_t35_metadata_obu(&t35))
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

/// Extracts Dolby Vision and HDR10+ T.35 `OBU_METADATA` payloads from a raw AV1 OBU stream.
pub fn parse_av1_dynamic_metadata(bitstream: &[u8]) -> Result<DynamicHdrTrack> {
    let obus = parse_av1_obus(bitstream)?;
    let mut track = DynamicHdrTrack::default();
    for obu in obus {
        if obu.obu_type != AV1_OBU_METADATA {
            continue;
        }
        match classify_av1_metadata_obu(obu.payload) {
            Av1T35Kind::Dovi(rpu) => {
                if track.source_dv_profile.is_none() {
                    track.source_dv_profile = Some(rpu.dovi_profile);
                }
                track.dovi_rpus.push(*rpu);
            }
            Av1T35Kind::Hdr10Plus(meta) => track.hdr10plus.push(*meta),
            Av1T35Kind::Other => {}
        }
    }
    Ok(track)
}

/// Interleaves per-frame Dolby Vision and HDR10+ `OBU_METADATA` OBUs into a raw AV1 OBU stream:
/// - Parses temporal units delimited by `OBU_TEMPORAL_DELIMITER`.
/// - Places all dynamic `OBU_METADATA` OBUs strictly **after** `OBU_SEQUENCE_HEADER` (and after
///   `OBU_TEMPORAL_DELIMITER`), before frame/tile OBUs.
/// - Appends the mandatory AV1 trailing-bits byte `0x80` immediately after every T.35 payload.
pub fn interleave_av1_obu(bitstream: &[u8], dovi_rpus: &[DoviRpu], hdr10plus: &[Hdr10PlusMetadata]) -> Result<Vec<u8>> {
    let obus = parse_av1_obus(bitstream)?;
    if obus.is_empty() {
        return Ok(Vec::new());
    }

    // Group into Temporal Units delimited by OBU_TEMPORAL_DELIMITER.
    let mut tus: Vec<Vec<Av1Obu<'_>>> = Vec::new();
    let mut current: Vec<Av1Obu<'_>> = Vec::new();
    for obu in obus {
        if obu.obu_type == AV1_OBU_TEMPORAL_DELIMITER && !current.is_empty() {
            tus.push(std::mem::take(&mut current));
        }
        current.push(obu);
    }
    if !current.is_empty() {
        tus.push(current);
    }

    let mut out = Vec::with_capacity(bitstream.len() + dovi_rpus.len() * 256 + hdr10plus.len() * 96);
    for (t, tu) in tus.into_iter().enumerate() {
        // Filter out old dynamic T.35 metadata OBUs we are replacing.
        let kept: Vec<Av1Obu<'_>> = tu
            .into_iter()
            .filter(|obu| {
                if obu.obu_type != AV1_OBU_METADATA {
                    return true;
                }
                match classify_av1_metadata_obu(obu.payload) {
                    Av1T35Kind::Dovi(_) => dovi_rpus.is_empty(),
                    Av1T35Kind::Hdr10Plus(_) => hdr10plus.is_empty(),
                    Av1T35Kind::Other => true,
                }
            })
            .collect();

        // Emit TD and Sequence Header(s) first so all dynamic metadata OBUs appear strictly AFTER
        // OBU_SEQUENCE_HEADER.
        let mut rest = Vec::with_capacity(kept.len());
        for obu in kept {
            if matches!(obu.obu_type, AV1_OBU_TEMPORAL_DELIMITER | AV1_OBU_SEQUENCE_HEADER) {
                out.extend_from_slice(obu.raw);
            } else {
                rest.push(obu);
            }
        }
        if let Some(meta) = hdr10plus.get(t) {
            out.extend_from_slice(&build_av1_hdr10plus_metadata_obu(meta)?);
        }
        if let Some(rpu) = dovi_rpus.get(t) {
            out.extend_from_slice(&build_av1_dovi_metadata_obu(rpu)?);
        }
        for obu in rest {
            out.extend_from_slice(obu.raw);
        }
    }

    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// FFmpeg extraction & muxing argument builders

/// Extracts dynamic HDR metadata (Dolby Vision RPUs and/or HDR10+ SMPTE 2094-40) from `input`
/// by demuxing the elementary bitstream with FFmpeg and parsing it in safe Rust.
pub fn extract_dynamic_metadata(
    tools: &Tools,
    input: &Path,
    media: &Media,
    trim_start: Option<f64>,
    trim_end: Option<f64>,
) -> Result<DynamicHdrTrack> {
    if !media.has_dynamic_hdr() {
        return Ok(DynamicHdrTrack::default());
    }
    let codec = media.video.codec.as_str();
    let (bsf, fmt) = match codec {
        "hevc" => (Some("hevc_mp4toannexb"), "hevc"),
        "av1" => (None, "obu"),
        other => bail!("dynamic HDR bitstream extraction supports HEVC and AV1 (got {other})"),
    };

    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-v", "error"].map(String::from).into();
    if let Some(start) = trim_start.filter(|&s| s > 0.0) {
        args.extend(["-ss".into(), format!("{start:.3}")]);
    }
    if let Some(end) = trim_end {
        args.extend(["-to".into(), format!("{end:.3}")]);
    }
    args.extend(["-i".into(), input.display().to_string(), "-map".into(), "0:v:0".into(), "-c:v".into(), "copy".into()]);
    if let Some(bsf) = bsf {
        args.extend(["-bsf:v".into(), bsf.into()]);
    }
    args.extend(["-f".into(), fmt.into(), "pipe:1".into()]);

    let out = tools
        .ffmpeg()
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("running FFmpeg to extract dynamic HDR bitstream")?;
    if !out.status.success() {
        bail!("FFmpeg dynamic HDR extraction failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    match codec {
        "hevc" => Ok(parse_hevc_dynamic_metadata(&out.stdout)),
        "av1" => parse_av1_dynamic_metadata(&out.stdout),
        _ => Ok(DynamicHdrTrack::default()),
    }
}

/// Builds FFmpeg arguments to mux an interleaved HEVC or AV1 elementary bitstream (carrying
/// Dolby Vision and/or HDR10+ dynamic metadata) with the source's audio/subtitles:
/// - `-c:v copy` with BT.2020 PQ/HLG color tags.
/// - `-bsf:v dovi_rpu=compression=none` when Dolby Vision metadata is present.
/// - `-strict unofficial` when muxing into `Container::Mp4` (required for `dvcC`/`dvvC`/`av1C`).
pub fn mux_dynamic_hdr_args(
    bitstream: &Path,
    source: &Path,
    codec: Codec,
    container: Container,
    dynamic: &DynamicHdrSpec,
    trim: (Option<f64>, Option<f64>),
    output: &Path,
) -> Vec<String> {
    let (trim_start, trim_end) = trim;
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-y", "-loglevel", "error"].map(String::from).into();
    a.extend(["-i".into(), bitstream.display().to_string()]);
    if let Some(start) = trim_start.filter(|&s| s > 0.0) {
        a.extend(["-ss".into(), format!("{start:.3}")]);
    }
    if let Some(end) = trim_end {
        a.extend(["-to".into(), format!("{end:.3}")]);
    }
    a.extend(["-i".into(), source.display().to_string()]);
    a.extend(["-map".into(), "0:v:0".into(), "-map".into(), "1:a?".into()]);
    if container == Container::Mkv {
        a.extend(["-map".into(), "1:s?".into(), "-c:s".into(), "copy".into()]);
    }
    a.extend(["-c:v".into(), "copy".into(), "-c:a".into(), "copy".into()]);
    if dynamic.has_dovi {
        a.extend(["-bsf:v".into(), "dovi_rpu=compression=none".into()]);
    }
    let trc = match dynamic.transfer {
        HdrTransfer::Pq => "smpte2084",
        HdrTransfer::Hlg => "arib-std-b67",
    };
    a.extend(
        [
            "-color_primaries",
            "bt2020",
            "-color_trc",
            trc,
            "-colorspace",
            "bt2020nc",
            "-color_range",
            "tv",
        ]
        .map(String::from),
    );
    if container == Container::Mp4 {
        if codec == Codec::Hevc {
            a.extend(["-tag:v".into(), "hvc1".into()]);
        }
        a.extend(["-strict".into(), "unofficial".into(), "-movflags".into(), "+faststart".into()]);
    }
    a.push("-shortest".into());
    a.push(output.display().to_string());
    a
}

/// Builds FFmpeg arguments to extract the raw elementary video bitstream (`hevc` Annex-B or `obu`
/// AV1) from an encoded container file to `pipe:1` (never feeding container bytes to parsers).
pub fn extract_elementary_args(encoded_container: &Path, codec: Codec) -> Result<Vec<String>> {
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-v", "error"].map(String::from).into();
    a.extend(["-i".into(), encoded_container.display().to_string(), "-map".into(), "0:v:0".into(), "-c:v".into(), "copy".into()]);
    match codec {
        Codec::Hevc => a.extend(["-bsf:v".into(), "hevc_mp4toannexb".into(), "-f".into(), "hevc".into(), "pipe:1".into()]),
        Codec::Av1 => a.extend(["-f".into(), "obu".into(), "pipe:1".into()]),
        other => bail!("dynamic HDR elementary bitstream extraction requires HEVC or AV1 (got {other:?})"),
    }
    Ok(a)
}

/// Like [`mux_dynamic_hdr_args`], explicitly declaring the raw elementary stream format (`hevc` or
/// `obu`) and output frame rate (`-r`) before `-i bitstream` so raw elementary streams keep exact
/// output timing when remuxed.
#[allow(clippy::too_many_arguments)]
pub fn mux_dynamic_hdr_args_with_rate(
    bitstream: &Path,
    source: &Path,
    codec: Codec,
    container: Container,
    dynamic: &DynamicHdrSpec,
    trim: (Option<f64>, Option<f64>),
    frame_rate: &str,
    output: &Path,
) -> Vec<String> {
    let mut a = mux_dynamic_hdr_args(bitstream, source, codec, container, dynamic, trim, output);
    let raw_fmt = match codec {
        Codec::Av1 => Some("obu"),
        Codec::Hevc => Some("hevc"),
        _ => None,
    };
    if let Some(pos) = a.iter().position(|x| x == "-i") {
        let mut prefix = Vec::with_capacity(4);
        if !frame_rate.is_empty() {
            prefix.extend(["-r".into(), frame_rate.to_string()]);
        }
        if let Some(fmt) = raw_fmt {
            prefix.extend(["-f".into(), fmt.to_string()]);
        }
        a.splice(pos..pos, prefix);
    }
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
mod tests {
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

    #[test]
    fn dv_profile7_and_profile5_convert_to_8_1_and_duplicate_for_smooth() {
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

        let track = DynamicHdrTrack {
            dovi_rpus: vec![p7, p5],
            hdr10plus: vec![sample_hdr10plus()],
            source_dv_profile: Some(7),
        };
        let doubled = track.duplicate_for_smooth();
        assert_eq!(doubled.dovi_rpus.len(), 4);
        assert_eq!(doubled.hdr10plus.len(), 2);
        assert_eq!(duplicate_for_smooth(&[10u32, 20, 30]), vec![10, 10, 20, 20, 30, 30]);
    }

    #[test]
    fn hevc_annexb_interleaving_places_hdr10plus_before_vcl_dovi_after_and_drops_unspec63() {
        let rpu0 = sample_rpu(GenerateProfile::Profile81);
        let rpu1 = sample_rpu(GenerateProfile::Profile81);
        let h0 = sample_hdr10plus();
        let h1 = sample_hdr10plus();

        // Synthetic 2-AU HEVC Annex-B bitstream:
        // AU0: VPS(32), SPS(33), PPS(34), IDR_W_RADL(19, first_slice=1), UNSPEC63(63, EL to drop)
        // AU1: TRAIL_R(1, first_slice=1)
        let mut hevc = Vec::new();
        for nalu in [
            &[0x40u8, 0x01, 0xAA][..], // VPS (32)
            &[0x42, 0x01, 0xBB],       // SPS (33)
            &[0x44, 0x01, 0xCC],       // PPS (34)
            &[0x26, 0x01, 0x80, 0x11], // IDR (19), first_slice_segment_in_pic_flag=1
            &[0x7E, 0x01, 0xDE, 0xAD], // UNSPEC63 (63) enhancement layer
            &[0x02, 0x01, 0x80, 0x22], // TRAIL_R (1), first_slice_segment_in_pic_flag=1
        ] {
            hevc.extend_from_slice(&[0, 0, 0, 1]);
            hevc.extend_from_slice(nalu);
        }

        let muxed = interleave_hevc_annexb(&hevc, &[rpu0, rpu1], &[h0, h1]).unwrap();
        let nalus = split_annexb_nalus(&muxed);
        let types: Vec<u8> = nalus.iter().filter_map(|n| hevc_nal_type(n)).collect();

        // UNSPEC63 must be dropped; HDR10+ PREFIX_SEI (39) before VCL, DV UNSPEC62 (62) after VCL.
        assert!(!types.contains(&HEVC_NAL_UNSPEC63), "EL UNSPEC63 must be stripped: {types:?}");
        assert_eq!(types, vec![32, 33, 34, 39, 19, 62, 39, 1, 62]);

        // Round-trip parse back both DV RPUs and HDR10+ metadata.
        let parsed = parse_hevc_dynamic_metadata(&muxed);
        assert_eq!(parsed.dovi_rpus.len(), 2);
        assert_eq!(parsed.hdr10plus.len(), 2);
        assert_eq!(parsed.dovi_rpus[0].dovi_profile, 8);
        assert_eq!(parsed.hdr10plus[0].maxscl, [40_000, 40_000, 40_000]);
    }

    #[test]
    fn av1_obu_interleaving_places_metadata_strictly_after_sequence_header_with_0x80_trailer() {
        let rpu0 = sample_rpu(GenerateProfile::Profile81);
        let rpu1 = sample_rpu(GenerateProfile::Profile81);
        let h0 = sample_hdr10plus();
        let h1 = sample_hdr10plus();

        // Synthetic 2-TU AV1 OBU stream:
        // TU0: OBU_TEMPORAL_DELIMITER(2), OBU_SEQUENCE_HEADER(1), OBU_FRAME(6)
        // TU1: OBU_TEMPORAL_DELIMITER(2), OBU_FRAME(6)
        let make_obu = |obu_type: u8, payload: &[u8]| -> Vec<u8> {
            let mut v = vec![(obu_type << 3) | 0x02];
            write_leb128(payload.len() as u64, &mut v);
            v.extend_from_slice(payload);
            v
        };
        let mut av1 = Vec::new();
        av1.extend_from_slice(&make_obu(AV1_OBU_TEMPORAL_DELIMITER, &[]));
        av1.extend_from_slice(&make_obu(AV1_OBU_SEQUENCE_HEADER, &[0x01, 0x02, 0x03]));
        av1.extend_from_slice(&make_obu(6, &[0xAA, 0xBB]));
        av1.extend_from_slice(&make_obu(AV1_OBU_TEMPORAL_DELIMITER, &[]));
        av1.extend_from_slice(&make_obu(6, &[0xCC, 0xDD]));

        let muxed = interleave_av1_obu(&av1, &[rpu0, rpu1], &[h0, h1]).unwrap();
        let obus = parse_av1_obus(&muxed).unwrap();
        let types: Vec<u8> = obus.iter().map(|o| o.obu_type).collect();

        // TU0: TD(2), SEQ_HDR(1), META(5 HDR10+), META(5 DV), FRAME(6)
        // TU1: TD(2), META(5 HDR10+), META(5 DV), FRAME(6)
        assert_eq!(types, vec![2, 1, 5, 5, 6, 2, 5, 5, 6]);
        let seq_idx = types.iter().position(|&t| t == AV1_OBU_SEQUENCE_HEADER).unwrap();
        let first_meta = types.iter().position(|&t| t == AV1_OBU_METADATA).unwrap();
        assert!(first_meta > seq_idx, "OBU_METADATA must come strictly after OBU_SEQUENCE_HEADER");

        // Every dynamic OBU_METADATA must start with metadata_type=4, country=0xB5, and end with 0x80.
        for obu in obus.iter().filter(|o| o.obu_type == AV1_OBU_METADATA) {
            assert_eq!(obu.payload[0], AV1_METADATA_TYPE_ITUT_T35);
            assert_eq!(obu.payload[1], ITU_T35_COUNTRY_CODE_US);
            assert_eq!(*obu.payload.last().unwrap(), AV1_TRAILING_BITS_BYTE, "missing mandatory 0x80 trailing bits");
        }

        // Round-trip parse back both DV RPUs and HDR10+ payloads.
        let parsed = parse_av1_dynamic_metadata(&muxed).unwrap();
        assert_eq!(parsed.dovi_rpus.len(), 2);
        assert_eq!(parsed.hdr10plus.len(), 2);
        assert_eq!(parsed.dovi_rpus[1].dovi_profile, 8);
        assert_eq!(parsed.hdr10plus[1].maxscl, [40_000, 40_000, 40_000]);
    }

    #[test]
    fn mux_dynamic_hdr_args_emits_copy_dovi_bsf_color_tags_and_strict_unofficial_for_mp4() {
        let spec = DynamicHdrSpec {
            transfer: HdrTransfer::Pq,
            has_dovi: true,
            has_hdr10plus: true,
            dv_profile: Some(10),
        };
        let mp4 = mux_dynamic_hdr_args(
            Path::new("stream.ivf"),
            Path::new("src.mkv"),
            Codec::Av1,
            Container::Mp4,
            &spec,
            (None, None),
            Path::new("out.mp4"),
        )
        .join(" ");
        assert!(mp4.contains("-c:v copy"), "{mp4}");
        assert!(mp4.contains("-bsf:v dovi_rpu=compression=none"), "{mp4}");
        assert!(mp4.contains("-color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc -color_range tv"), "{mp4}");
        assert!(mp4.contains("-strict unofficial"), "{mp4}");

        let mkv = mux_dynamic_hdr_args(
            Path::new("stream.hevc"),
            Path::new("src.mkv"),
            Codec::Hevc,
            Container::Mkv,
            &spec,
            (None, None),
            Path::new("out.mkv"),
        )
        .join(" ");
        assert!(!mkv.contains("-strict unofficial"), "{mkv}");
        assert!(mkv.contains("-bsf:v dovi_rpu=compression=none"), "{mkv}");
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

    #[test]
    fn extract_elementary_and_mux_with_rate_emit_valid_bitstream_formats() {
        let hevc = extract_elementary_args(Path::new("part.mkv"), Codec::Hevc).unwrap().join(" ");
        assert!(hevc.contains("-c:v copy -bsf:v hevc_mp4toannexb -f hevc pipe:1"), "{hevc}");

        let av1 = extract_elementary_args(Path::new("part.mkv"), Codec::Av1).unwrap().join(" ");
        assert!(av1.contains("-c:v copy -f obu pipe:1"), "{av1}");
        assert!(extract_elementary_args(Path::new("part.mkv"), Codec::H264).is_err());

        let spec = DynamicHdrSpec { transfer: HdrTransfer::Pq, has_dovi: true, has_hdr10plus: false, dv_profile: Some(8) };
        let mux = mux_dynamic_hdr_args_with_rate(
            Path::new("stream.obu"),
            Path::new("part.mkv"),
            Codec::Av1,
            Container::Mkv,
            &spec,
            (None, None),
            "24000/1001",
            Path::new("out.mkv"),
        )
        .join(" ");
        assert!(mux.contains("-r 24000/1001 -f obu -i stream.obu"), "{mux}");
        assert!(mux.contains("-bsf:v dovi_rpu=compression=none"), "{mux}");
    }
}
