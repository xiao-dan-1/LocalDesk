//! Unit tests using the shared decode device must not race teardown and
//! reconfiguration: concurrent libnvcuvid teardown crashed on the RTX 2070.
use super::{drop_order::DropOrder, FfmpegH264Decoder};
use anyhow::Result;
use localdesk_proto::VideoCodec;
use std::path::Path;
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

fn identifiers(source: &str) -> impl Iterator<Item = &str> {
    source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(|line| line.split(|c: char| !c.is_alphanumeric() && c != '_'))
}

fn check_source(source: &str) -> Result<()> {
    // Match identifiers, including function imports and aliases without a call.
    for name in identifiers(source) {
        anyhow::ensure!(
            !matches!(
                name,
                "FfmpegH264Decoder" | "prewarm_hw_decoder" | "shared_hw_device_ctx"
            ),
            "use HardwareDecoders instead of {name}"
        );
    }
    Ok(())
}

const DECODER_EXPORT: &str =
    "pub use decoder::{prewarm_hw_decoder, DecodeProfile, FfmpegH264Decoder};";

fn check_file(relative: &Path, source: &str) -> Result<()> {
    if relative == Path::new("decoder.rs") {
        // Keep the implementation production-only. Fail closed on inline tests
        // (including nested cfg expressions) instead of guessing block ends.
        anyhow::ensure!(
            !identifiers(source).any(|name| name == "test"),
            "put decoder tests in tests.rs and use HardwareDecoders"
        );
        Ok(())
    } else if relative == Path::new("lib.rs") {
        // Exempt just the re-export, never an entire prefix of the crate root.
        check_source(&source.replacen(DECODER_EXPORT, "", 1))
    } else {
        check_source(source)
    }
}

#[test]
fn unit_tests_cannot_bypass_decoder_fixture() {
    // Include ignored tests, helpers and new test modules. Only this fixture
    // and the production implementation itself may construct the decoder.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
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
                check_file(path.strip_prefix(&root).unwrap(), &src)
                    .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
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

    assert!(check_source("use crate::prewarm_hw_decoder as warm;").is_err());
    assert!(check_source("let get = shared_hw_device_ctx;").is_err());
    let bypass = "#[cfg(test)] fn bypass() { let _ = crate::FfmpegH264Decoder::new(); }";
    for path in ["tests.rs", "more/tests.rs", "more/decoder.rs", "decoder.rs"] {
        assert!(check_file(Path::new(path), bypass).is_err(), "{path}");
    }
    let root = Path::new("lib.rs");
    assert!(check_file(root, DECODER_EXPORT).is_ok());
    assert!(check_file(root, &format!("{bypass}\n{DECODER_EXPORT}")).is_err());
    assert!(check_file(root, &format!("{DECODER_EXPORT}\n{bypass}")).is_err());
    let decoder = Path::new("decoder.rs");
    assert!(check_file(decoder, "pub struct FfmpegH264Decoder;").is_ok());
    assert!(check_file(decoder, "#[cfg(any(test, windows))] mod nested {}").is_err());
    assert!(check_file(decoder, "#[test] fn bypass() { prewarm_hw_decoder(); }").is_err());
}
