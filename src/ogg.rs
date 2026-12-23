//! Checks, and where possible repairs, the timestamps of an Ogg Vorbis file.
//!
//! Every Ogg page states how many samples are decoded by its end (its *granule
//! position*). When that number is too low, libvorbis takes the surplus for
//! padding and drops it -- after the first page, about a second into the take,
//! which is heard as a click. FFmpeg ignores the mismatch, so neither it nor
//! `crate::verify` can notice. Players built on libvorbis (Audacity, SoX) do it.
//!
//! The true count follows from the packets alone: each one's block size is in
//! its first byte. So the file is checked against itself, without a decoder,
//! and corrected without touching the audio.

use anyhow::{anyhow, Result};

/// What [`check`] found.
#[derive(Debug, PartialEq)]
pub enum Timestamps {
    Correct,
    /// They were off by this many samples (positive: too low). Holds the
    /// repaired file; the audio packets in it are unchanged.
    Repaired {
        off_by: i64,
        file: Vec<u8>,
    },
    /// Not laid out the way libvorbis writes, so there is nothing to compare.
    Unknown,
}

/// Byte offsets of the fields in a page header.
const FLAGS: usize = 5;
const GRANULE: usize = 6;
const CHECKSUM: usize = 22;
const SEGMENTS: usize = 26;
const HEADER: usize = 27;

const FLAG_FIRST: u8 = 2;
const FLAG_LAST: u8 = 4;

struct Page {
    start: usize,
    end: usize,
    granule: i64,
    flags: u8,
    /// Samples decoded by the end of this page; `None` when no audio packet
    /// ends on it.
    decoded: Option<i64>,
}

/// Compares the timestamps of `bytes`, a complete Ogg Vorbis file, with the
/// audio it holds.
///
/// One constant offset is repaired. Anything else is an error: the end of the
/// take cannot be told from its padding then.
pub fn check(bytes: &[u8]) -> Result<Timestamps> {
    let Some(pages) = read_pages(bytes) else {
        return Ok(Timestamps::Unknown);
    };
    let Pages { list, long_block } = pages;

    let audio: Vec<(&Page, i64)> = list
        .iter()
        .filter_map(|p| p.decoded.map(|d| (p, d)))
        .collect();
    // Every page but the last must match exactly. The last one may state less:
    // that is how the padding of the final block is cut off.
    let offsets = || {
        audio
            .iter()
            .filter(|(p, _)| p.flags & FLAG_LAST == 0)
            .map(|(p, decoded)| decoded - p.granule)
    };
    let off_by = offsets().next_back().unwrap_or(0);
    // One sample of difference is rounding between two time bases.
    if offsets().any(|o| (o - off_by).abs() > 1) {
        return Err(anyhow!(
            "the encoder wrote inconsistent timestamps into the OGG file, so some players \
             would skip parts of it"
        ));
    }
    if let Some((_, decoded)) = audio.iter().find(|(p, _)| p.flags & FLAG_LAST != 0) {
        let last = list.last().map_or(0, |p| p.granule) + off_by;
        // libvorbis pads by less than a block; the factor is a safety margin.
        if decoded - last > 2 * long_block {
            return Err(anyhow!(
                "the timestamps of the OGG file end {} samples before its audio does, so the \
                 end of the take would be cut off",
                decoded - last
            ));
        }
    }

    let mut file = bytes.to_vec();
    for (page, decoded) in &audio {
        let granule = if page.flags & FLAG_LAST == 0 {
            *decoded
        } else {
            (page.granule + off_by).min(*decoded)
        };
        if granule != page.granule {
            set_granule(&mut file[page.start..page.end], granule);
        }
    }
    if file == bytes {
        return Ok(Timestamps::Correct);
    }
    let worst = offsets().max_by_key(|o| o.abs()).filter(|o| *o != 0);
    let end = audio.last().map_or(0, |(p, decoded)| decoded - p.granule);
    Ok(Timestamps::Repaired {
        off_by: worst.unwrap_or(end),
        file,
    })
}

struct Pages {
    list: Vec<Page>,
    long_block: i64,
}

