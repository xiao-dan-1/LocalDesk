//! ISO/IEC 18004 byte mode, error correction M, versions 1 through 12.
use std::{
    fmt,
    sync::atomic::{compiler_fence, Ordering},
};
pub const QUIET_ZONE: usize = 4;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum EccLevel {
    #[default]
    Medium,
}

// Total codewords, ECC words per block, block count, middle alignment center (v7+).
const BLOCKS: [(usize, usize, usize, usize); 12] = [
    (26, 10, 1, 0),
    (44, 16, 1, 0),
    (70, 26, 1, 0),
    (100, 18, 2, 0),
    (134, 24, 2, 0),
    (172, 16, 4, 0),
    (196, 18, 4, 22),
    (242, 22, 4, 24),
    (292, 22, 5, 26),
    (346, 26, 5, 28),
    (404, 30, 5, 30),
    (466, 22, 8, 32),
];

struct Buffer(Vec<u8>);
impl Drop for Buffer {
    fn drop(&mut self) {
        for b in &mut self.0 {
            // SAFETY: each byte is exclusively borrowed and valid for writes.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        compiler_fence(Ordering::SeqCst);
    }
}
pub struct QrCode {
    version: u8,
    modules: Buffer,
}
impl fmt::Debug for QrCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QrCode")
            .field("version", &self.version)
            .field("size", &self.size())
            .finish()
    }
}

fn multiply(mut a: u8, mut b: u8) -> u8 {
    let mut r = 0;
    while b != 0 {
        if b & 1 != 0 {
            r ^= a
        }
        a = (a << 1) ^ if a & 0x80 == 0 { 0 } else { 0x1d };
        b >>= 1;
    }
    r
}
fn generator(degree: usize) -> Vec<u8> {
    // Monic polynomial, highest power first, roots alpha^0..alpha^(degree-1).
    let mut g = vec![1];
    let mut root = 1;
    for _ in 0..degree {
        g.push(0);
        for i in (1..g.len()).rev() {
            g[i] ^= multiply(g[i - 1], root)
        }
        root = multiply(root, 2);
    }
    g
}
fn codewords(payload: &[u8], version: usize) -> Buffer {
    let (total, ecc, count, _) = BLOCKS[version - 1];
    let capacity = total - ecc * count;
    let mut data = Buffer(vec![0; capacity]);
    let mut bit = 0;
    let mut put = |v: usize, width: usize| {
        for j in (0..width).rev() {
            data.0[bit / 8] |= (((v >> j) & 1) as u8) << (7 - bit % 8);
            bit += 1;
        }
    };
    put(4, 4);
    put(payload.len(), if version < 10 { 8 } else { 16 });
    for &b in payload {
        put(b as usize, 8)
    }
    // Byte mode always leaves four bits here. Zero-initialized terminator completes the byte.
    for (i, b) in data.0[bit.div_ceil(8)..].iter_mut().enumerate() {
        *b = [0xec, 0x11][i % 2]
    }
    let g = generator(ecc);
    let mut words = Buffer(vec![0; total]);
    let short = capacity / count;
    let first_long = count - capacity % count;
    let mut offset = 0;
    for block in 0..count {
        let len = short + usize::from(block >= first_long);
        let mut rem = Buffer(vec![0; ecc]);
        for i in 0..len {
            let b = data.0[offset + i];
            words.0[if i < short {
                i * count + block
            } else {
                short * count + block - first_long
            }] = b;
            let factor = b ^ rem.0[0];
            rem.0.rotate_left(1);
            rem.0[ecc - 1] = 0;
            for (r, &c) in rem.0.iter_mut().zip(&g[1..]) {
                *r ^= multiply(c, factor)
            }
        }
        for i in 0..ecc {
            words.0[capacity + i * count + block] = rem.0[i]
        }
        offset += len;
    }
    words
}

fn bch(value: usize, degree: usize, poly: usize) -> usize {
    let mut rem = value;
    for _ in 0..degree {
        rem = (rem << 1) ^ if rem >> (degree - 1) != 0 { poly } else { 0 }
    }
    (value << degree) | rem
}

