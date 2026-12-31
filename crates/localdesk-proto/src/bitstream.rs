//! Annex-B access units shared by capture, WebCodecs and native clients.
use crate::{VideoCodec, VideoFrameHeader};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum BitstreamError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("unsupported NAL length size {0}")]
    LengthSize(usize),
    #[error("NAL unit exceeds {0}-byte length prefix")]
    NalTooLarge(usize),
}
type Result<T> = std::result::Result<T, BitstreamError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NalRef<'a> {
    pub nal_type: u8,
    pub data: &'a [u8],
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ParameterSets<'a> {
    pub vps: Option<&'a [u8]>,
    pub sps: Option<&'a [u8]>,
    pub pps: Option<&'a [u8]>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OwnedParameterSets {
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

impl From<ParameterSets<'_>> for OwnedParameterSets {
    fn from(p: ParameterSets<'_>) -> Self {
        Self {
            vps: p.vps.map(Vec::from),
            sps: p.sps.map(Vec::from),
            pps: p.pps.map(Vec::from),
        }
    }
}

#[derive(Debug)]
pub struct AnnexBFrame<'a> {
    codec: VideoCodec,
    nals: Vec<NalRef<'a>>,
    sets: ParameterSets<'a>,
    key: bool,
    len: usize,
}
impl<'a> AnnexBFrame<'a> {
    pub fn parse(payload: &'a [u8], codec: VideoCodec) -> Self {
        let mut frame = Self {
            codec,
            nals: Vec::new(),
            sets: ParameterSets::default(),
            key: false,
            len: payload.len(),
        };
        let mut start = None;
        let mut candidate = |pos: usize| {
            if pos >= 2 && payload[pos-2..pos] == [0, 0] {
                if let Some(begin) = start {
                    frame.push(trim_padding(&payload[begin..pos]));
                }
                start = Some(pos + 1);
            }
        };
        for_each_one(payload, &mut candidate);
        if let Some(begin) = start {
            frame.push(trim_padding(&payload[begin..]));
        }
        frame
    }
    fn push(&mut self, data: &'a [u8]) {
        let Some(&first) = data.first() else { return };
        let nal_type = match self.codec {
            VideoCodec::H264 => first & 31,
            VideoCodec::Hevc => (first >> 1) & 63,
        };
        self.nals.push(NalRef { nal_type, data });
        match (self.codec, nal_type) {
            (VideoCodec::H264, 5) | (VideoCodec::Hevc, 16..=21) => self.key = true,
            (VideoCodec::H264, 7) | (VideoCodec::Hevc, 33) => {
                self.sets.sps.get_or_insert(data);
            }
            (VideoCodec::H264, 8) | (VideoCodec::Hevc, 34) => {
                self.sets.pps.get_or_insert(data);
            }
            (VideoCodec::Hevc, 32) => {
                self.sets.vps.get_or_insert(data);
            }
            _ => {}
        }
    }
    pub fn nals(&self) -> &[NalRef<'a>] {
        &self.nals
    }
    pub fn is_keyframe(&self) -> bool {
        self.key
    }
    pub fn parameter_sets(&self) -> ParameterSets<'a> {
        self.sets
    }
    pub fn has_inline_parameter_sets(&self) -> bool {
        self.sets.sps.is_some()
            && self.sets.pps.is_some()
            && (self.codec == VideoCodec::H264 || self.sets.vps.is_some())
    }
    pub fn to_length_prefixed(
        &self,
        strip_parameter_sets: bool,
        length_size: usize,
    ) -> Result<Vec<u8>> {
        if !matches!(length_size, 1 | 2 | 4) {
            return Err(BitstreamError::LengthSize(length_size));
        }
        let mut out = Vec::with_capacity(self.len);
        for nal in &self.nals {
            if strip_parameter_sets
                && matches!(
                    (self.codec, nal.nal_type),
                    (VideoCodec::H264, 7 | 8) | (VideoCodec::Hevc, 32..=34)
                )
            {
                continue;
            }
            let len = nal.data.len() as u64;
            if len >= 1u64 << (8 * length_size) {
                return Err(BitstreamError::NalTooLarge(length_size));
            }
            out.extend_from_slice(&len.to_be_bytes()[8 - length_size..]);
            out.extend_from_slice(nal.data);
        }
        Ok(out)
    }
}
pub fn scan_annex_b(payload: &[u8], codec: VideoCodec) -> Vec<NalRef<'_>> {
    AnnexBFrame::parse(payload, codec).nals
}
pub fn find_parameter_sets(payload: &[u8], codec: VideoCodec) -> ParameterSets<'_> {
    AnnexBFrame::parse(payload, codec).sets
}
pub fn is_keyframe(payload: &[u8], codec: VideoCodec) -> bool {
    AnnexBFrame::parse(payload, codec).key
}
pub fn has_inline_parameter_sets(payload: &[u8], codec: VideoCodec) -> bool {
    AnnexBFrame::parse(payload, codec).has_inline_parameter_sets()
}
pub fn annex_b_to_length_prefixed(
    payload: &[u8],
    codec: VideoCodec,
    strip_parameter_sets: bool,
    length_size: usize,
) -> Result<Vec<u8>> {
    AnnexBFrame::parse(payload, codec).to_length_prefixed(strip_parameter_sets, length_size)
}

