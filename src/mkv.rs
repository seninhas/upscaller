//! Reads a Matroska stream as FFmpeg writes it to a pipe, a cluster (a few seconds at most) at a
//! time, and passes it on with changed frames. Video of any length goes through without being
//! held in memory, and every frame keeps its timestamp.

use std::io::{ErrorKind, Read, Write};

use anyhow::{Context, Result, bail, ensure};

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const CUES: u32 = 0x1C53_BB6B;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2AD7B1;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const CODEC_PRIVATE: u32 = 0x63A2;
const CLUSTER: u32 = 0x1F43_B675;
const CLUSTER_TIMESTAMP: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const VOID: u32 = 0xEC;

/// More than any cluster FFmpeg writes; a larger one means the stream isn't what it should be.
const MAX_ELEMENT: u64 = 256 << 20;

/// What a frame's reader needs to know about the stream.
#[derive(Debug, Clone, Default)]
pub struct Stream {
    pub codec_private: Vec<u8>,
    /// Seconds per timestamp unit.
    tick: f64,
}

/// Goes through a stream with one video track. `frame` gets each frame, in the order they are
/// stored, with the time it is shown at in seconds. The frame it returns takes that one's place
/// in `out`; `None` keeps it.
pub fn rewrite(
    mut from: impl Read,
    mut out: impl Write,
    mut frame: impl FnMut(&Stream, f64, &[u8]) -> Result<Option<Vec<u8>>>,
) -> Result<()> {
    let mut stream = Stream { tick: 0.001, ..Stream::default() };
    while let Some((id, size)) = read_header(&mut from)? {
        if id == SEGMENT {
            // Its parts come next. Its length changes, so it stays open.
            put_id(&mut out, id)?;
            out.write_all(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF])?;
            continue;
        }
        let size = size.context("a part of the video stream has no length")?;
        ensure!(size <= MAX_ELEMENT, "a part of the video stream is {size} bytes long");
        let mut body = vec![0; size as usize];
        from.read_exact(&mut body).context("the video stream ended early")?;
        match id {
            // They point to places that move.
            SEEK_HEAD | CUES | VOID => continue,
            INFO => {
                if let Some(ns) = child(&body, TIMESTAMP_SCALE)?.map(number).filter(|&ns| ns > 0) {
                    stream.tick = ns as f64 / 1e9;
                }
            }
            TRACKS => {
                if let Some(entry) = child(&body, TRACK_ENTRY)? {
                    stream.codec_private = child(entry, CODEC_PRIVATE)?.unwrap_or_default().to_vec();
                }
            }
            CLUSTER => body = cluster(&stream, &body, &mut frame)?,
            _ => {}
        }
        put(&mut out, id, &body)?;
    }
    out.flush()?;
    Ok(())
}

fn cluster(stream: &Stream, body: &[u8], frame: &mut impl FnMut(&Stream, f64, &[u8]) -> Result<Option<Vec<u8>>>) -> Result<Vec<u8>> {
    let start = child(body, CLUSTER_TIMESTAMP)?.map_or(0, number) as i64;
    let mut block = |raw: &[u8]| -> Result<Vec<u8>> {
        // Track number, a time relative to the cluster's, flags.
        let (_, n) = vint(raw, true).context("a damaged frame in the video stream")?;
        let head = raw.get(..n + 3).context("a damaged frame in the video stream")?;
        ensure!(head[n + 2] & 0x06 == 0, "the video stream packs several frames together");
        let at = start.saturating_add(i64::from(i16::from_be_bytes([head[n], head[n + 1]]))) as f64 * stream.tick;
        let data = &raw[n + 3..];
        let new = frame(stream, at, data)?;
        Ok([head, new.as_deref().unwrap_or(data)].concat())
    };
    let mut out = Vec::with_capacity(body.len() + body.len() / 16);
    for part in children(body) {
        let (id, inner) = part?;
        match id {
            SIMPLE_BLOCK => put(&mut out, id, &block(inner)?)?,
            BLOCK_GROUP => {
                let mut group = Vec::with_capacity(inner.len() + 1024);
                for part in children(inner) {
                    let (id, inner) = part?;
                    if id == BLOCK { put(&mut group, id, &block(inner)?)? } else { put(&mut group, id, inner)? }
                }
                put(&mut out, id, &group)?;
            }
            _ => put(&mut out, id, inner)?,
        }
    }
    Ok(out)
}

/// The next element's id and length; `None` at the end. No length: it goes on to the end.
fn read_header(from: &mut impl Read) -> Result<Option<(u32, Option<u64>)>> {
    let mut raw = [0u8; 12];
    loop {
        match from.read(&mut raw[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e).context("reading the video stream"),
        }
    }
    let n = raw[0].leading_zeros() as usize + 1;
    ensure!(n <= 4, "the video stream is damaged");
    from.read_exact(&mut raw[1..=n]).context("the video stream ended early")?;
    let m = raw[n].leading_zeros() as usize + 1;
    ensure!(m <= 8, "the video stream is damaged");
    from.read_exact(&mut raw[n + 1..n + m]).context("the video stream ended early")?;
    let (id, _) = vint(&raw[..n], false).context("the video stream is damaged")?;
    let (size, _) = vint(&raw[n..n + m], true).context("the video stream is damaged")?;
    let open = size == (1u64 << (7 * m)) - 1;
    Ok(Some((id as u32, (!open).then_some(size))))
}

