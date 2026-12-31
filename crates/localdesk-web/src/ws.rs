use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_FRAME_BYTES: usize = localdesk_proto::MAX_CLIPBOARD_IMAGE_BYTES * 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Text(Vec<u8>),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(Option<(u16, Vec<u8>)>),
}

pub fn websocket_accept(key: &str) -> String {
    let mut input = key.as_bytes().to_vec();
    input.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    STANDARD.encode(sha1(&input))
}

fn sha1(input: &[u8]) -> [u8; 20] {
    let mut h = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let bit_len = (input.len() as u64).saturating_mul(8);
    let mut data = input.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 { data.push(0); }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for block in data.chunks(64) {
        let mut w = [0u32; 80];
        for (i, chunk) in block.chunks(4).take(16).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..80 { w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1); }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(word);
            e = d; d = c; c = b.rotate_left(30); b = a; a = temp;
        }
        h[0] = h[0].wrapping_add(a); h[1] = h[1].wrapping_add(b); h[2] = h[2].wrapping_add(c); h[3] = h[3].wrapping_add(d); h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.into_iter().enumerate() { out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes()); }
    out
}

pub use localdesk_proto::xor_mask as unmask;

// The reader owns the partial message across interleaved control frames.
pub struct Messages<R> {
    reader: R,
    partial: Option<(u8,Vec<u8>)>,
}

impl<R: AsyncRead + Unpin> Messages<R> {
    pub fn new(reader:R) -> Self { Self { reader, partial:None } }

    pub async fn next(&mut self) -> Result<Frame> {
        loop {
            let first = self.reader.read_u8().await.context("frame header")?;
            let second = self.reader.read_u8().await?;
            let fin = first & 128 != 0;
            let op = first & 15;
            let size = second & 127;
            if first & 112 != 0 || second & 128 == 0 || !matches!(op,0..=2|8..=10)
                || (op>=8 && (!fin || size>125))
                || (op<8 && (op==0) != self.partial.is_some()) {
                bail!("invalid websocket frame")
            }
            let len = match size {
                126 => {
                    let n = self.reader.read_u16().await?;
                    if n<126 { bail!("noncanonical length") }
                    usize::from(n)
                }
                127 => {
                    let n = self.reader.read_u64().await?;
                    if n<=65535 { bail!("noncanonical length") }
                    usize::try_from(n)?
                }
                n => usize::from(n),
            };
            let (kind,mut data) = if op==0 {
                self.partial.take().context("missing first fragment")?
            } else { (op,Vec::new()) };
            let offset = data.len();
            if len > MAX_FRAME_BYTES-offset { bail!("message too large") }
            let mut mask = [0;4];
            self.reader.read_exact(&mut mask).await?;
            // Never reserve more than one bounded chunk ahead of the peer.
            const CHUNK: usize = 256 * 1024;
            const _: () = assert!(CHUNK.is_multiple_of(4));
            let mut remaining = len;
            while remaining > 0 {
                let chunk = remaining.min(CHUNK);
                let start = data.len();
                data.try_reserve_exact(chunk)?;
                data.resize(start + chunk, 0);
                self.reader.read_exact(&mut data[start..]).await?;
                unmask(&mut data[start..], mask);
                remaining -= chunk;
            }
            if !fin {
                self.partial = Some((kind,data));
                continue;
            }
            return Ok(match kind {
                1 => { std::str::from_utf8(&data)?; Frame::Text(data) }
                2 => Frame::Binary(data),
                8 if data.is_empty() => Frame::Close(None),
                8 if data.len()>=2 => {
                    let code = u16::from_be_bytes([data[0],data[1]]);
                    if !matches!(code,1000..=1003|1007..=1014|3000..=4999) { bail!("close code") }
                    std::str::from_utf8(&data[2..])?;
                    Frame::Close(Some((code,data[2..].to_vec())))
                }
                9 => Frame::Ping(data),
                10 => Frame::Pong(data),
                _ => bail!("invalid frame"),
            });
        }
    }
}