fn avc_extension(data: &[u8]) -> Result<[u8; 4]> {
    let rbsp = rbsp_from_nal(data);
    let mut bits = BitReader::new(&rbsp);
    bits.read_ue()?;
    let chroma = bits.read_ue()?;
    if chroma == 3 {
        bits.read_bit()?;
    }
    let luma = bits.read_ue()?;
    let color = bits.read_ue()?;
    if chroma > 3 || luma > 6 || color > 6 {
        return Err(BitstreamError::Invalid("invalid AVC sampling or depth"));
    }
    Ok([
        0xfc | chroma as u8,
        0xf8 | luma as u8,
        0xf8 | color as u8,
        0,
    ])
}
pub fn codec_string_from_h264_sps(sps: &[u8]) -> Result<String> {
    if sps.len() < 4 || sps[0] & 0x1f != 7 {
        return Err(BitstreamError::Invalid(
            "SPS is truncated or has an invalid NAL type",
        ));
    }
    Ok(format!("avc1.{:02x}{:02x}{:02x}", sps[1], sps[2], sps[3]))
}

pub fn build_avcc_description(sps: &[u8], pps: &[u8]) -> Result<Vec<u8>> {
    if sps.len() < 4 || sps[0] & 0x1f != 7 || pps.is_empty() || pps[0] & 0x1f != 8 {
        return Err(BitstreamError::Invalid("invalid SPS/PPS"));
    }
    if sps.len() > u16::MAX as usize || pps.len() > u16::MAX as usize {
        return Err(BitstreamError::Invalid("SPS/PPS is too large"));
    }
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    // configurationVersion=1, AVCProfileIndication/constraint/level from SPS,
    // lengthSizeMinusOne=3, numOfSPS=1, SPS, numOfPPS=1, PPS.
    out.extend_from_slice(&[1, sps[1], sps[2], sps[3], 0xff, 0xe1]);
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    // ISO/IEC 14496-15 §5.3.3.1.2: High profiles carry the optional chroma/bit-depth
    // extension. ffmpeg writes 4:2:0 + 8-bit + no SPS-ext bytes (fd f8 f8 00).
    if matches!(sps[1], 100 | 110 | 122 | 144 | 244) {
        if sps.len() < 6 {
            return Err(BitstreamError::Invalid("truncated high-profile SPS extension"));
        }
        let extension = avc_extension(&sps[4..])?;
        out.extend_from_slice(&extension);
    }
    Ok(out)
}

fn trim_padding(mut bytes: &[u8]) -> &[u8] {
    while let Some(rest) = bytes.strip_suffix(&[0]) {
        bytes = rest;
    }
    bytes
}

