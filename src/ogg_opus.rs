// Copyright (c) Kyutai, all rights reserved.
// This source code is licensed under the license found in the
// LICENSE file in the root directory of this source tree.

use crate::Result;

// `repr(C)` fixes the fields in their on-wire order and `packed` removes padding, so the struct
// has the layout of the 19-byte ID header and can be read straight from the bytes.
#[repr(C, packed)]
#[derive(Debug, Clone)]
pub struct OpusHead {
    pub magic_signature: [u8; 8],
    pub version: u8,
    pub channel_count: u8,
    pub pre_skip: u16,
    pub sample_rate: u32,
    pub output_gain: i16,
    pub mapping_family: u8,
}

const OPUS_HEAD_LEN: usize = std::mem::size_of::<OpusHead>();

impl OpusHead {
    pub fn from_slice(data: &[u8]) -> Result<Self> {
        let Ok(data) = <&[u8; OPUS_HEAD_LEN]>::try_from(data) else {
            return Err(crate::Error::OggUnexpectedLenForOpusHead(data.len()));
        };
        let head = Self::from_le_bytes(data);
        if &head.magic_signature != b"OpusHead" {
            return Err(crate::Error::OggUnexpectedSignature(head.magic_signature));
        }
        Ok(head)
    }

    /// Decodes the ID header `data`. Its fields are little-endian (RFC 7845 section 5.1), the
    /// host's byte order here, so the bytes are copied as they are.
    #[cfg(target_endian = "little")]
    fn from_le_bytes(data: &[u8; OPUS_HEAD_LEN]) -> Self {
        // SAFETY: `data` holds exactly `size_of::<Self>()` bytes, `read_unaligned` has no
        // alignment requirement, and every bit pattern is a valid value for the integer fields.
        unsafe { std::ptr::read_unaligned(data.as_ptr().cast::<Self>()) }
    }

    /// Decodes the ID header `data`. Its fields are little-endian (RFC 7845 section 5.1), so
    /// each one is converted to the host's byte order.
    #[cfg(target_endian = "big")]
    fn from_le_bytes(data: &[u8; OPUS_HEAD_LEN]) -> Self {
        Self::parse_le(data)
    }

    /// Decodes the ID header `data` field by field, whatever the host's byte order.
    #[cfg(any(target_endian = "big", test))]
    fn parse_le(data: &[u8; OPUS_HEAD_LEN]) -> Self {
        Self {
            magic_signature: data[0..8].try_into().unwrap(),
            version: data[8],
            channel_count: data[9],
            pre_skip: u16::from_le_bytes(data[10..12].try_into().unwrap()),
            sample_rate: u32::from_le_bytes(data[12..16].try_into().unwrap()),
            output_gain: i16::from_le_bytes(data[16..18].try_into().unwrap()),
            mapping_family: data[18],
        }
    }
}

// This must be an allowed value among 120, 240, 480, 960, 1920, and 2880.
// Using a different value would result in a BadArg "invalid argument" error when calling encode.
// https://opus-codec.org/docs/opus_api-1.2/group__opus__encoder.html#ga4ae9905859cd241ef4bb5c59cd5e5309
const OPUS_ENCODER_FRAME_SIZE: usize = 960;

pub struct Encoder {
    pw: ogg::PacketWriter<'static, Vec<u8>>,
    encoder: opus2::Encoder,
    total_data: usize,
    sample_rate: usize,
    header_data: Vec<u8>,
    out_pcm: std::collections::VecDeque<f32>,
    opus_buf: Vec<u8>,
}

fn write_opus_header<W: std::io::Write>(w: &mut W) -> std::io::Result<()> {
    use byteorder::WriteBytesExt;

    // https://wiki.xiph.org/OggOpus#ID_Header
    w.write_all(b"OpusHead")?;
    w.write_u8(1)?; // version
    w.write_u8(1)?; // channel count
    w.write_u16::<byteorder::LittleEndian>(3840)?; // pre-skip
    w.write_u32::<byteorder::LittleEndian>(48000)?; //  sample-rate in Hz
    w.write_i16::<byteorder::LittleEndian>(0)?; // output gain Q7.8 in dB
    w.write_u8(0)?; // channel map
    Ok(())
}

