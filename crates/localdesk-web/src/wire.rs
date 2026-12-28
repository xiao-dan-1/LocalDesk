use crate::h264::{annex_b_to_avcc, build_avcc_description, codec_string_from_sps, find_parameter_sets, has_idr, has_inline_parameter_sets};
use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use localdesk_core::EncodedPacket;
use localdesk_proto::{ChromaFormat, VideoCodec};
use serde::Serialize;

pub const WIRE_HEADER_LEN: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireHeader {
    pub codec: VideoCodec,
    pub chroma: ChromaFormat,
    pub is_keyframe: bool,
    pub is_avcc: bool,
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub capture_us: u64,
}

impl WireHeader {
    pub fn encode(self, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(WIRE_HEADER_LEN + payload.len());
        out.extend_from_slice(b"LD");
        out.push(1);
        out.push(match self.codec { VideoCodec::H264 => 0, VideoCodec::Hevc => 1 });
        out.push(match self.chroma { ChromaFormat::Yuv420 => 0, ChromaFormat::Yuv444 => 1 });
        out.push(u8::from(self.is_keyframe) | (u8::from(self.is_avcc) << 1));
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.capture_us.to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<(Self, &[u8])> {
        if bytes.len() < WIRE_HEADER_LEN || &bytes[..2] != b"LD" || bytes[2] != 1 {
            bail!("invalid LocalDesk wire header")
        }
        let codec = match bytes[3] { 0 => VideoCodec::H264, 1 => VideoCodec::Hevc, _ => bail!("invalid codec") };
        let chroma = match bytes[4] { 0 => ChromaFormat::Yuv420, 1 => ChromaFormat::Yuv444, _ => bail!("invalid chroma") };
        if bytes[5] & !3 != 0 || bytes[6] != 0 || bytes[7] != 0 {
            bail!("invalid flags or reserved bytes")
        }
        Ok((Self { codec, chroma, is_keyframe: bytes[5] & 1 != 0, is_avcc: bytes[5] & 2 != 0,
            seq: u64::from_le_bytes(bytes[8..16].try_into()?), width: u32::from_le_bytes(bytes[16..20].try_into()?),
            height: u32::from_le_bytes(bytes[20..24].try_into()?), capture_us: u64::from_le_bytes(bytes[24..32].try_into()?) }, &bytes[32..]))
    }
}

pub fn wire_packet(packet: &EncodedPacket, avcc: bool) -> Result<Vec<u8>> {
    let payload = packet.payload.as_ref();
    let converted;
    let body = if avcc { converted = annex_b_to_avcc(payload, false); &converted[..] } else { payload };
    Ok(WireHeader { codec: packet.header.codec, chroma: packet.header.chroma, is_keyframe: packet.header.is_keyframe,
        is_avcc: avcc, seq: packet.header.seq, width: packet.header.width, height: packet.header.height,
        capture_us: packet.header.timestamps.capture_us }.encode(body))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VideoConfig {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub generation: u64,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub chroma: &'static str,
    pub intra_refresh: bool,
    pub encapsulation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description_b64: Option<String>,
}

#[derive(Debug, Clone)]
pub struct KeyframeGate {
    pub awaiting_keyframe: bool,
    generation: u64,
    last_config: Option<VideoConfig>,
    parameters: Option<Vec<u8>>,
    pub request_count: u64,
}

#[derive(Debug, Clone)]
pub struct GateResult {
    pub config: Option<VideoConfig>,
    pub frame: Vec<u8>,
}

impl Default for KeyframeGate { fn default() -> Self { Self::new() } }
impl KeyframeGate {
    pub fn new() -> Self { Self { awaiting_keyframe: true, generation: 0, last_config: None, parameters: None, request_count: 0 } }
    pub fn reset(&mut self, generation: u64) { self.awaiting_keyframe = true; self.generation = generation; self.last_config = None; self.parameters = None; }
    pub fn request_keyframe(&mut self) { self.awaiting_keyframe = true; self.request_count = self.request_count.saturating_add(1); }
    pub fn accept(&mut self, packet: &EncodedPacket, avcc: bool, intra_refresh: bool) -> Result<Option<GateResult>> {
        if packet.header.codec != VideoCodec::H264 { bail!("WebCodecs gateway only accepts H264") }
        let payload = packet.payload.as_ref();
        if (self.awaiting_keyframe || packet.header.is_keyframe) && (!packet.header.is_keyframe || !has_idr(payload) || !has_inline_parameter_sets(payload)) {
            self.request_keyframe();
            return Ok(None)
        }
        let (sps, pps) = find_parameter_sets(payload);
        if !packet.header.is_keyframe && (sps.is_some() || pps.is_some() || self.last_config.as_ref().is_some_and(|c| (c.width,c.height)!=(packet.header.width,packet.header.height))) {
            self.request_keyframe();
            return Ok(None);
        }
        let Some(sps) = sps else { return Ok(Some(GateResult { config: None, frame: wire_packet(packet, avcc)? })) };
        let Some(pps) = pps else { bail!("missing PPS on configuration frame") };
        let codec = codec_string_from_sps(sps)?;
        // Level/profile do not uniquely identify the parameter sets.
        let parameters = build_avcc_description(sps, pps)?;
        let description_b64 = avcc.then(|| STANDARD.encode(&parameters));
        let config = VideoConfig { kind: "video_config", generation: self.generation, codec, width: packet.header.width,
            height: packet.header.height, chroma: if packet.header.chroma == ChromaFormat::Yuv420 { "4:2:0" } else { "4:4:4" },
            intra_refresh, encapsulation: if avcc { "avcc" } else { "annexb" }, description_b64 };
        let changed = self.last_config.as_ref() != Some(&config)
            || self.parameters.as_ref() != Some(&parameters);
        if self.awaiting_keyframe || changed {
            self.parameters = Some(parameters);
            self.last_config = Some(config.clone());
            self.awaiting_keyframe = false;
            return Ok(Some(GateResult { config: Some(config), frame: wire_packet(packet, avcc)? }))
        }
        Ok(Some(GateResult { config: None, frame: wire_packet(packet, avcc)? }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use localdesk_proto::{FrameTimestamps, VideoFrameHeader};

    fn packet(payload: &[u8], key: bool, width: u32) -> EncodedPacket {
        EncodedPacket { header: VideoFrameHeader { seq: 1, width, height: 1080, codec: VideoCodec::H264, chroma: ChromaFormat::Yuv420,
            is_keyframe: key, timestamps: FrameTimestamps { capture_us: 9, encode_done_us: 0, send_us: 0, recv_us: 0, decode_done_us: 0, present_us: 0 }, payload_len: payload.len() as u32 }, payload: Bytes::copy_from_slice(payload) }
    }

    #[test]
    fn gate_drops_delta_and_emits_config_before_idr() {
        let delta = packet(&[0, 0, 1, 1, 2], false, 1920);
        let key = packet(&[0, 0, 0, 1, 0x67, 0x64, 0, 0x2a, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 8], true, 1920);
        let mut gate = KeyframeGate::new();
        assert!(gate.accept(&delta, false, true).unwrap().is_none());
        assert!(gate.accept(&key, false, true).unwrap().is_some_and(|result| result.config.is_some()));
        assert!(!gate.awaiting_keyframe);
        assert!(gate.accept(&key, false, true).unwrap().unwrap().config.is_none());
        let same_level = packet(&[0,0,1,103,100,0,42,1,0,0,1,104,1,0,0,1,101,8],true,1920);
        assert!(gate.accept(&same_level,false,true).unwrap().unwrap().config.is_some());
    }
}

#[test]
fn n8_header() -> Result<()> {
    let header = WireHeader { codec:VideoCodec::H264,chroma:ChromaFormat::Yuv420,
        seq:u64::MAX,width:1920,height:1080,capture_us:100,is_keyframe:true,is_avcc:true };
    let bytes = header.encode(&[1]);
    assert_eq!(WireHeader::decode(&bytes)?.0,header);
    assert!(WireHeader::decode(&bytes[..31]).is_err());
    for (index,value) in [(0,0),(2,2),(3,2),(4,2),(5,4),(6,1),(7,1)] {
        let mut bad = bytes.clone();
        bad[index] = value;
        assert!(WireHeader::decode(&bad).is_err(),"byte {index}");
    }
    Ok(())
}