// SWAR zero-byte test on eight independent XORs. Borrow carries can mark
// additional bytes, so verify candidates before passing them to the parser.
fn scan_words(bytes: &[u8], needle: u8, mut hit: impl FnMut(usize)) {
    let (words, tail) = bytes.as_chunks::<8>();
    const ONES: u64 = 0x0101_0101_0101_0101;
    let pattern = u64::from(needle) * ONES;
    for (i, word) in words.iter().enumerate() {
        let x = u64::from_le_bytes(*word) ^ pattern;
        let mut mask = x.wrapping_sub(ONES) & !x & (ONES << 7);
        while mask != 0 {
            let j = mask.trailing_zeros() as usize / 8;
            if word[j] == needle {
                hit(i * 8 + j);
            }
            mask &= mask - 1;
        }
    }
    for (j, &b) in tail.iter().enumerate() {
        if b == needle {
            hit(words.len() * 8 + j);
        }
    }
}

fn for_each_one(bytes: &[u8], hit: &mut impl FnMut(usize)) {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: checked CPU feature, loads only from complete arrays.
        return unsafe { scan_avx2(bytes, hit) };
    }
    scan_words(bytes, 1, hit);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_avx2(bytes: &[u8], hit: &mut impl FnMut(usize)) {
    use std::arch::x86_64::*;
    let (blocks, tail) = bytes.as_chunks::<32>();
    let ones = _mm256_set1_epi8(1);
    let mut carry = 0u64;
    for (i, block) in blocks.iter().enumerate() {
        let v = unsafe { _mm256_loadu_si256(block.as_ptr().cast()) };
        // Carry two leading zero bits across vector boundaries. Filter
        // 00 00 01 in parallel before visiting individual delimiter positions.
        let zero = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, _mm256_setzero_si256())) as u32;
        let zeros = (u64::from(zero) << 2) | carry;
        carry = zeros >> 32;
        let mut mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, ones)) as u32
            & (zeros & (zeros >> 1)) as u32;
        while mask != 0 {
            hit(i * 32 + mask.trailing_zeros() as usize);
            mask &= mask - 1;
        }
    }
    scan_words(tail, 1, |p| hit(blocks.len() * 32 + p));
}

fn rbsp_from_nal(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut start = 0;
    scan_words(nal, 3, |i| {
        if i >= start + 2 && nal[i - 2..i] == [0, 0] {
            out.extend_from_slice(&nal[start..i]);
            start = i + 1;
        }
    });
    out.extend_from_slice(&nal[start..]);
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }
    fn read_bit(&mut self) -> Result<u32> {
        let byte = *self
            .data
            .get(self.bit / 8)
            .ok_or(BitstreamError::Invalid("truncated SPS bitstream"))?;
        let value = u32::from((byte >> (7 - (self.bit % 8))) & 1);
        self.bit += 1;
        Ok(value)
    }
    fn read_ue(&mut self) -> Result<u32> {
        let mut leading = 0u32;
        while self.read_bit()? == 0 {
            leading += 1;
            if leading > 31 {
                return Err(BitstreamError::Invalid("invalid Exp-Golomb code in SPS"));
            }
        }
        let mut value = 0u32;
        for _ in 0..leading {
            value = (value << 1) | self.read_bit()?;
        }
        Ok((1u32 << leading) - 1 + value)
    }
}

pub struct HevcSpsInfo {
    pub profile_space: u8,
    pub tier_flag: bool,
    pub profile_idc: u8,
    pub compatibility_flags: [u8; 4],
    pub constraint_flags: [u8; 6],
    pub level_idc: u8,
    pub chroma_format_idc: u8,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub temporal_layers: u8,
    pub temporal_id_nested: bool,
}

