//! Write the daemon's own RGBA framebuffer only. No desktop capture or image dependencies.
use iced::window::Screenshot;
use std::{io::Write, path::Path};
pub fn save(dir: &Path, n: u8, s: &Screenshot) -> std::io::Result<()> {
    let bytes = encode_rgba_png(s.size.width, s.size.height, &s.rgba)?;
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(format!("shot{n}.png")), bytes)
}

fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> std::io::Result<Vec<u8>> {
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidInput);
    let row_bytes = (width as usize).checked_mul(4).ok_or_else(invalid)?;
    if width == 0 || height == 0 || row_bytes.checked_mul(height as usize) != Some(rgba.len()) {
        return Err(invalid());
    }
    let raw_len = rgba.len().checked_add(height as usize).ok_or_else(invalid)?;
    let compressed_len = raw_len.checked_add(raw_len.div_ceil(65535) * 5 + 6).ok_or_else(invalid)?;
    if compressed_len > i32::MAX as usize {
        return Err(invalid());
    }
    let mut file = Vec::new();
    file.write_all(b"\x89PNG\r\n\x1a\n")?;
    let mut head = width.to_be_bytes().to_vec();
    head.extend(height.to_be_bytes());
    head.extend([8, 6, 0, 0, 0]);
    chunk(&mut file, b"IHDR", &head)?;
    let mut raw = Vec::with_capacity(raw_len);
    for row in rgba.chunks_exact(row_bytes) {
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
    Ok(file)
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

#[cfg(test)]
#[test]
fn ce_png_dimensions() {
    for (w,h) in [(0,1),(1,0),(u32::MAX,u32::MAX),(1,1)] {
        assert!(encode_rgba_png(w,h,&[]).is_err_and(|e| e.kind() == std::io::ErrorKind::InvalidInput));
    }
}

#[cfg(test)]
#[test]
fn pbt_png_bounds() {
    crate::pbt::check(|c| {
        let (w, h) = (1 + c.at(0) as u32 % 64, 1 + c.at(1) as u32 % 64);
        let data = vec![c.at(2) as u8; (w * h * 4) as usize];
        let png = encode_rgba_png(w, h, &data).unwrap();
        assert_eq!(&png[16..20], &w.to_be_bytes());
        assert_eq!(&png[20..24], &h.to_be_bytes());
        assert!(encode_rgba_png(w, h, &data[1..]).is_err());
        assert!(encode_rgba_png(c.at(3) as u32, c.at(4) as u32, &[]).is_err());
    });
}