fn write_opus_tags<W: std::io::Write>(w: &mut W, tags: &[(&str, &str)]) -> std::io::Result<()> {
    use byteorder::WriteBytesExt;

    // https://wiki.xiph.org/OggOpus#Comment_Header
    let vendor = "KyutaiMoshi";
    w.write_all(b"OpusTags")?;
    w.write_u32::<byteorder::LittleEndian>(vendor.len() as u32)?; // vendor string length
    w.write_all(vendor.as_bytes())?; // vendor string, UTF8 encoded
    w.write_u32::<byteorder::LittleEndian>(tags.len() as u32)?; // number of tags
    for (name, value) in tags {
        // Each tag is a `NAME=value` user comment, see
        // https://www.xiph.org/vorbis/doc/v-comment.html
        let comment = format!("{name}={value}");
        w.write_u32::<byteorder::LittleEndian>(comment.len() as u32)?;
        w.write_all(comment.as_bytes())?;
    }
    Ok(())
}

impl Encoder {
    pub fn new(sample_rate: usize) -> Result<Self> {
        Self::new_with_tags(sample_rate, &[])
    }

    /// An encoder whose comment header carries `tags`, `(name, value)` pairs
    /// written as `NAME=value` user comments (e.g. `("TITLE", "...")`). The
    /// names should be printable ASCII without `=`.
    pub fn new_with_tags(sample_rate: usize, tags: &[(&str, &str)]) -> Result<Self> {
        let encoder = opus2::Encoder::new(
            sample_rate as u32,
            opus2::Channels::Mono,
            opus2::Application::Voip,
        )?;
        let all_data = Vec::new();
        let mut pw = ogg::PacketWriter::new(all_data);
        let mut head = Vec::new();
        write_opus_header(&mut head)?;
        pw.write_packet(head, 42, ogg::PacketWriteEndInfo::EndPage, 0)?;
        let mut tags_packet = Vec::new();
        write_opus_tags(&mut tags_packet, tags)?;
        pw.write_packet(tags_packet, 42, ogg::PacketWriteEndInfo::EndPage, 0)?;
        let header_data = {
            let inner = pw.inner_mut();
            let data = inner.to_vec();
            inner.clear();
            data
        };
        let out_pcm = std::collections::VecDeque::with_capacity(2 * OPUS_ENCODER_FRAME_SIZE);
        let opus_buf = vec![0u8; 50_000];
        Ok(Self { encoder, pw, header_data, total_data: 0, out_pcm, opus_buf, sample_rate })
    }

    pub fn header_data(&self) -> &[u8] {
        self.header_data.as_slice()
    }

    pub fn encode_page(&mut self, pcm: &[f32]) -> Result<Vec<u8>> {
        let mut encoded = vec![];
        self.out_pcm.extend(pcm.iter());
        let nchunks = self.out_pcm.len() / OPUS_ENCODER_FRAME_SIZE;
        for _chunk_id in 0..nchunks {
            let mut chunk = Vec::with_capacity(OPUS_ENCODER_FRAME_SIZE);
            for _i in 0..OPUS_ENCODER_FRAME_SIZE {
                let v = match self.out_pcm.pop_front() {
                    None => return Err(crate::Error::OpusMissingPcm),
                    Some(v) => v,
                };
                chunk.push(v)
            }
            self.total_data += chunk.len();
            let size = self.encoder.encode_float(&chunk, &mut self.opus_buf)?;
            // The granule position uses a fixed rate of 48kHz even if the underlying audio uses a
            // different rate.
            // This does not matter when reading ogg files in chrome but should be set properly for
            // VLC to work.
            let absgp = self.total_data as u64 * 48_000 / self.sample_rate as u64;
            if size > 0 {
                self.pw.write_packet(
                    self.opus_buf[..size].to_vec(),
                    42,
                    ogg::PacketWriteEndInfo::EndPage,
                    absgp,
                )?;
                let data = self.pw.inner_mut();
                if !data.is_empty() {
                    encoded.extend_from_slice(data);
                    data.clear()
                }
            }
        }
        Ok(encoded)
    }
}

