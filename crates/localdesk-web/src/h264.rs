use anyhow::{bail, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nal<'a> {
    pub nal_type: u8,
    pub data: &'a [u8],
}

pub fn scan_annex_b(payload: &[u8]) -> Vec<Nal<'_>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 2 < payload.len() {
        let len = if i + 3 < payload.len() && payload[i..i + 4] == [0, 0, 0, 1] {
            Some(4)
        } else if payload[i..i + 3] == [0, 0, 1] {
            Some(3)
        } else {
            None
        };
        if let Some(size) = len {
            starts.push((i, size));
            i += size;
        } else {
            i += 1;
        }
    }
    starts.iter().enumerate().filter_map(|(index, &(start, prefix))| {
        let begin = start + prefix;
        let end = starts.get(index + 1).map_or(payload.len(), |(next, _)| *next);
        (begin < end).then(|| Nal { nal_type: payload[begin] & 0x1f, data: &payload[begin..end] })
    }).collect()
}

pub fn find_parameter_sets(payload: &[u8]) -> (Option<&[u8]>, Option<&[u8]>) {
    let nals = scan_annex_b(payload);
    (nals.iter().find(|nal| nal.nal_type == 7).map(|nal| nal.data),
     nals.iter().find(|nal| nal.nal_type == 8).map(|nal| nal.data))
}

pub fn has_idr(payload: &[u8]) -> bool {
    scan_annex_b(payload).iter().any(|nal| nal.nal_type == 5)
}

pub fn has_inline_parameter_sets(payload: &[u8]) -> bool {
    let (sps, pps) = find_parameter_sets(payload);
    sps.is_some() && pps.is_some()
}

pub fn codec_string_from_sps(sps: &[u8]) -> Result<String> {
    if sps.len() < 4 || sps[0] & 0x1f != 7 {
        bail!("SPS is truncated or has an invalid NAL type")
    }
    Ok(format!("avc1.{:02x}{:02x}{:02x}", sps[1], sps[2], sps[3]))
}

pub fn build_avcc_description(sps: &[u8], pps: &[u8]) -> Result<Vec<u8>> {
    if sps.len() < 4 || sps[0] & 0x1f != 7 || pps.is_empty() || pps[0] & 0x1f != 8 {
        bail!("invalid SPS/PPS")
    }
    if sps.len() > u16::MAX as usize || pps.len() > u16::MAX as usize {
        bail!("SPS/PPS is too large")
    }
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.extend_from_slice(&[1, sps[1], sps[2], sps[3], 0xff, 0xe1]);
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    Ok(out)
}

pub fn annex_b_to_avcc(payload: &[u8], strip_sps_pps: bool) -> Vec<u8> {
    let nals = scan_annex_b(payload);
    let mut out = Vec::with_capacity(payload.len());
    for nal in nals {
        if strip_sps_pps && (nal.nal_type == 7 || nal.nal_type == 8) {
            continue;
        }
        if nal.data.len() <= u32::MAX as usize {
            out.extend_from_slice(&(nal.data.len() as u32).to_be_bytes());
            out.extend_from_slice(nal.data);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mixed_start_codes_and_multiple_slices() {
        let payload = [0, 0, 0, 1, 0x67, 0x64, 0, 0x2a, 0, 0, 1, 0x68, 1,
            0, 0, 0, 1, 0x65, 2, 3, 0, 0, 1, 0x65, 4];
        let nals = scan_annex_b(&payload);
        assert_eq!(nals.iter().map(|nal| nal.nal_type).collect::<Vec<_>>(), [7, 8, 5, 5]);
        assert!(has_idr(&payload));
        assert!(has_inline_parameter_sets(&payload));
        assert_eq!(codec_string_from_sps(nals[0].data).unwrap(), "avc1.64002a");
    }

    #[test]
    fn builds_avcc_and_rejects_short_sps() {
        let sps = [0x67, 0x64, 0, 0x1f];
        let pps = [0x68, 1, 2];
        let desc = build_avcc_description(&sps, &pps).unwrap();
        assert_eq!(&desc[..6], &[1, 0x64, 0, 0x1f, 0xff, 0xe1]);
        assert_eq!(annex_b_to_avcc(&[0, 0, 1, 0x65, 7], false), [0, 0, 0, 2, 0x65, 7]);
        assert!(codec_string_from_sps(&[0x67, 0x64]).is_err());
    }
}

#[test]
fn n6_sps_and_slice_fidelity() -> Result<()> {
    let sps = [103,100,0,42];
    assert_eq!(codec_string_from_sps(&sps)?,"avc1.64002a");
    assert_eq!(codec_string_from_sps(&[103,100,0,31])?,"avc1.64001f");
    assert!(codec_string_from_sps(&sps[..2]).is_err());
    assert!(build_avcc_description(&sps[..2], &[104,1]).is_err());
    assert_eq!(build_avcc_description(&sps,&[104,1])?,
        [1,100,0,42,255,225,0,4,103,100,0,42,1,0,2,104,1]);
    let ir = [0,0,0,1,65,2,0,0,1,65,3,4,0,0,1,65,5];
    assert_eq!(scan_annex_b(&ir).len(),3);
    assert_eq!(annex_b_to_avcc(&ir,false),[0,0,0,2,65,2,0,0,0,3,65,3,4,0,0,0,2,65,5]);
    Ok(())
}
