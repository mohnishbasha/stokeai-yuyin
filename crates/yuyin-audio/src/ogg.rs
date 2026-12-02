//! Minimal Ogg page writer (RFC 3533) used by the Opus encoder.
//!
//! It writes whole packets only (no continuation across pages), which is all
//! Opus needs: a 20 ms packet is at most 1,275 bytes, so a page of a few
//! packets is far below the 255 segment limit.

use thiserror::Error;

/// Maximum number of lacing segments in one page.
const MAX_SEGMENTS: usize = 255;

/// Ogg page header flag: first page of a logical stream.
const FLAG_BOS: u8 = 0x02;
/// Ogg page header flag: last page of a logical stream.
const FLAG_EOS: u8 = 0x04;

/// Errors from the Ogg writer.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum OggError {
    /// The packets do not fit in one page (more than 255 lacing segments).
    #[error("packets need {0} lacing segments, more than one page holds")]
    PageTooLarge(usize),
}

/// Position of a page within its logical stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PagePosition {
    /// First page (beginning of stream).
    First,
    /// A page in the middle of the stream.
    Middle,
    /// Last page (end of stream).
    Last,
}

/// CRC lookup table for the Ogg checksum (polynomial 0x04C11DB7, no reflection).
const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        #[allow(clippy::cast_possible_truncation)]
        let mut r = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            r = if r & 0x8000_0000 != 0 {
                (r << 1) ^ 0x04C1_1DB7
            } else {
                r << 1
            };
            bit += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
};

/// Computes the Ogg page CRC over `data` (the checksum field must be zeroed).
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    data.iter().fold(0u32, |crc, &byte| {
        (crc << 8) ^ CRC_TABLE[usize::from((crc >> 24) as u8 ^ byte)]
    })
}

/// Writes Ogg pages for one logical stream.
#[derive(Debug)]
pub struct PageWriter {
    serial: u32,
    sequence: u32,
}

impl PageWriter {
    /// Creates a writer for the logical stream with the given serial number.
    #[must_use]
    pub fn new(serial: u32) -> Self {
        Self {
            serial,
            sequence: 0,
        }
    }

    /// Appends one page holding `packets` to `out`.
    ///
    /// `granule` is the granule position of the last packet completed on this
    /// page (RFC 3533 section 6).
    ///
    /// # Errors
    /// Returns [`OggError::PageTooLarge`] when the packets need more than 255 segments.
    pub fn write_page(
        &mut self,
        out: &mut Vec<u8>,
        packets: &[&[u8]],
        granule: u64,
        position: PagePosition,
    ) -> Result<(), OggError> {
        let mut lacing: Vec<u8> = Vec::new();
        for packet in packets {
            let full = packet.len() / 255;
            lacing.extend(std::iter::repeat_n(255u8, full));
            #[allow(clippy::cast_possible_truncation)]
            lacing.push((packet.len() % 255) as u8);
        }
        if lacing.len() > MAX_SEGMENTS {
            return Err(OggError::PageTooLarge(lacing.len()));
        }
        let flags = match position {
            PagePosition::First => FLAG_BOS,
            PagePosition::Middle => 0,
            PagePosition::Last => FLAG_EOS,
        };
        let start = out.len();
        out.extend_from_slice(b"OggS");
        out.push(0); // stream structure version
        out.push(flags);
        out.extend_from_slice(&granule.to_le_bytes());
        out.extend_from_slice(&self.serial.to_le_bytes());
        out.extend_from_slice(&self.sequence.to_le_bytes());
        out.extend_from_slice(&[0; 4]); // checksum placeholder
        #[allow(clippy::cast_possible_truncation)]
        out.push(lacing.len() as u8);
        out.extend_from_slice(&lacing);
        for packet in packets {
            out.extend_from_slice(packet);
        }
        let crc = crc32(&out[start..]);
        out[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
        self.sequence = self.sequence.wrapping_add(1);
        Ok(())
    }
}

/// One parsed page, for tests and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPage {
    /// Header type flags.
    pub flags: u8,
    /// Granule position.
    pub granule: u64,
    /// Page sequence number.
    pub sequence: u32,
    /// Packets completed on this page.
    pub packets: Vec<Vec<u8>>,
    /// Whether the stored CRC matches the page contents.
    pub crc_ok: bool,
}

/// Splits a byte stream into pages (whole packets only). Returns `None` on malformed input.
#[must_use]
pub fn parse_pages(mut data: &[u8]) -> Option<Vec<ParsedPage>> {
    let mut pages = Vec::new();
    while !data.is_empty() {
        if data.len() < 27 || &data[..4] != b"OggS" {
            return None;
        }
        let segs = usize::from(data[26]);
        let lacing = data.get(27..27 + segs)?;
        let body_len: usize = lacing.iter().map(|&b| usize::from(b)).sum();
        let total = 27 + segs + body_len;
        let page = data.get(..total)?;
        let mut zeroed = page.to_vec();
        zeroed[22..26].fill(0);
        let stored = u32::from_le_bytes(page[22..26].try_into().ok()?);
        let mut packets = Vec::new();
        let (mut cur, mut off) = (Vec::new(), 27 + segs);
        for &l in lacing {
            let n = usize::from(l);
            cur.extend_from_slice(&page[off..off + n]);
            off += n;
            if l < 255 {
                packets.push(std::mem::take(&mut cur));
            }
        }
        pages.push(ParsedPage {
            flags: page[5],
            granule: u64::from_le_bytes(page[6..14].try_into().ok()?),
            sequence: u32::from_le_bytes(page[18..22].try_into().ok()?),
            packets,
            crc_ok: crc32(&zeroed) == stored,
        });
        data = &data[total..];
    }
    Some(pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_audio_ogg_crc_known_vector_matches() {
        // CRC-32/OGG ("CRC-32/MPEG-2 without final xor and no reflection", init 0) of "123456789".
        assert_eq!(crc32(b"123456789"), 0x89A1_897F);
    }

    #[test]
    fn unit_audio_ogg_page_roundtrip_with_long_packet_laces_correctly() {
        let mut w = PageWriter::new(7);
        let long = vec![9u8; 510]; // needs a 0 terminator segment
        let short = [1u8, 2, 3];
        let mut out = Vec::new();
        w.write_page(&mut out, &[&long, &short], 42, PagePosition::First)
            .unwrap_or_default();
        let pages = parse_pages(&out).unwrap_or_default();
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].packets, vec![long, short.to_vec()]);
        assert_eq!(pages[0].granule, 42);
        assert_eq!(pages[0].flags, 0x02);
        assert!(pages[0].crc_ok);
    }

    #[test]
    fn unit_audio_ogg_page_too_many_segments_errors() {
        let mut w = PageWriter::new(1);
        let big = vec![0u8; 255 * 256];
        let mut out = Vec::new();
        let r = w.write_page(&mut out, &[&big], 0, PagePosition::Middle);
        assert!(matches!(r, Err(OggError::PageTooLarge(_))));
    }
}
