use localdesk_proto::bitstream::AnnexBFrame;
use anyhow::{bail, Result};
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
    encode_wire(packet, avcc, &AnnexBFrame::parse(&packet.payload, packet.header.codec))
}

pub(crate) fn encode_wire(packet:&EncodedPacket, avcc:bool, parsed:&AnnexBFrame<'_>) -> Result<Vec<u8>> {
    let payload = packet.payload.as_ref();
    let converted;
    let body = if avcc { converted = parsed.to_length_prefixed(false, 4)?; &converted[..] } else { payload };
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

#[cfg(test)]
#[test]
fn pbt_wire_bounds() {
    crate::pbt::check(|c| {
        let h = WireHeader {
            codec: if c.at(0) & 1 == 0 {
                VideoCodec::H264
            } else {
                VideoCodec::Hevc
            },
            chroma: if c.at(1) & 1 == 0 {
                ChromaFormat::Yuv420
            } else {
                ChromaFormat::Yuv444
            },
            is_keyframe: c.at(2) & 1 == 0,
            is_avcc: c.at(3) & 1 == 0,
            seq: c.at(4),
            width: c.at(5) as u32,
            height: c.at(6) as u32,
            capture_us: c.at(7),
        };
        let bytes = c.bytes();
        let mut packet = h.encode(&bytes);
        assert_eq!(WireHeader::decode(&packet).unwrap(), (h, bytes.as_slice()));
        assert!(WireHeader::decode(&packet[..c.at(8) as usize % 32]).is_err());
        packet[c.at(9) as usize % 8] ^= 128;
        assert!(WireHeader::decode(&packet).is_err());
    });
}