pub fn close(code:u16,reason:&str) -> Frame {
    Frame::Close(Some((code,reason.as_bytes().to_vec())))
}

pub async fn write_frame<W: AsyncWrite + Unpin>(writer:&mut W, frame:&Frame) -> Result<()> {
    let mut buf = Vec::new();
    let (op,payload) = match frame {
        Frame::Text(data) => (1,data),
        Frame::Binary(data) => (2,data),
        Frame::Ping(data) => (9,data),
        Frame::Pong(data) => (10,data),
        Frame::Close(reason) => {
            if let Some((code,text)) = reason {
                buf.extend_from_slice(&code.to_be_bytes());
                buf.extend_from_slice(text);
            }
            (8,&buf)
        }
    };
    if payload.len()>MAX_FRAME_BYTES || (op>=8 && payload.len()>125) { bail!("frame too large") }
    let mut header = vec![128|op];
    match payload.len() {
        n @ 0..=125 => header.push(n as u8),
        n @ 126..=65535 => { header.push(126); header.extend_from_slice(&(n as u16).to_be_bytes()); }
        n => { header.push(127); header.extend_from_slice(&(n as u64).to_be_bytes()); }
    }
    writer.write_all(&header).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rfc6455_accept_vector() { assert_eq!(websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="); }
    #[tokio::test]
    async fn rejects_unmasked_client_frame() {
        let mut input = &b"\x81\x01x"[..];
        assert!(Messages::new(&mut input).next().await.is_err());
    }
}

#[cfg(test)]
async fn check_bounded_read(len: usize) -> usize {
    use std::{pin::Pin, task::{Context, Poll}};
    struct Header(std::io::Cursor<Vec<u8>>, usize);
    impl AsyncRead for Header {
        fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, b: &mut tokio::io::ReadBuf<'_>) -> Poll<std::io::Result<()>> {
            if self.0.position() == 14 && self.1 == 0 {
                self.1 = b.remaining();
            }
            Pin::new(&mut self.0).poll_read(cx, b)
        }
    }
    let mut buf = vec![0x82,0xff];
    buf.extend((len as u64).to_be_bytes());
    buf.extend([0;4]);
    let mut reader = Header(std::io::Cursor::new(buf), 0);
    assert!(Messages::new(&mut reader).next().await.is_err());
    reader.1
}

#[cfg(test)]
#[tokio::test]
async fn ce_bounded_read() {
    assert_eq!(check_bounded_read(MAX_FRAME_BYTES).await, 256 * 1024);
}

#[cfg(test)]
#[test]
fn pbt_fragmented_read() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    crate::pbt::check(|c| {
        rt.block_on(async {
            let mut wire = Vec::new();
            let mut frame = |op: u8, data: &[u8], mask: [u8; 4]| {
                wire.extend([op, 128 | data.len() as u8]);
                wire.extend(mask);
                wire.extend(data.iter().enumerate().map(|(i, v)| v ^ mask[i % 4]));
            };
            let mut bytes = c.bytes();
            bytes.truncate(125);
            let split = c.at(0) as usize % (bytes.len() + 1);
            let key = |i| (c.at(i) as u32).to_le_bytes();
            frame(2, &bytes[..split], key(1));
            frame(137, &bytes, key(2));
            frame(128, &bytes[split..], key(3));
            let mut messages = Messages::new(&wire[..]);
            assert!(matches!(messages.next().await.unwrap(),Frame::Ping(p) if p==bytes));
            assert!(matches!(messages.next().await.unwrap(),Frame::Binary(p) if p==bytes));
            if let Some(n) = c.0.first() {
                let len = 262145 + *n as usize % (MAX_FRAME_BYTES - 262144);
                assert_eq!(check_bounded_read(len).await, 262144, "len={len}");
            }
        });
    });
}