/// Splits the file into pages and counts the samples decoded by the end of
/// each. `None` when it is not one complete libvorbis stream.
fn read_pages(bytes: &[u8]) -> Option<Pages> {
    let mut list: Vec<Page> = Vec::new();
    let mut packet: Vec<u8> = Vec::new();
    let mut packets_seen = 0;
    // (short, long), from the identification header.
    let mut blocks = (0i64, 0i64);
    let mut previous_block: Option<i64> = None;
    let mut decoded = 0i64;

    let mut start = 0;
    while start < bytes.len() {
        let header = bytes.get(start..start + HEADER)?;
        if !header.starts_with(b"OggS") {
            return None;
        }
        let flags = header[FLAGS];
        if (flags & FLAG_FIRST != 0) != list.is_empty() {
            return None;
        }
        let mut at = start + HEADER + header[SEGMENTS] as usize;
        let mut page = Page {
            start,
            end: 0,
            granule: i64::from_le_bytes(header[GRANULE..GRANULE + 8].try_into().ok()?),
            flags,
            decoded: None,
        };
        for &len in bytes.get(start + HEADER..at)? {
            packet.extend_from_slice(bytes.get(at..at + len as usize)?);
            at += len as usize;
            // A segment of 255 bytes means that the packet goes on.
            if len == 255 {
                continue;
            }
            match packets_seen {
                0 => blocks = block_sizes(&packet)?,
                1 => {}
                2 if blocks.0 != blocks.1 && !has_libvorbis_modes(&packet) => return None,
                2 => {}
                _ => {
                    // The lowest bit is 0 for audio, the next one the mode.
                    if let Some(first) = packet.first().filter(|b| *b & 1 == 0) {
                        let block = if first & 2 == 0 { blocks.0 } else { blocks.1 };
                        // Blocks overlap, so the first one only primes the next.
                        if let Some(previous) = previous_block {
                            decoded += previous / 4 + block / 4;
                        }
                        previous_block = Some(block);
                    }
                    page.decoded = Some(decoded);
                }
            }
            packets_seen += 1;
            packet.clear();
        }
        page.end = at;
        start = at;
        list.push(page);
    }
    let complete = packet.is_empty() && list.last()?.flags & FLAG_LAST != 0;
    (complete && packets_seen > 3).then_some(Pages {
        list,
        long_block: blocks.1,
    })
}

/// The short and the long block size from the identification header.
fn block_sizes(packet: &[u8]) -> Option<(i64, i64)> {
    if !packet.starts_with(b"\x01vorbis") {
        return None;
    }
    let sizes = packet.get(28)?;
    Some((1 << (sizes & 15), 1 << (sizes >> 4)))
}

/// Whether the setup header ends with the two modes libvorbis writes: mode 0
/// for short blocks and mode 1 for long ones. That is what makes one bit of a
/// packet enough to tell its size.
fn has_libvorbis_modes(setup: &[u8]) -> bool {
    /// Block flag (1 bit), window type (16), transform type (16), mapping (8).
    const MODE_BITS: usize = 41;

    let Some(last) = setup.iter().rposition(|b| *b != 0) else {
        return false;
    };
    // The header closes with a single 1 bit, right behind the modes.
    let modes_end = last * 8 + 7 - setup[last].leading_zeros() as usize;
    let Some(modes) = modes_end.checked_sub(2 * MODE_BITS) else {
        return false;
    };
    let Some(count) = modes.checked_sub(6) else {
        return false;
    };
    let read = |at: usize, n: usize| {
        (0..n).fold(0u32, |v, i| {
            v | u32::from(setup[(at + i) / 8] >> ((at + i) % 8) & 1) << i
        })
    };
    let mode = |i: usize| {
        let at = modes + i * MODE_BITS;
        (read(at, 1), read(at + 1, 32))
    };
    read(count, 6) == 1 && mode(0) == (0, 0) && mode(1) == (1, 0)
}

fn set_granule(page: &mut [u8], granule: i64) {
    page[GRANULE..GRANULE + 8].copy_from_slice(&granule.to_le_bytes());
    page[CHECKSUM..CHECKSUM + 4].fill(0);
    let crc = checksum(page);
    page[CHECKSUM..CHECKSUM + 4].copy_from_slice(&crc.to_le_bytes());
}