fn patterns(v: usize, mask: usize, mut set: impl FnMut(usize, usize, bool)) {
    let n = v * 4 + 17;
    for i in 0..n {
        set(6, i, i % 2 == 0);
        set(i, 6, i % 2 == 0)
    }
    for (cx, cy) in [(3, 3), (3, n - 4), (n - 4, 3)] {
        for y in cy.saturating_sub(4)..=(cy + 4).min(n - 1) {
            for x in cx.saturating_sub(4)..=(cx + 4).min(n - 1) {
                set(x, y, !matches!(x.abs_diff(cx).max(y.abs_diff(cy)), 2 | 4));
            }
        }
    }
    if v > 1 {
        let centers = [6, BLOCKS[v - 1].3, n - 7];
        for cx in centers {
            for cy in centers {
                if cx == 0
                    || cy == 0
                    || (cx == 6 && (cy == 6 || cy == n - 7))
                    || (cx == n - 7 && cy == 6)
                {
                    continue;
                }
                for x in cx - 2..=cx + 2 {
                    for y in cy - 2..=cy + 2 {
                        set(x, y, x.abs_diff(cx).max(y.abs_diff(cy)) != 1)
                    }
                }
            }
        }
    }
    if v >= 7 {
        let bits = bch(v, 12, 0x1f25);
        for i in 0..18 {
            let (a, b) = (n - 11 + i % 3, i / 3);
            let dark = bits >> i & 1 != 0;
            set(a, b, dark);
            set(b, a, dark);
        }
    }
    // Level M has format prefix 00.
    let bits = bch(mask, 10, 0x537) ^ 0x5412;
    for i in 0..15 {
        let d = bits >> i & 1 != 0;
        match i {
            0..=5 => set(8, i, d),
            6..=7 => set(8, i + 1, d),
            8 => set(7, 8, d),
            _ => set(14 - i, 8, d),
        }
        if i < 8 {
            set(n - 1 - i, 8, d)
        } else {
            set(8, n - 15 + i, d)
        }
    }
    set(8, n - 8, true);
}

fn invert(mask: usize, x: usize, y: usize) -> bool {
    match mask {
        0 => (x + y).is_multiple_of(2),
        1 => y.is_multiple_of(2),
        2 => x.is_multiple_of(3),
        3 => (x + y).is_multiple_of(3),
        4 => (y / 2 + x / 3).is_multiple_of(2),
        5 => x * y % 2 + x * y % 3 == 0,
        6 => (x * y % 2 + x * y % 3).is_multiple_of(2),
        _ => ((x + y) % 2 + x * y % 3).is_multiple_of(2),
    }
}

