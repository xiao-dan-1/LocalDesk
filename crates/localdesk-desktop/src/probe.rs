//! Write the daemon's own RGBA framebuffer only. No desktop capture or image dependencies.
use iced::window::Screenshot;
use std::{io::Write, path::Path};
pub fn save(dir: &Path, n: u8, s: &Screenshot) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut file = std::io::BufWriter::new(
        std::fs::File::create(dir.join(format!("shot{n}.png")))?,
    );
    file.write_all(b"\x89PNG\r\n\x1a\n")?;
    let mut head = s.size.width.to_be_bytes().to_vec();
    head.extend(s.size.height.to_be_bytes());
    head.extend([8, 6, 0, 0, 0]);
    chunk(&mut file, b"IHDR", &head)?;
    let mut raw = Vec::with_capacity(s.rgba.len() + s.size.height as usize);
    for row in s.rgba.chunks_exact(s.size.width as usize * 4) {
        raw.push(0);
        raw.extend(row);
    }
    let mut data = vec![0x78, 0x01];
    let (mut a, mut b) = (1u32, 0u32);
    let mut blocks = raw.chunks(65535).peekable();
    while let Some(bytes) = blocks.next() {
        data.push(u8::from(blocks.peek().is_none()));
        let len = bytes.len() as u16;
        data.extend(len.to_le_bytes());
        data.extend((!len).to_le_bytes());
        data.extend(bytes);
        for x in bytes {
            a = (a + u32::from(*x)) % 65521;
            b = (b + a) % 65521;
        }
    }
    data.extend(((b << 16) | a).to_be_bytes());
    chunk(&mut file, b"IDAT", &data)?;
    chunk(&mut file, b"IEND", &[])?;
    file.flush()
}

fn chunk(out: &mut impl Write, key: &[u8; 4], data: &[u8]) -> std::io::Result<()> {
    out.write_all(&(data.len() as u32).to_be_bytes())?;
    out.write_all(key)?;
    out.write_all(data)?;
    let mut crc = !0u32;
    for x in key.iter().chain(data) {
        crc ^= u32::from(*x);
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 == 1 { 0xedb88320 } else { 0 };
        }
    }
    out.write_all(&(!crc).to_be_bytes())
}