/// Ogg's CRC-32: polynomial 0x04C11DB7, not reflected, no inversion.
fn checksum(page: &[u8]) -> u32 {
    page.iter().fold(0u32, |crc, &byte| {
        (0..8).fold(crc ^ u32::from(byte) << 24, |c, _| {
            c << 1 ^ if c >> 31 == 1 { 0x04C1_1DB7 } else { 0 }
        })
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// One page holding `packets`, each shorter than 255 bytes.
    fn page(flags: u8, granule: i64, packets: &[&[u8]]) -> Vec<u8> {
        let mut p = b"OggS\0".to_vec();
        p.push(flags);
        p.extend(granule.to_le_bytes());
        p.extend([0; 12]); // serial, sequence number, checksum
        p.push(packets.len() as u8);
        p.extend(packets.iter().map(|x| x.len() as u8));
        packets.iter().for_each(|x| p.extend_from_slice(x));
        set_granule(&mut p, granule);
        p
    }

    /// A setup header that is nothing but its tail: the mode count and modes.
    fn setup(flags: [bool; 2]) -> Vec<u8> {
        let mut bits = vec![true, false, false, false, false, false];
        for flag in flags {
            bits.push(flag);
            bits.extend([false; 40]);
        }
        bits.push(true);
        bits.chunks(8)
            .map(|c| {
                c.iter()
                    .enumerate()
                    .fold(0, |b, (i, &v)| b | (v as u8) << i)
            })
            .collect()
    }

    const LONG: &[u8] = &[0b10, 7, 7];
    const SHORT: &[u8] = &[0b00, 7];

    /// Blocks of 256 and 2048. The pages truly end at 2048, 3200 and 4224.
    pub(crate) fn file(granules: [i64; 3], modes: [bool; 2]) -> Vec<u8> {
        let mut ident = b"\x01vorbis".to_vec();
        ident.extend([0; 21]);
        ident.push(0xB8);
        ident.push(1);
        [
            page(FLAG_FIRST, 0, &[&ident]),
            page(0, 0, &[b"\x03vorbis", &setup(modes)]),
            page(0, granules[0], &[LONG, LONG, LONG]),
            page(0, granules[1], &[SHORT, LONG]),
            page(FLAG_LAST, granules[2], &[LONG]),
        ]
        .concat()
    }

    pub(crate) const MODES: [bool; 2] = [false, true];

    #[test]
    fn a_correct_file_is_left_alone() {
        // The last page may cut its padding off, and may have none.
        for last in [4224, 4000] {
            let f = file([2048, 3200, last], MODES);
            assert_eq!(check(&f).unwrap(), Timestamps::Correct);
        }
    }

    #[test]
    fn a_constant_offset_is_repaired_in_either_direction() {
        for off_by in [1112, 1, -1, -3299] {
            let broken = file([2048 - off_by, 3200 - off_by, 4000 - off_by], MODES);
            let good = file([2048, 3200, 4000], MODES);
            assert_eq!(
                check(&broken).unwrap(),
                Timestamps::Repaired { off_by, file: good }
            );
        }
    }

    #[test]
    fn an_end_behind_the_audio_is_pulled_back() {
        let f = file([2048, 3200, 9000], MODES);
        let Timestamps::Repaired { off_by, file: f } = check(&f).unwrap() else {
            panic!("not repaired");
        };
        assert_eq!(off_by, 4224 - 9000);
        assert_eq!(f, file([2048, 3200, 4224], MODES));
    }

    #[test]
    fn a_jump_in_the_middle_is_an_error() {
        assert!(check(&file([2048, 6499, 7000], MODES)).is_err());
        // Too far back at the end: that would cut audio, not padding.
        assert!(check(&file([2048, 3200, 100], MODES)).is_err());
    }

    #[test]
    fn what_cannot_be_read_is_not_judged() {
        let good = file([2048, 3200, 4000], MODES);
        assert_eq!(check(b"").unwrap(), Timestamps::Unknown);
        assert_eq!(check(b"RIFF....WAVEfmt ").unwrap(), Timestamps::Unknown);
        let cut = &good[..good.len() - 1];
        assert_eq!(check(cut).unwrap(), Timestamps::Unknown);
        let two = [good.clone(), good].concat();
        assert_eq!(check(&two).unwrap(), Timestamps::Unknown);
        let swapped = file([2048, 3200, 4000], [true, false]);
        assert_eq!(check(&swapped).unwrap(), Timestamps::Unknown);
    }

    #[test]
    fn the_checksum_is_the_one_ogg_uses() {
        // The check value of CRC-32/MPEG-2 without its initial value.
        assert_eq!(checksum(b"123456789"), 0x89A1_897F);
    }
}