impl QrCode {
    pub fn encode(payload: &[u8]) -> anyhow::Result<Self> {
        let v = BLOCKS
            .iter()
            .position(|&(n, e, c, _)| payload.len() <= n - e * c - if n < 346 { 2 } else { 3 })
            .ok_or_else(|| anyhow::anyhow!("QR payload exceeds version 12-M"))?
            + 1;
        let n = v * 4 + 17;
        let mut reserved = vec![false; n * n];
        patterns(v, 0, |x, y, _| reserved[y * n + x] = true);
        let words = codewords(payload, v);
        let mut best = Self {
            version: v as u8,
            modules: Buffer(vec![0; n * n]),
        };
        let mut candidate = Self {
            version: v as u8,
            modules: Buffer(vec![0; n * n]),
        };
        let mut score = usize::MAX;
        for mask in 0..8 {
            let m = &mut candidate.modules.0;
            patterns(v, mask, |x, y, d| m[y * n + x] = d as u8);
            let mut bit = 0;
            let mut right = n - 1;
            let mut up = true;
            while right > 0 {
                if right == 6 {
                    right -= 1
                }
                for row in 0..n {
                    let y = if up { n - 1 - row } else { row };
                    for x in [right, right - 1] {
                        if reserved[y * n + x] {
                            continue;
                        }
                        let value = words
                            .0
                            .get(bit / 8)
                            .is_some_and(|w| w >> (7 - bit % 8) & 1 != 0);
                        m[y * n + x] = (value ^ invert(mask, x, y)) as u8;
                        bit += 1;
                    }
                }
                right = right.saturating_sub(2);
                up = !up;
            }
            debug_assert_eq!(bit / 8, words.0.len());
            let penalty = candidate.penalty();
            if penalty < score {
                score = penalty;
                std::mem::swap(&mut best, &mut candidate)
            }
        }
        Ok(best)
    }
    fn penalty(&self) -> usize {
        let n = self.size();
        let mut score = 0;
        for i in 0..n {
            for vertical in [true, false] {
                let mut last = false;
                let mut run = 0;
                let mut window = 0;
                for j in 0..n {
                    let d = if vertical {
                        self.is_dark(i, j)
                    } else {
                        self.is_dark(j, i)
                    };
                    run = if last == d { run + 1 } else { 1 };
                    last = d;
                    if run >= 5 {
                        score += if run == 5 { 3 } else { 1 }
                    }
                    window = ((window << 1) | usize::from(d)) & 0x7ff;
                    if j >= 10 && matches!(window, 0b10111010000 | 0b00001011101) {
                        score += 40
                    }
                }
            }
        }
        for y in 1..n {
            for x in 1..n {
                let d = self.is_dark(x, y);
                if self.is_dark(x - 1, y) == d
                    && self.is_dark(x, y - 1) == d
                    && self.is_dark(x - 1, y - 1) == d
                {
                    score += 3
                }
            }
        }
        let dark = self.modules.0.iter().filter(|&&b| b != 0).count();
        score + 10 * ((20 * dark).abs_diff(10 * n * n) / (n * n))
    }
    pub fn ecc_level(&self) -> EccLevel {
        EccLevel::Medium
    }
    pub fn size(&self) -> usize {
        self.version as usize * 4 + 17
    }
    pub fn version(&self) -> u8 {
        self.version
    }
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        let n = self.size();
        x < n && y < n && self.modules.0[y * n + x] != 0
    }
    pub fn render_rgba(&self, module_px: u32, quiet_modules: u32) -> (u32, u32, Vec<u8>) {
        let width = (self.size() as u32)
            .saturating_add(quiet_modules.saturating_mul(2))
            .saturating_mul(module_px);
        if width == 0 || width > 8192 {
            return (0, 0, Vec::new());
        }
        let mut out = vec![255; (width * width * 4) as usize];
        for y in 0..width {
            for x in 0..width {
                let coord = |p: u32| (p / module_px).wrapping_sub(quiet_modules) as usize;
                if self.is_dark(coord(x), coord(y)) {
                    let start = ((y * width + x) * 4) as usize;
                    out[start..start + 3].fill(0)
                }
            }
        }
        (width, width, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_boundaries() -> anyhow::Result<()> {
        for (i, len) in [14, 26, 42, 62, 84, 106, 122, 152, 180, 213, 251, 287]
            .into_iter()
            .enumerate()
        {
            let qr = QrCode::encode(&vec![b'A'; len])?;
            assert_eq!(qr.version() as usize, i + 1);
            assert!(qr.is_dark(8, qr.size() - 8));
            assert!(!format!("{qr:?}").contains("AAA"));
            let next = QrCode::encode(&vec![b'A'; len + 1]);
            if i == 11 {
                assert!(next.is_err())
            } else {
                assert_eq!(next?.version() as usize, i + 2)
            }
        }
        Ok(())
    }
    #[test]
    fn format_and_version_bch() {
        assert_eq!(bch(0, 10, 0x537) ^ 0x5412, 0x5412);
        assert_eq!(bch(7, 10, 0x537) ^ 0x5412, 0x4aa0);
        assert_eq!(bch(7, 12, 0x1f25), 0x07c94);
        assert_eq!(bch(12, 12, 0x1f25), 0x0c762);
    }
    #[test]
    fn rs_generator_has_expected_roots() {
        for (_, degree, _, _) in BLOCKS {
            let g = generator(degree);
            let mut root = 1;
            for _ in 0..degree {
                assert_eq!(g.iter().fold(0, |acc, b| multiply(acc, root) ^ b), 0);
                root = multiply(root, 2);
            }
        }
    }
    #[test]
    fn quiet_zone() -> anyhow::Result<()> {
        let qr = QrCode::encode(b"hello")?;
        let (w, h, p) = qr.render_rgba(1, QUIET_ZONE as u32);
        assert_eq!((w, h), (29, 29));
        assert!(p[..4 * 29 * 4].iter().all(|&b| b == 255));
        assert_eq!(&p[480..484], &[0, 0, 0, 255]);
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn pbt_qr_capacity() {
    crate::pbt::check(|c| {
        let bytes = c.bytes();
        let payload = &bytes[..bytes.len().min((c.at(0) % 350) as usize)];
        let code = QrCode::encode(payload);
        assert_eq!(code.is_ok(), payload.len() <= 287);
        if let Ok(code) = code {
            let (w, h, pixels) = code.render_rgba(1, 4);
            assert_eq!((w, h), ((code.size() + 8) as u32, (code.size() + 8) as u32));
            assert_eq!(pixels.len(), 4 * (w * h) as usize);
            assert!(pixels[..4 * w as usize].iter().all(|&b| b == 255));
        }
    });
}
