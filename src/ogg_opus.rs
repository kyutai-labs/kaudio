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

/// The pre-skip to write in the ID header for an encoder whose algorithmic delay is `lookahead`
/// samples at `sample_rate`.
///
/// RFC 7845 section 4.2 and section 5.1 ("Pre-skip"): pre-skip is the number of samples the
/// decoder must discard, always counted at 48 kHz whatever the input rate. Rounding up errs on
/// dropping a fraction of a sample of real audio rather than keeping encoder padding.
fn pre_skip_48k(lookahead: i32, sample_rate: usize) -> Result<u16> {
    let pre_skip = usize::try_from(lookahead)
        .ok()
        .and_then(|l| (l * 48_000).div_ceil(sample_rate).try_into().ok());
    match pre_skip {
        Some(pre_skip) => Ok(pre_skip),
        None => {
            crate::bail!("opus lookahead {lookahead} at {sample_rate} Hz does not fit pre-skip")
        }
    }
}

fn write_opus_header<W: std::io::Write>(w: &mut W, pre_skip: u16) -> std::io::Result<()> {
    use byteorder::WriteBytesExt;

    // https://wiki.xiph.org/OggOpus#ID_Header
    w.write_all(b"OpusHead")?;
    w.write_u8(1)?; // version
    w.write_u8(1)?; // channel count
    w.write_u16::<byteorder::LittleEndian>(pre_skip)?; // pre-skip, in 48 kHz samples (RFC 7845 sections 4.2 and 5.1)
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
        let mut encoder = opus2::Encoder::new(
            sample_rate as u32,
            opus2::Channels::Mono,
            opus2::Application::Voip,
        )?;
        let all_data = Vec::new();
        let mut pw = ogg::PacketWriter::new(all_data);
        let mut head = Vec::new();
        let pre_skip = pre_skip_48k(encoder.get_lookahead()?, sample_rate)?;
        write_opus_header(&mut head, pre_skip)?;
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

pub struct AsyncDecoder {
    pr_ogg: ogg::reading::async_api::PacketReader<tokio::io::DuplexStream>,
    decoder: opus2::Decoder,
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
        let s = Self { pr_ogg, decoder, pcm_buf, size_in_buf: 0, flush_every_n_samples };
        Ok((s, tx_sync))
    }

    pub async fn read(&mut self) -> Result<Option<&[f32]>> {
        use futures_util::StreamExt;

        loop {
            let packet = match self.pr_ogg.next().await {
                None => return Ok(None),
                Some(v) => v?,
            };
            if packet.data.starts_with(b"OpusHead") || packet.data.starts_with(b"OpusTags") {
                continue;
            }
            let read_size = self.decoder.decode_float(
                &packet.data,
                &mut self.pcm_buf[self.size_in_buf..],
                /* Forward Error Correction */ false,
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
    pcm_buf: Vec<f32>,
    size_in_buf: usize,
    flush_every_n_samples: usize,
}

impl Decoder {
    pub fn new(sample_rate: usize, flush_every_n_samples: usize) -> Result<Self> {
        let pcm_buf = vec![0f32; flush_every_n_samples + sample_rate * 5];
        let pr_ogg = crate::ogg_pager::PacketReader::new();
        let decoder = opus2::Decoder::new(sample_rate as u32, opus2::Channels::Mono)?;
        let s = Self { pr_ogg, decoder, pcm_buf, size_in_buf: 0, flush_every_n_samples };
        Ok(s)
    }

    pub fn decode(&mut self, data: &[u8]) -> Result<Option<&[f32]>> {
        self.pr_ogg.append_bytes(data);
        while let Some(packet) = self.pr_ogg.next()? {
            if packet.starts_with(b"OpusHead") || packet.starts_with(b"OpusTags") {
                continue;
            }
            let read_size = self.decoder.decode_float(
                &packet,
                &mut self.pcm_buf[self.size_in_buf..],
                /* Forward Error Correction */ false,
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
    use std::io::Cursor;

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

    // Every sample rate libopus accepts for encoding.
    const SAMPLE_RATES: [usize; 5] = [8_000, 12_000, 16_000, 24_000, 48_000];

    // The pre-skip in the ID header is the delay of the encoder that produced the stream, at 48
    // kHz (RFC 7845 sections 4.2 and 5.1). Players drop exactly pre-skip samples from the start:
    // too few leaves encoder padding at the start of the audio, too many cuts real audio and
    // shifts it against anything it must stay in sync with.
    // https://www.rfc-editor.org/info/rfc7845/#section-4.2
    #[test]
    fn pre_skip_is_encoder_delay() -> Result<()> {
        for sample_rate in SAMPLE_RATES {
            let encoder = Encoder::new(sample_rate)?;
            let mut reader = ogg::PacketReader::new(Cursor::new(encoder.header_data()));
            let head = OpusHead::from_slice(&reader.read_packet_expected()?.data)?;
            let mut encoder = opus2::Encoder::new(
                sample_rate as u32,
                opus2::Channels::Mono,
                opus2::Application::Voip,
            )?;
            let lookahead = encoder.get_lookahead()? as u32;
            assert_eq!(48_000 % sample_rate, 0, "{sample_rate} Hz does not divide 48 kHz");
            let expected = lookahead * (48_000 / sample_rate as u32);

            assert!(expected > 0, "{sample_rate} Hz");
            assert_eq!(u32::from(head.pre_skip), expected, "{sample_rate} Hz");
        }
        Ok(())
    }

    // Decoding a stream and dropping pre-skip samples, as a player does, gives back the input
    // aligned with the original timeline: an impulse comes out where it went in. This is the
    // property pre-skip exists for (RFC 7845 section 4.2), checked end to end at every rate.
    #[test]
    fn pre_skip_aligns_decoded_audio_with_input() -> Result<()> {
        const IMPULSE_AT: usize = 5 * OPUS_ENCODER_FRAME_SIZE + 123;
        for sample_rate in SAMPLE_RATES {
            let mut pcm = vec![0f32; 10 * OPUS_ENCODER_FRAME_SIZE];
            pcm[IMPULSE_AT] = 0.9;
            let mut encoder = Encoder::new(sample_rate)?;
            let mut stream = encoder.header_data().to_vec();
            stream.extend(encoder.encode_page(&pcm)?);

            let mut reader = ogg::PacketReader::new(Cursor::new(stream));
            let head = OpusHead::from_slice(&reader.read_packet_expected()?.data)?;
            reader.read_packet_expected()?; // OpusTags
            let mut decoder = opus2::Decoder::new(sample_rate as u32, opus2::Channels::Mono)?;
            let mut decoded = Vec::new();
            let mut buf = vec![0f32; 5760];
            while let Some(packet) = reader.read_packet()? {
                let n = decoder.decode_float(&packet.data, &mut buf, false)?;
                decoded.extend_from_slice(&buf[..n]);
            }

            let skip = usize::from(head.pre_skip) * sample_rate / 48_000;
            let peak = decoded[skip..]
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                .map(|(i, _)| i)
                .unwrap();
            // Opus is lossy: the impulse is smeared over neighbouring samples, and at 48 kHz the
            // largest decoded sample lands one before the input one. The exact pre-skip value is
            // checked by `pre_skip_is_encoder_delay`; this test catches misalignment, not rounding.
            assert!(peak.abs_diff(IMPULSE_AT) <= 1, "{sample_rate} Hz: impulse at {peak}");
        }
        Ok(())
    }

    #[test]
    fn opus_tags() -> Result<()> {
        let tags = [("TITLE", "Hello"), ("ARTIST", "Kyutai")];
        let encoder = Encoder::new_with_tags(24000, &tags)?;
        let mut reader = ogg::PacketReader::new(Cursor::new(encoder.header_data()));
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
        let mut reader = ogg::PacketReader::new(Cursor::new(encoder.header_data()));
        reader.read_packet_expected()?;
        assert_eq!(reader.read_packet_expected()?.data.len(), 8 + 4 + 11 + 4);
        Ok(())
    }
}