pub fn parse_hevc_sps(sps: &[u8]) -> Result<HevcSpsInfo> {
    let rbsp = rbsp_from_nal(sps);
    if rbsp.len() < 16 || (rbsp[0] >> 1) & 0x3f != 33 {
        return Err(BitstreamError::Invalid(
            "SPS is truncated or has an invalid HEVC NAL type",
        ));
    }
    let profile_byte = rbsp[3];
    let mut compatibility_flags = [0u8; 4];
    compatibility_flags.copy_from_slice(&rbsp[4..8]);
    let mut constraint_flags = [0u8; 6];
    constraint_flags.copy_from_slice(&rbsp[8..14]);
    let level_idc = rbsp[14];
    let layers = (rbsp[2] >> 1) & 7;
    if layers > 6 {
        return Err(BitstreamError::Invalid("invalid HEVC layer count"));
    }
    // profile_tier_level: the flags and reserved bits occupy two whole bytes
    // when sub-layers are present. Each optional profile is 88 bits.
    let mut offset = 15;
    if layers > 0 {
        let flags = u16::from_be_bytes([rbsp[15], *rbsp.get(16)
            .ok_or(BitstreamError::Invalid("truncated sub-layer flags"))?]);
        offset += 2;
        for layer in 0..layers {
            let pair = flags >> (14 - 2 * layer);
            offset += 11 * usize::from(pair & 2 != 0) + usize::from(pair & 1 != 0);
        }
    }
    let tail = rbsp.get(offset..).ok_or(BitstreamError::Invalid("truncated HEVC sub-layer"))?;
    let mut reader = BitReader::new(tail);
    let _sps_seq_parameter_set_id = reader.read_ue()?;
    let chroma = reader.read_ue()?;
    if chroma > 3 {
        return Err(BitstreamError::Invalid("invalid HEVC chroma format"));
    }
    if chroma == 3 {
        reader.read_bit()?;
    }
    let _width = reader.read_ue()?;
    let _height = reader.read_ue()?;
    if reader.read_bit()? != 0 {
        for _ in 0..4 {
            reader.read_ue()?;
        }
    }
    let luma = reader.read_ue()?;
    let color = reader.read_ue()?;
    if luma > 6 || color > 6 {
        return Err(BitstreamError::Invalid("invalid HEVC bit depth"));
    }
    let chroma_format_idc = chroma as u8;
    Ok(HevcSpsInfo {
        profile_space: profile_byte >> 6,
        tier_flag: profile_byte & 0x20 != 0,
        profile_idc: profile_byte & 0x1f,
        compatibility_flags,
        constraint_flags,
        level_idc,
        chroma_format_idc,
        bit_depth_luma_minus8: luma as u8,
        bit_depth_chroma_minus8: color as u8,
        temporal_layers: layers + 1,
        temporal_id_nested: rbsp[2] & 1 != 0,
    })
}

