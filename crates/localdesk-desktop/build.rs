#[path = "../localdesk-control/src/icon.rs"]
pub mod icon;
use std::{env, fs, io, path::PathBuf, process::Command};

fn chunk(out: &mut Vec<u8>, key: &[u8; 4], bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_be_bytes());
    out.extend(key);
    out.extend(bytes);
    let mut crc = !0u32;
    for &b in key.iter().chain(bytes) {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0xedb88320 } else { 0 }
        }
    }
    out.extend((!crc).to_be_bytes());
}

fn png(size: u32) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = size.to_be_bytes().repeat(2);
    header.extend([8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &header);
    // Stored DEFLATE blocks, one unfiltered scanline per block.
    let mut data = vec![0x78, 0x01];
    let (mut a, mut b) = (1u32, 0u32);
    for (y, row) in icon::render_app_icon(size)
        .chunks_exact(size as usize * 4)
        .enumerate()
    {
        let len = row.len() as u16 + 1;
        data.push(u8::from(y + 1 == size as usize));
        data.extend(len.to_le_bytes());
        data.extend((!len).to_le_bytes());
        for value in std::iter::once(0).chain(row.iter().copied()) {
            data.push(value);
            a = (a + value as u32) % 65521;
            b = (b + a) % 65521;
        }
    }
    data.extend(((b << 16) | a).to_be_bytes());
    chunk(&mut out, b"IDAT", &data);
    chunk(&mut out, b"IEND", &[]);
    out
}

fn ico() -> Vec<u8> {
    const SIZES: [u32; 6] = [16, 24, 32, 48, 64, 256];
    let mut directory = vec![0, 0, 1, 0, SIZES.len() as u8, 0];
    let mut images = Vec::new();
    for size in SIZES {
        let frame = png(size);
        directory.extend([size as u8, size as u8, 0, 0, 1, 0, 32, 0]);
        directory.extend((frame.len() as u32).to_le_bytes());
        directory.extend(((6 + 16 * SIZES.len() + images.len()) as u32).to_le_bytes());
        images.extend(frame);
    }
    directory.extend(images);
    directory
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../localdesk-control/src/icon.rs");
    println!("cargo:rerun-if-changed=../../assets/localdesk-desktop.manifest");
    if env::var("CARGO_CFG_TARGET_OS")? != "windows" {
        return Ok(());
    }
    let dir =
        PathBuf::from(env::var_os("OUT_DIR").ok_or_else(|| io::Error::other("missing OUT_DIR"))?);
    fs::write(dir.join("localdesk-desktop.ico"), ico())?;
    fs::copy(
        "../../assets/localdesk-desktop.manifest",
        dir.join("app.manifest"),
    )?;
    fs::write(
        dir.join("localdesk-desktop.rc"),
        "1 ICON \"localdesk-desktop.ico\"\n1 24 \"app.manifest\"\n",
    )?;
    let object = dir.join("localdesk-desktop-res.o");
    for tool in ["x86_64-w64-mingw32-windres", "windres"] {
        match Command::new(tool)
            .current_dir(&dir)
            .args(["-i", "localdesk-desktop.rc", "-O", "coff", "-o"])
            .arg(&object)
            .status()
        {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => {
                if !result?.success() {
                    return Err(io::Error::other("windres failed").into());
                }
                println!(
                    "cargo:rustc-link-arg-bin=localdesk-desktop={}",
                    object.display()
                );
                return Ok(());
            }
        }
    }
    Err(io::Error::other("missing windres").into())
}