/// Handles one Ogg Opus packet: an ID header resets `pre_skip` from its pre-skip field, a comment
/// header is ignored, and an audio packet is decoded into `out`. Returns the number of samples
/// written at the start of `out`, after dropping the samples still owed to the pre-skip.
fn decode_packet(
    decoder: &mut opus2::Decoder,
    output_rate: usize,
    pre_skip: &mut usize,
    packet: &[u8],
    out: &mut [f32],
) -> Result<usize> {
    if packet.starts_with(b"OpusHead") {
        // RFC 7845 section 5.1: the ID header may be followed by a channel mapping table, only
        // its first 19 bytes hold the fixed fields read here.
        let head = OpusHead::from_slice(packet.get(..OPUS_HEAD_LEN).unwrap_or(packet))?;
        // RFC 7845 section 4.2: the pre-skip is counted at 48 kHz, and a decoder outputting at
        // another rate must scale it to that rate. Rounding up drops every output sample whose
        // start lies within the pre-skip region, so no encoder start-up sample leaks into the
        // output.
        // https://www.rfc-editor.org/rfc/rfc7845#section-4.2
        *pre_skip = (head.pre_skip as usize * output_rate).div_ceil(48_000);
        return Ok(0);
    }
    if packet.starts_with(b"OpusTags") {
        return Ok(0);
    }
    let decoded = decoder.decode_float(packet, out, /* Forward Error Correction */ false)?;
    // RFC 7845 section 4.2: discard the pre-skip from the decoded output. It can be longer than
    // one packet, so whatever is not covered here is carried over to the next packets.
    // https://www.rfc-editor.org/rfc/rfc7845#section-4.2
    let skipped = decoded.min(*pre_skip);
    *pre_skip -= skipped;
    out.copy_within(skipped..decoded, 0);
    Ok(decoded - skipped)
}

pub struct AsyncDecoder {
    pr_ogg: ogg::reading::async_api::PacketReader<tokio::io::DuplexStream>,
    decoder: opus2::Decoder,
    sample_rate: usize,
    /// Samples, at `sample_rate`, to discard per RFC 7845 section 4.2.
    pre_skip: usize,
    pcm_buf: Vec<f32>,
    size_in_buf: usize,
    flush_every_n_samples: usize,
}

pub type Sender = tokio::sync::mpsc::UnboundedSender<Vec<u8>>;

impl AsyncDecoder {
    pub fn new(sample_rate: usize, flush_every_n_samples: usize) -> Result<(Self, Sender)> {
        use tokio::io::AsyncWriteExt;

        let pcm_buf = vec![0f32; flush_every_n_samples + sample_rate * 5];
        let (mut tx_tokio, rx_tokio) = tokio::io::duplex(100_000);
        let (tx_sync, mut rx_sync) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let pr_ogg = ogg::reading::async_api::PacketReader::new(rx_tokio);
        let decoder = opus2::Decoder::new(sample_rate as u32, opus2::Channels::Mono)?;
        tokio::task::spawn(async move {
            // It is important to use a tokio mpsc channel here to avoid starving the other
            // threads.
            while let Some(data) = rx_sync.recv().await {
                tx_tokio.write_all(&data).await?;
            }
            Ok::<_, crate::Error>(())
        });
        let s = Self {
            pr_ogg,
            decoder,
            sample_rate,
            pre_skip: 0,
            pcm_buf,
            size_in_buf: 0,
            flush_every_n_samples,
        };
        Ok((s, tx_sync))
    }

    pub async fn read(&mut self) -> Result<Option<&[f32]>> {
        use futures_util::StreamExt;

        loop {
            let packet = match self.pr_ogg.next().await {
                None => return Ok(None),
                Some(v) => v?,
            };
            let read_size = decode_packet(
                &mut self.decoder,
                self.sample_rate,
                &mut self.pre_skip,
                &packet.data,
                &mut self.pcm_buf[self.size_in_buf..],
            )?;
            self.size_in_buf += read_size;
            // flush the data every half timestep
            if self.size_in_buf >= self.flush_every_n_samples {
                let size_in_buf = self.size_in_buf;
                self.size_in_buf = 0;
                return Ok(Some(&self.pcm_buf[..size_in_buf]));
            }
        }
    }
}

pub struct Decoder {
    pr_ogg: crate::ogg_pager::PacketReader,
    decoder: opus2::Decoder,
    sample_rate: usize,
    /// Samples, at `sample_rate`, to discard per RFC 7845 section 4.2.
    pre_skip: usize,
    pcm_buf: Vec<f32>,
    size_in_buf: usize,
    flush_every_n_samples: usize,
}

impl Decoder {
    pub fn new(sample_rate: usize, flush_every_n_samples: usize) -> Result<Self> {
        let pcm_buf = vec![0f32; flush_every_n_samples + sample_rate * 5];
        let pr_ogg = crate::ogg_pager::PacketReader::new();
        let decoder = opus2::Decoder::new(sample_rate as u32, opus2::Channels::Mono)?;
        let s = Self {
            pr_ogg,
            decoder,
            sample_rate,
            pre_skip: 0,
            pcm_buf,
            size_in_buf: 0,
            flush_every_n_samples,
        };
        Ok(s)
    }