pub fn build_hvcc_description(vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<Vec<u8>> {
    if vps.len() < 2 || (vps[0] >> 1) & 0x3f != 32 {
        return Err(BitstreamError::Invalid("invalid HEVC VPS"));
    }
    if pps.len() < 2 || (pps[0] >> 1) & 0x3f != 34 {
        return Err(BitstreamError::Invalid("invalid HEVC PPS"));
    }
    let info = parse_hevc_sps(sps)?;
    let profile_byte =
        (info.profile_space << 6) | (u8::from(info.tier_flag) << 5) | (info.profile_idc & 0x1f);
    let mut out = Vec::with_capacity(23 + vps.len() + sps.len() + pps.len() + 15);
    out.push(1); // configurationVersion
    out.push(profile_byte);
    out.extend_from_slice(&info.compatibility_flags);
    out.extend_from_slice(&info.constraint_flags);
    out.push(info.level_idc);
    out.extend_from_slice(&0xF000u16.to_be_bytes()); // min_spatial_segmentation_idc = 0
    out.push(0xFC); // parallelismType = 0
    out.push(0xFC | (info.chroma_format_idc & 0x03));
    out.push(0xf8 | info.bit_depth_luma_minus8);
    out.push(0xf8 | info.bit_depth_chroma_minus8);
    out.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate
    out.push((info.temporal_layers << 3) | (u8::from(info.temporal_id_nested) << 2) | 3);
    out.push(3); // numOfArrays: VPS, SPS, PPS
    for (nal_type, nal) in [(32u8, vps), (33, sps), (34, pps)] {
        if nal.len() > u16::MAX as usize {
            return Err(BitstreamError::Invalid("HEVC parameter set is too large"));
        }
        // array_completeness=1 | reserved=0 | nal_unit_type
        out.push(0x80 | nal_type);
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        out.extend_from_slice(nal);
    }
    Ok(out)
}

/// RFC 6381 style codec string. Mobile decoders (VideoToolbox/MediaCodec) key off
/// parameter sets / MIME rather than this string; it is informational for logs.
pub fn codec_string_from_hevc_sps(sps: &[u8]) -> Result<String> {
    let info = parse_hevc_sps(sps)?;
    let space = match info.profile_space {
        0 => "",
        1 => "A",
        2 => "B",
        _ => "C",
    };
    let reversed = u32::from_be_bytes(info.compatibility_flags).reverse_bits();
    let tier = if info.tier_flag { 'H' } else { 'L' };
    let mut out = format!(
        "hvc1.{space}{}.{:x}.{tier}{}",
        info.profile_idc, reversed, info.level_idc
    );
    let last_nonzero = info
        .constraint_flags
        .iter()
        .rposition(|&b| b != 0)
        .map(|i| i + 1)
        .unwrap_or(0);
    for &byte in &info.constraint_flags[..last_nonzero] {
        out.push_str(&format!(".{byte:02X}"));
    }
    Ok(out)
}

#[derive(Debug, Clone, Default)]
pub struct FrameGate {
    config: Option<(VideoCodec, u32, u32, OwnedParameterSets)>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum GateOutput {
    Config {
        codec_string: String,
        description: Vec<u8>,
    },
    Frame,
}
impl FrameGate {
    pub fn reset(&mut self) {
        self.config = None;
    }
    pub fn awaiting_keyframe(&self) -> bool {
        self.config.is_none()
    }
    pub fn accept(
        &mut self,
        frame: &AnnexBFrame<'_>,
        header: &VideoFrameHeader,
    ) -> Result<Option<GateOutput>> {
        let sets = frame.parameter_sets();
        let same_size = self
            .config
            .as_ref()
            .is_some_and(|(c, w, h, _)| (*c, *w, *h) == (frame.codec, header.width, header.height));
        if frame.nals.is_empty()
            || header.codec != frame.codec
            || header.is_keyframe != frame.key
            || (!frame.key && (!same_size || sets != ParameterSets::default()))
            || (frame.key && !frame.has_inline_parameter_sets())
        {
            self.reset();
            return Ok(None);
        }
        if !frame.key {
            return Ok(Some(GateOutput::Frame));
        }
        let config = (
            frame.codec,
            header.width,
            header.height,
            OwnedParameterSets::from(sets),
        );
        if self.config.as_ref() == Some(&config) {
            return Ok(Some(GateOutput::Frame));
        }
        self.reset();
        let (codec_string, description) = match (frame.codec, sets.vps, sets.sps, sets.pps) {
            (VideoCodec::H264, _, Some(s), Some(p)) => (
                codec_string_from_h264_sps(s)?,
                build_avcc_description(s, p)?,
            ),
            (VideoCodec::Hevc, Some(v), Some(s), Some(p)) => (
                codec_string_from_hevc_sps(s)?,
                build_hvcc_description(v, s, p)?,
            ),
            _ => return Ok(None),
        };
        self.config = Some(config);
        Ok(Some(GateOutput::Config {
            codec_string,
            description,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use VideoCodec::*;
    #[test]
    fn mobile_contract() {
        let caps = crate::ClientCapabilities::mobile();
        assert_eq!(
            caps.preferred_profiles,
            [crate::StreamProfile {
                codec: H264,
                chroma: crate::ChromaFormat::Yuv420
            }]
        );
        assert!(!caps.video_disabled && !caps.allow_intra_refresh && caps.require_inline_headers);
        assert_eq!(caps.role, crate::SessionRole::Control);
        assert!(caps.audio_codecs.is_empty());
        assert_eq!(
            (caps.max_width, caps.max_height, caps.max_fps),
            (None, None, None)
        );
    }
    #[test]
    fn avcc_profiles() -> Result<()> {
        for profile in [66, 77, 100, 110, 122, 144] {
            let sps = [103, profile, 0, 42, 0x90, 0xd8];
            let desc = build_avcc_description(&sps, &[104, 1])?;
            let mut expected = vec![1, profile, 0, 42, 255, 225, 0, 6];
            expected.extend(sps);
            expected.extend([1, 0, 2, 104, 1]);
            if profile >= 100 {
                expected.extend([255, 250, 250, 0]);
            }
            assert_eq!(desc, expected);
        }
        // ue(0), ue(3), separate_colour_plane=0, ue(2), ue(2)
        assert!(
            build_avcc_description(&[103, 122, 0, 42, 0x90, 0xd8], &[104, 1])?
                .ends_with(&[255, 250, 250, 0])
        );
        assert!(build_avcc_description(&[103, 100], &[104]).is_err());
        assert!(build_avcc_description(&[103, 100, 0, 42], &[104, 1]).is_err());
        assert!(build_avcc_description(&[103, 100, 0, 42, 0xac], &[104, 1]).is_err());
        assert!(build_avcc_description(&[104, 100, 0, 42], &[104]).is_err());
        assert!(codec_string_from_h264_sps(&[103, 100]).is_err());
        assert_eq!(
            codec_string_from_h264_sps(&[103, 100, 0, 31])?,
            "avc1.64001f"
        );
        Ok(())
    }
    #[test]
    fn mixed_slices() -> Result<()> {
        let data = [
            0, 0, 0, 1, 103, 100, 0, 42, 0xac, 0xd9, 0, 0, 1, 104, 1, 0, 0, 0, 1, 101, 2, 3, 0, 0, 1, 101, 4,
        ];
        let f = AnnexBFrame::parse(&data, H264);
        assert!(f.is_keyframe() && f.has_inline_parameter_sets());
        assert_eq!(
            f.nals().iter().map(|n| n.nal_type).collect::<Vec<_>>(),
            [7, 8, 5, 5]
        );
        assert_eq!(
            f.to_length_prefixed(true, 4)?,
            [0, 0, 0, 3, 101, 2, 3, 0, 0, 0, 2, 101, 4]
        );
        assert!(f.to_length_prefixed(true, 3).is_err());
        let ir = [0, 0, 0, 1, 65, 2, 0, 0, 1, 65, 3, 4, 0, 0, 1, 65, 5];
        assert_eq!(scan_annex_b(&ir, H264).len(), 3);
        assert_eq!(
            annex_b_to_length_prefixed(&ir, H264, false, 4)?,
            [0, 0, 0, 2, 65, 2, 0, 0, 0, 3, 65, 3, 4, 0, 0, 0, 2, 65, 5]
        );
        Ok(())
    }
    #[test]
    fn hvcc_reference() -> Result<()> {
        for t in 15..=22 {
            assert_eq!(
                is_keyframe(&[0, 0, 1, t << 1, 1], Hevc),
                (16..=21).contains(&t)
            );
        }
        assert!(parse_hevc_sps(&[66, 1]).is_err());
        let expected: [u8; 111] = [
            1, 1, 96, 0, 0, 0, 144, 0, 0, 0, 0, 0, 123, 240, 0, 252, 253, 248, 248, 0, 0, 15, 3,
            160, 0, 1, 0, 24, 64, 1, 12, 1, 255, 255, 1, 96, 0, 0, 3, 0, 144, 0, 0, 3, 0, 0, 3, 0,
            123, 149, 152, 9, 161, 0, 1, 0, 42, 66, 1, 1, 1, 96, 0, 0, 3, 0, 144, 0, 0, 3, 0, 0, 3,
            0, 123, 160, 3, 192, 128, 16, 229, 150, 86, 105, 36, 202, 240, 22, 128, 128, 0, 0, 3,
            0, 128, 0, 0, 30, 4, 162, 0, 1, 0, 7, 68, 1, 193, 114, 180, 98, 64,
        ];
        let sps = &expected[57..99];
        assert_eq!(codec_string_from_hevc_sps(sps)?, "hvc1.1.6.L123.90");
        assert_eq!(
            build_hvcc_description(&expected[28..52], sps, &expected[104..])?,
            expected
        );
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn ce_annex_padding() {
    let input = [0,0,1,103,0,0,3,2,0,0,0,0,1,101,0,0];
    let nals = scan_annex_b(&input, VideoCodec::H264);
    assert_eq!(nals[0].data, [103,0,0,3,2]);
    assert_eq!(nals[1].data, [101]);
}

#[cfg(test)]
#[test]
fn ce_profile_244() {
    assert!(build_avcc_description(&[103,244,0,42,0x90,0xd8], &[104,1])
        .is_ok_and(|d| d.ends_with(&[255,250,250,0])));
}

#[cfg(test)]
#[test]
fn ce_temporal_layers() {
    let mut sps = vec![66,1,2];
    sps.extend([1;12]);
    sps.extend([0xc0,0]);
    sps.extend([1;12]);
    // id 0, chroma 1, width/height 1, no crop, depth offsets 2/2.
    sps.extend([0b10100100,0b10001101,0b10000000]);
    assert!(build_hvcc_description(&[64,1], &sps, &[68,1])
        .is_ok_and(|d| d[16..22] == [253,250,250,0,0,19]));
    assert!(parse_hevc_sps(&sps[..20]).is_err());
}

#[cfg(test)]
#[test]
fn pbt_annex_padding() {
    crate::pbt::check(|c| {
        let mut data = vec![0, 0, 1, 103];
        data.extend(std::iter::repeat_n(6, c.at(0) as usize % 64));
        data.extend([0, 0, 3, 1]);
        let end = data.len();
        data.extend(std::iter::repeat_n(0, 2 + c.at(1) as usize % 16));
        data.extend([1, 101, 4]);
        data.extend(std::iter::repeat_n(0, c.at(2) as usize % 13));
        let parsed = AnnexBFrame::parse(&data, VideoCodec::H264);
        assert_eq!(parsed.nals().len(), 2);
        assert_eq!(parsed.nals()[0].data, &data[3..end]);
        assert_eq!(parsed.nals()[1].data, [101, 4]);
        let mut input = c.bytes();
        input.extend([0, 0, 3, 3, 0, 0, 3, 1]);
        let mut expected = Vec::new();
        let mut zeros = 0;
        for &x in &input {
            if zeros < 2 || x != 3 {
                expected.push(x);
            }
            zeros = if x == 0 { zeros + 1 } else { 0 };
        }
        assert_eq!(rbsp_from_nal(&input), expected);
        let mut swar = vec![];
        scan_words(&input, 1, |i| swar.push(i));
        assert_eq!(
            swar,
            input
                .iter()
                .enumerate()
                .filter_map(|(i, &x)| (x == 1).then_some(i))
                .collect::<Vec<_>>()
        );
    });
}

#[cfg(test)]
#[test]
fn pbt_profile_244() {
    crate::pbt::check(|c| {
        let mut sps = vec![103, 244, c.at(0) as u8, c.at(1) as u8, 0x90, 0xd8];
        sps.extend(c.bytes());
        let description = build_avcc_description(&sps, &[104, 1]).unwrap();
        assert!(description.ends_with(&[255, 250, 250, 0]));
    });
}

#[cfg(test)]
#[test]
fn pbt_hevc_layers() {
    crate::pbt::check(|c| {
        let count = 1 + (c.at(0) % 6) as u8;
        let nested = c.at(1) as u8 & 1;
        let flags = (c.at(2) as u16) & (u16::MAX << (16 - 2 * count));
        let mut sps = vec![66, 1, (count << 1) | nested];
        sps.extend([1; 12]);
        sps.extend(flags.to_be_bytes());
        for i in 0..count {
            let f = flags >> (14 - 2 * i);
            if f & 2 != 0 {
                sps.extend([1; 11]);
            }
            if f & 1 != 0 {
                sps.push(42);
            }
        }
        let l = c.at(3) % 7;
        let b = c.at(4) % 7;
        let ue = |v: u64| {
            let x = format!("{:b}", v + 1);
            format!("{}{}", "0".repeat(x.len() - 1), x)
        };
        let mut bits = format!("1{}0{}{}11111{}{}1", ue(3), ue(1), ue(1), ue(l), ue(b));
        // SPS id=0, chroma=3, separate plane=0, 1x1, crop present with four zero offsets.

        while bits.len() % 8 != 0 {
            bits.push('0');
        }
        for byte in bits.as_bytes().chunks(8) {
            sps.push(byte.iter().fold(0, |a, v| a * 2 + (v - b'0')));
        }
        let d = build_hvcc_description(&[64, 1], &sps, &[68, 1]).unwrap();
        assert_eq!(&d[16..19], &[255, 248 + l as u8, 248 + b as u8]);
        assert_eq!(d[21], ((count + 1) << 3) | (nested << 2) | 3);
    });
}
