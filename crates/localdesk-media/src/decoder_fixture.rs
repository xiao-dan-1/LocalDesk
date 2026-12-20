//! Unit tests using the shared decode device must not race teardown and
//! reconfiguration: concurrent libnvcuvid teardown crashed on the RTX 2070.
use super::{DropOrder, FfmpegH264Decoder, VideoCodec};
use anyhow::Result;
use std::sync::{Mutex, MutexGuard};

pub(super) struct HardwareDecoders {
    _guard: MutexGuard<'static, ()>,
}

// The borrow is live through the decoder's destructor, not just its last call.
pub(super) type TestDecoder<'a> = DropOrder<FfmpegH264Decoder, &'a HardwareDecoders>;

impl HardwareDecoders {
    pub(super) fn acquire() -> Self {
        static DEVICE: Mutex<()> = Mutex::new(());
        Self {
            _guard: DEVICE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        }
    }

    pub(super) fn open(&self, codec: VideoCodec) -> Result<TestDecoder<'_>> {
        Ok(DropOrder::new(
            FfmpegH264Decoder::new_for_codec(codec)?,
            self,
        ))
    }

    pub(super) fn prewarm(&self) -> Option<&'static str> {
        super::prewarm_hw_decoder()
    }
}

pub(super) fn software(codec: VideoCodec) -> Result<FfmpegH264Decoder> {
    FfmpegH264Decoder::new_software(codec)
}

fn check_source(source: &str) -> Result<()> {
    let compact: String = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .collect();
    for forbidden in [
        "FfmpegH264Decoder",
        "prewarm_hw_decoder(",
        "shared_hw_device_ctx(",
    ] {
        anyhow::ensure!(
            !compact.contains(forbidden),
            "use HardwareDecoders instead of {forbidden}"
        );
    }
    Ok(())
}

#[test]
fn unit_tests_cannot_bypass_decoder_fixture() {
    // Include ignored tests, helpers and new test modules. Only this fixture
    // and the production implementation itself may construct the decoder.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut dirs = vec![root.clone()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "rs")
                && path != root.join("decoder_fixture.rs")
            {
                let src = std::fs::read_to_string(&path).unwrap();
                let tests = if path == root.join("lib.rs") {
                    src.split_once("mod decoder_fixture;")
                        .expect("missing fixture boundary")
                        .1
                } else {
                    &src
                };
                check_source(tests).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            }
        }
    }
}

#[test]
fn bypass_check_rejects_aliases_split_calls_and_prewarm() {
    assert!(check_source("use super::FfmpegH264Decoder as D;").is_err());
    assert!(check_source("FfmpegH264Decoder ::\n new_for_codec(codec)").is_err());
    assert!(check_source("let _ = prewarm_hw_decoder ();").is_err());
    assert!(check_source("let dec = fixture.open(codec)?;").is_ok());
}
