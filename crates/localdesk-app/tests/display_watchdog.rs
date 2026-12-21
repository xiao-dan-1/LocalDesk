//! Exercise the actual hidden command. Only the pipe writer is killed.
use anyhow::{Context, Result};
use localdesk_capture_windows::display_mode::DisplayMode;
use serde_json::json;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
};

const ORIGINAL: DisplayMode = DisplayMode {
    width: 2560,
    height: 1440,
    refresh_hz: 200,
    bits_per_pel: 32,
    fixed_output: 0,
    orientation: 0,
};
const TARGET: DisplayMode = DisplayMode {
    width: 1920,
    height: 1080,
    ..ORIGINAL
};
const OTHER: DisplayMode = DisplayMode {
    width: 1600,
    height: 900,
    refresh_hz: 60,
    ..ORIGINAL
};

struct State(PathBuf);
impl Drop for State {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
#[derive(Debug, PartialEq)]
enum Exit {
    Normal,
    Crash,
    Manual,
    Pending,
    Update,
}

fn exercise(exit: Exit) -> Result<()> {
    let file =
        State(std::env::temp_dir().join(format!("localdesk-mode-{}-{exit:?}", std::process::id())));
    let set = |m| -> Result<()> { Ok(fs::write(&file.0, serde_json::to_vec_pretty(&m)?)?) };
    set(ORIGINAL)?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_localdesk"));
    cmd.args(["__display-restore-watchdog", "--mock-state-file"])
        .arg(&file.0)
        .stdout(Stdio::piped());
    let arm = json!({"cmd":"arm","device":"DISPLAY1","original":ORIGINAL,"applied":TARGET});
    #[cfg(unix)]
    let mut writer = if exit == Exit::Crash {
        let mut writer = Command::new("sh")
            .args([
                "-c",
                r#"echo "$1"; exec sleep 30"#,
                "holder",
                &arm.to_string(),
            ])
            .stdout(Stdio::piped())
            .spawn()?;
        cmd.stdin(writer.stdout.take().context("holder stdout")?);
        Some(writer)
    } else {
        None
    };
    if !cfg!(unix) || exit != Exit::Crash {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn()?;
    drop(cmd);
    let mut input = child.stdin.take();
    if let Some(pipe) = &mut input {
        writeln!(pipe, "{arm}")?;
    }
    let mut lines = BufReader::new(child.stdout.take().context("watchdog stdout")?).lines();
    assert_eq!(lines.next().transpose()?.as_deref(), Some("ARMED"));
    set(TARGET)?;
    match exit {
        Exit::Normal => {
            set(ORIGINAL)?;
            writeln!(
                input.as_mut().context("stdin")?,
                "{}",
                json!({"cmd":"disarm"})
            )?;
            assert_eq!(lines.next().transpose()?.as_deref(), Some("DISARMED"));
        }
        Exit::Manual => set(OTHER)?,
        Exit::Pending => {
            writeln!(
                input.as_mut().context("stdin")?,
                "{}",
                json!({"cmd":"update","applied":OTHER,"pending":true})
            )?;
            assert_eq!(lines.next().transpose()?.as_deref(), Some("UPDATED"));
        }
        Exit::Update => {
            writeln!(
                input.as_mut().context("stdin")?,
                "{}",
                json!({"cmd":"update","applied":OTHER})
            )?;
            assert_eq!(lines.next().transpose()?.as_deref(), Some("UPDATED"));
            set(OTHER)?;
        }
        Exit::Crash => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                let writer = writer.as_mut().context("pipe holder")?;
                writer.kill()?;
                assert_eq!(writer.wait()?.signal(), Some(9));
                eprintln!("writer terminated by SIGKILL");
            }
        }
    }
    drop(input);
    assert!(child.wait()?.success());
    let bytes = fs::read(&file.0)?;
    let actual: DisplayMode = serde_json::from_slice(&bytes)?;
    eprintln!("{exit:?} final={actual:?}");
    assert_eq!(
        actual,
        if exit == Exit::Manual {
            OTHER
        } else {
            ORIGINAL
        }
    );
    if matches!(exit, Exit::Normal | Exit::Manual) {
        assert_eq!(bytes, serde_json::to_vec_pretty(&actual)?);
    }
    Ok(())
}

#[test]
fn watchdog_disarm() -> Result<()> {
    exercise(Exit::Normal)
}
#[test]
fn watchdog_killed_writer() -> Result<()> {
    exercise(Exit::Crash)
}
#[test]
fn watchdog_preserves_user_mode() -> Result<()> {
    exercise(Exit::Manual)
}
#[test]
fn watchdog_updated_target() -> Result<()> {
    exercise(Exit::Update)
}

#[test]
fn watchdog_crash_during_update() -> Result<()> {
    exercise(Exit::Pending)
}