/// A number whose first byte says how long it is, and that length. Ids keep the length's bit.
fn vint(raw: &[u8], strip: bool) -> Option<(u64, usize)> {
    let first = *raw.first()?;
    let n = first.leading_zeros() as usize + 1;
    if n > 8 {
        return None;
    }
    let head = if strip { u64::from(first) & ((1u64 << (8 - n)) - 1) } else { u64::from(first) };
    Some((raw.get(1..n)?.iter().fold(head, |v, &b| v << 8 | u64::from(b)), n))
}

fn children(mut body: &[u8]) -> impl Iterator<Item = Result<(u32, &[u8])>> {
    std::iter::from_fn(move || {
        if body.is_empty() {
            return None;
        }
        let next = (|| {
            let (id, n) = vint(body, false).filter(|&(_, n)| n <= 4)?;
            let (size, m) = vint(&body[n..], true)?;
            let end = (n + m).checked_add(usize::try_from(size).ok()?)?;
            let inner = body.get(n + m..end)?;
            body = &body[end..];
            Some((id as u32, inner))
        })();
        if next.is_none() {
            body = &[];
        }
        Some(next.context("the video stream is damaged"))
    })
}

fn child(body: &[u8], wanted: u32) -> Result<Option<&[u8]>> {
    for part in children(body) {
        let (id, inner) = part?;
        if id == wanted {
            return Ok(Some(inner));
        }
    }
    Ok(None)
}

fn number(raw: &[u8]) -> u64 {
    raw.iter().fold(0, |v, &b| v << 8 | u64::from(b))
}

fn put_id(out: &mut impl Write, id: u32) -> Result<()> {
    let raw = id.to_be_bytes();
    let skip = raw.iter().take_while(|&&b| b == 0).count();
    if skip == 4 {
        bail!("the video stream is damaged");
    }
    Ok(out.write_all(&raw[skip..])?)
}

fn put(out: &mut impl Write, id: u32, body: &[u8]) -> Result<()> {
    put_id(out, id)?;
    let mut size = (body.len() as u64).to_be_bytes();
    size[0] = 0x01;
    out.write_all(&size)?;
    Ok(out.write_all(body)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(id: u32, body: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        put(&mut v, id, body).unwrap();
        v
    }

    fn stream() -> Vec<u8> {
        let block = |rel: i16, data: &[u8]| [&[0x81][..], &rel.to_be_bytes(), &[0x80], data].concat();
        let tracks = el(TRACK_ENTRY, &el(CODEC_PRIVATE, b"private"));
        let cluster = [
            el(CLUSTER_TIMESTAMP, &1000u16.to_be_bytes()),
            el(SIMPLE_BLOCK, &block(0, b"key")),
            el(SIMPLE_BLOCK, &block(80, b"p")),
            el(BLOCK_GROUP, &[el(BLOCK, &block(-40, b"b")), el(0x9B, &[40])].concat()),
        ]
        .concat();
        let mut v = el(0x1A45_DFA3, b"ebml");
        put_id(&mut v, SEGMENT).unwrap();
        v.extend([0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        for part in [el(SEEK_HEAD, b"places"), el(INFO, &el(TIMESTAMP_SCALE, &1_000_000u32.to_be_bytes())), el(TRACKS, &tracks), el(CLUSTER, &cluster), el(CUES, b"places")] {
            v.extend(part);
        }
        v
    }

    #[test]
    fn frames_keep_their_times_and_can_change_size() {
        let mut seen = Vec::new();
        let mut out = Vec::new();
        rewrite(&stream()[..], &mut out, |s, at, data| {
            assert_eq!(s.codec_private, b"private");
            seen.push(((at * 1000.0).round() as i64, data.to_vec()));
            Ok((data != b"p").then(|| [data, b"+more"].concat()))
        })
        .unwrap();
        assert_eq!(seen, [(1000, b"key".to_vec()), (1080, b"p".to_vec()), (960, b"b".to_vec())]);

        let mut again = Vec::new();
        rewrite(&out[..], std::io::sink(), |_, at, data| {
            again.push(((at * 1000.0).round() as i64, data.to_vec()));
            Ok(None)
        })
        .unwrap();
        assert_eq!(again, [(1000, b"key+more".to_vec()), (1080, b"p".to_vec()), (960, b"b+more".to_vec())]);
        assert!(!out.windows(6).any(|w| w == b"places"), "the places in it have moved");
    }

    #[test]
    fn damaged_streams_are_errors() {
        let whole = stream();
        let run = |raw: &[u8]| rewrite(raw, std::io::sink(), |_, _, _| Ok(None));
        run(&whole).unwrap();
        assert!(run(&whole[..whole.len() - 20]).is_err(), "cut off");
        assert!(run(&[0x00; 32]).is_err());
        assert!(run(&[0xFF; 32]).is_err());
        for i in 0..whole.len() {
            let mut bad = whole.clone();
            bad[i] ^= 0xFF;
            // Whatever comes of it, no panic and no huge allocation.
            let _ = run(&bad);
        }
    }
}