    pub fn decode(&mut self, data: &[u8]) -> Result<Option<&[f32]>> {
        self.pr_ogg.append_bytes(data);
        while let Some(packet) = self.pr_ogg.next()? {
            let read_size = decode_packet(
                &mut self.decoder,
                self.sample_rate,
                &mut self.pre_skip,
                &packet,
                &mut self.pcm_buf[self.size_in_buf..],
            )?;
            self.size_in_buf += read_size;
        }
        let pcm = if self.size_in_buf >= self.flush_every_n_samples {
            let size_in_buf = self.size_in_buf;
            self.size_in_buf = 0;
            Some(&self.pcm_buf[..size_in_buf])
        } else {
            None
        };
        Ok(pcm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `OpusHead` is read straight from the bytes of the 19-byte ID header (RFC 7845 section
    // 5.1), so it must have exactly that size.
    const _: () = assert!(std::mem::size_of::<OpusHead>() == 19);

    // OpusHead fields are little-endian (RFC 7845 section 5.1), independent of the host. Both
    // the decoding used on this host and the field-by-field one used on big-endian hosts are
    // checked.
    // https://www.rfc-editor.org/info/rfc7845/#section-5.1
    #[test]
    fn opus_head_is_decoded_as_little_endian() -> Result<()> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"OpusHead");
        bytes.extend_from_slice(&[1, 2]);
        bytes.extend_from_slice(&[0x02, 0x01]); // pre_skip
        bytes.extend_from_slice(&[0x44, 0x33, 0x22, 0x11]); // sample_rate
        bytes.extend_from_slice(&[0xfe, 0xff]); // output_gain = -2
        bytes.push(0);
        for head in [
            OpusHead::from_slice(&bytes)?,
            OpusHead::parse_le(bytes.as_slice().try_into().unwrap()),
        ] {
            assert_eq!(&head.magic_signature, b"OpusHead");
            assert_eq!({ head.pre_skip }, 0x0102);
            assert_eq!({ head.sample_rate }, 0x11223344);
            assert_eq!({ head.output_gain }, -2);
            assert_eq!(head.channel_count, 2);
        }
        Ok(())
    }

    /// Rate at which the test streams are encoded.
    const TEST_ENCODE_RATE: usize = 24_000;
    /// Samples per encoded packet, at `TEST_ENCODE_RATE` (40 ms).
    const TEST_FRAME_LEN: usize = 960;
    const TEST_FRAMES: usize = 10;

    /// An Ogg Opus stream of `TEST_FRAMES` packets of a sine wave, whose hand-crafted ID header
    /// declares `pre_skip` samples (at 48 kHz) of pre-skip.
    fn encode_stream(pre_skip: u16) -> Result<Vec<u8>> {
        let mut head = Vec::new();
        head.extend_from_slice(b"OpusHead");
        head.extend_from_slice(&[1, 1]); // version, channel count
        head.extend_from_slice(&pre_skip.to_le_bytes());
        head.extend_from_slice(&(TEST_ENCODE_RATE as u32).to_le_bytes());
        head.extend_from_slice(&0i16.to_le_bytes()); // output gain
        head.push(0); // channel mapping family
        let mut pw = ogg::PacketWriter::new(Vec::new());
        pw.write_packet(head, 42, ogg::PacketWriteEndInfo::EndPage, 0)?;
        let mut tags = Vec::new();
        write_opus_tags(&mut tags, &[])?;
        pw.write_packet(tags, 42, ogg::PacketWriteEndInfo::EndPage, 0)?;

        let mut encoder = opus2::Encoder::new(
            TEST_ENCODE_RATE as u32,
            opus2::Channels::Mono,
            opus2::Application::Voip,
        )?;
        let mut opus_buf = vec![0u8; 4000];
        for frame in 0..TEST_FRAMES {
            let pcm: Vec<f32> = (frame * TEST_FRAME_LEN..(frame + 1) * TEST_FRAME_LEN)
                .map(|i| 0.5 * (i as f32 * 0.05).sin())
                .collect();
            let size = encoder.encode_float(&pcm, &mut opus_buf)?;
            let end = if frame + 1 == TEST_FRAMES {
                ogg::PacketWriteEndInfo::EndStream
            } else {
                ogg::PacketWriteEndInfo::EndPage
            };
            let granule = ((frame + 1) * TEST_FRAME_LEN * 48_000 / TEST_ENCODE_RATE) as u64;
            pw.write_packet(opus_buf[..size].to_vec(), 42, end, granule)?;
        }
        Ok(pw.into_inner())
    }

    /// Bytes fed to the decoders per call, small enough to split pages across calls.
    const TEST_CHUNK_LEN: usize = 100;

    /// Decodes `stream` with `Decoder` at `output_rate`, returning all the samples it yields.
    fn decode_sync(stream: &[u8], output_rate: usize) -> Result<Vec<f32>> {
        let mut decoder = Decoder::new(output_rate, 1)?;
        let mut out = Vec::new();
        for chunk in stream.chunks(TEST_CHUNK_LEN) {
            if let Some(pcm) = decoder.decode(chunk)? {
                out.extend_from_slice(pcm);
            }
        }
        Ok(out)
    }

    /// Decodes `stream` with `AsyncDecoder` at `output_rate`, returning all the samples it yields.
    fn decode_async(stream: &[u8], output_rate: usize) -> Result<Vec<f32>> {
        tokio::runtime::Runtime::new()?.block_on(async {
            let (mut decoder, tx) = AsyncDecoder::new(output_rate, 1)?;
            for chunk in stream.chunks(TEST_CHUNK_LEN) {
                tx.send(chunk.to_vec()).unwrap();
            }
            drop(tx);
            let mut out = Vec::new();
            while let Some(pcm) = decoder.read().await? {
                out.extend_from_slice(pcm);
            }
            Ok(out)
        })
    }

    /// Checks that `decode` drops exactly the pre-skip declared in the ID header, converted to the
    /// output rate, and that the dropped samples are the first ones.
    fn assert_pre_skip_removed(decode: fn(&[u8], usize) -> Result<Vec<f32>>) -> Result<()> {
        // (pre-skip at 48 kHz, output rate, samples expected to be dropped at that rate)
        let cases = [
            (312, 24_000, 156),
            // Rounded up, so no sample starting within the pre-skip is kept.
            (313, 24_000, 157),
            // Longer than one decoded packet (960 samples at 24 kHz), so it spans several.
            (3840, 24_000, 1920),
            (312, 48_000, 312),
            // Longer than one decoded packet (1920 samples at 48 kHz).
            (3840, 48_000, 3840),
        ];
        for (pre_skip, output_rate, dropped) in cases {
            let full = decode(&encode_stream(0)?, output_rate)?;
            assert_eq!(full.len(), TEST_FRAMES * TEST_FRAME_LEN * output_rate / TEST_ENCODE_RATE);
            let trimmed = decode(&encode_stream(pre_skip)?, output_rate)?;
            assert_eq!(trimmed.len(), full.len() - dropped, "pre-skip {pre_skip} at {output_rate}");
            assert_eq!(trimmed, full[dropped..], "pre-skip {pre_skip} at {output_rate}");
        }
        Ok(())
    }

    // RFC 7845 section 4.2: `Decoder` discards the first pre-skip samples of the stream, scaled
    // to its output rate, and returns everything after them, even when the pre-skip spans
    // several packets.
    // https://www.rfc-editor.org/rfc/rfc7845#section-4.2
    #[test]
    fn decoder_drops_pre_skip() -> Result<()> {
        assert_pre_skip_removed(decode_sync)
    }

    // RFC 7845 section 4.2: same property as `decoder_drops_pre_skip`, for `AsyncDecoder`.
    // https://www.rfc-editor.org/rfc/rfc7845#section-4.2
    #[test]
    fn async_decoder_drops_pre_skip() -> Result<()> {
        assert_pre_skip_removed(decode_async)
    }

    #[test]
    fn opus_tags() -> Result<()> {
        let tags = [("TITLE", "Hello"), ("ARTIST", "Kyutai")];
        let encoder = Encoder::new_with_tags(24000, &tags)?;
        let mut reader = ogg::PacketReader::new(std::io::Cursor::new(encoder.header_data()));
        let head = reader.read_packet_expected()?;
        assert!(head.data.starts_with(b"OpusHead"));
        let packet = reader.read_packet_expected()?.data;
        let mut expected = b"OpusTags".to_vec();
        expected.extend_from_slice(&11u32.to_le_bytes());
        expected.extend_from_slice(b"KyutaiMoshi");
        expected.extend_from_slice(&2u32.to_le_bytes());
        expected.extend_from_slice(&11u32.to_le_bytes());
        expected.extend_from_slice(b"TITLE=Hello");
        expected.extend_from_slice(&13u32.to_le_bytes());
        expected.extend_from_slice(b"ARTIST=Kyutai");
        assert_eq!(packet, expected);
        // Without tags, the comment header is left empty.
        let encoder = Encoder::new(24000)?;
        let mut reader = ogg::PacketReader::new(std::io::Cursor::new(encoder.header_data()));
        reader.read_packet_expected()?;
        assert_eq!(reader.read_packet_expected()?.data.len(), 8 + 4 + 11 + 4);
        Ok(())
    }
}
