use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

const TS_PACKET_BYTES: usize = 188;
const MAX_MP4_METADATA_BYTES: u64 = 256 * 1024;

pub(super) fn in_ts(path: &Path, budget: u64) -> io::Result<(bool, u64)> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    if len > super::hls::HLS_MAX_SEGMENT_BYTES {
        return Ok((false, 0));
    }
    let mut reader = BufReader::new(file);
    let mut packet = [0; TS_PACKET_BYTES];
    let packets = len.min(budget) / TS_PACKET_BYTES as u64;
    for index in 1..=packets {
        reader.read_exact(&mut packet)?;
        if packet[0] != 0x47 || packet[1] & 0xc0 != 0x40 || packet[3] & 0x10 == 0 {
            continue;
        }
        let start = if packet[3] & 0x20 == 0 {
            4
        } else {
            5 + usize::from(packet[4])
        };
        // The gateway maps at most one audio stream and muxes AAC in ADTS PES.
        if let Some(pes @ [0, 0, 1, 0xc0..=0xdf, ..]) = packet.get(start..) {
            if pes.get(8).is_some_and(|len| {
                matches!(pes.get(9 + usize::from(*len)..), Some([0xff, adts, ..]) if adts & 0xf6 == 0xf0)
            }) {
                return Ok((true, index * TS_PACKET_BYTES as u64));
            }
        }
    }
    Ok((false, packets * TS_PACKET_BYTES as u64))
}

struct Mp4Box<'a> {
    kind: [u8; 4],
    body: &'a [u8],
}

fn boxes(mut bytes: &[u8]) -> impl Iterator<Item = Mp4Box<'_>> {
    std::iter::from_fn(move || {
        let header = bytes.split_first_chunk::<8>()?.0;
        let size = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        let (current, rest) = bytes.split_at_checked(size)?;
        let body = current.get(8..)?;
        bytes = rest;
        Some(Mp4Box {
            kind: header[4..].try_into().ok()?,
            body,
        })
    })
}

fn audio_track(init: &[u8]) -> Option<[u8; 4]> {
    let movie = boxes(init).find(|b| &b.kind == b"moov")?;
    boxes(movie.body)
        .filter(|b| &b.kind == b"trak")
        .find_map(|track| {
            let media = boxes(track.body).find(|b| &b.kind == b"mdia")?;
            let handler = boxes(media.body).find(|b| &b.kind == b"hdlr")?;
            if handler.body.get(8..12)? != b"soun" {
                return None;
            }
            let header = boxes(track.body).find(|b| &b.kind == b"tkhd")?;
            let index = match header.body.first()? {
                0 => 12,
                1 => 20,
                _ => return None,
            };
            header.body.get(index..index + 4)?.try_into().ok()
        })
}

fn audio_samples(fragment: &[u8], track: [u8; 4]) -> bool {
    boxes(fragment).filter(|b| &b.kind == b"traf").any(|traf| {
        let matching_track =
            boxes(traf.body).any(|b| &b.kind == b"tfhd" && b.body.get(4..8) == Some(&track));
        matching_track
            && boxes(traf.body).any(|b| {
                &b.kind == b"trun" && b.body.get(4..8).is_some_and(|count| count != [0; 4])
            })
    })
}

pub(super) fn in_fmp4(init: &Path, segment: &Path) -> io::Result<bool> {
    let init = File::open(init)?;
    let len = init.metadata()?.len();
    if len > MAX_MP4_METADATA_BYTES {
        return Ok(false);
    }
    let mut bytes = Vec::new();
    init.take(len).read_to_end(&mut bytes)?;
    let Some(track) = audio_track(&bytes) else {
        return Ok(false);
    };
    let mut file = File::open(segment)?;
    let len = file.metadata()?.len();
    let mut position = 0;
    let mut has_audio = false;
    // Inspect fragment metadata and skip the encoded media payload.
    while position < MAX_MP4_METADATA_BYTES && len.saturating_sub(position) >= 8 {
        let mut header = [0u8; 8];
        file.read_exact(&mut header)?;
        let size = u64::from(u32::from_be_bytes(header[..4].try_into().unwrap()));
        if size < 8 || size > len - position {
            return Ok(false);
        }
        match &header[4..] {
            b"moof" if size <= MAX_MP4_METADATA_BYTES => {
                bytes.resize((size - 8) as usize, 0);
                file.read_exact(&mut bytes)?;
                has_audio = audio_samples(&bytes, track);
            }
            b"mdat" if has_audio && size > 8 => return Ok(true),
            _ => {
                file.seek(SeekFrom::Start(position + size))?;
            }
        }
        position += size;
    }
    Ok(false)
}
