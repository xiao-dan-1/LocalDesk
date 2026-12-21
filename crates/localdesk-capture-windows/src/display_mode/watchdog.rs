//! A private pipe is the lifetime token. Never infer liveness from a PID.
use super::{restore, DisplayMode, DisplayModeApi, Watchdog};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

#[derive(Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "lowercase")]
enum Message {
    Arm {
        device: String,
        original: DisplayMode,
        applied: DisplayMode,
    },
    Update {
        applied: DisplayMode,
        #[serde(default)]
        pending: bool,
    },
    Disarm,
}

struct Pipe {
    child: Child,
    input: Option<ChildStdin>,
    replies: mpsc::Receiver<String>,
}

impl Pipe {
    fn exchange(&mut self, msg: Message, expect: &str) -> Result<()> {
        let input = self.input.as_mut().context("missing watchdog pipe")?;
        serde_json::to_writer(&mut *input, &msg)?;
        input.write_all(b"\n")?;
        input.flush()?;
        let ack = self
            .replies
            .recv_timeout(Duration::from_secs(5))
            .context("watchdog acknowledgment")?;
        if ack != expect {
            bail!("watchdog expected {expect}, got {ack}");
        }
        Ok(())
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        // EOF also protects unwinding between arm and recording the override.
        drop(self.input.take());
        let _ = self.child.wait();
    }
}

#[derive(Default)]
pub struct ProcessWatchdog {
    pipe: Option<Pipe>,
}

impl Watchdog for ProcessWatchdog {
    fn arm(&mut self, device: &str, original: DisplayMode, applied: DisplayMode) -> Result<()> {
        if self.pipe.is_some() {
            bail!("watchdog already armed");
        }
        let mut cmd = Command::new(std::env::current_exe()?);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
        }
        let mut child = cmd
            .arg("__display-restore-watchdog")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take();
        let (tx, replies) = mpsc::channel();
        let mut pipe = Pipe {
            child,
            input,
            replies,
        };
        let output = pipe.child.stdout.take().context("watchdog stdout")?;
        std::thread::Builder::new()
            .name("display-acks".into())
            .spawn(move || {
                for line in BufReader::new(output).lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            })?;
        if let Err(err) = pipe.exchange(
            Message::Arm {
                device: device.into(),
                original,
                applied,
            },
            "ARMED",
        ) {
            // No change was attempted, even if the child stalled in initialization.
            let _ = pipe.child.kill();
            return Err(err);
        }
        self.pipe = Some(pipe);
        Ok(())
    }

    fn update(&mut self, applied: DisplayMode, pending: bool) -> Result<()> {
        self.pipe
            .as_mut()
            .context("watchdog not armed")?
            .exchange(Message::Update { applied, pending }, "UPDATED")?;
        Ok(())
    }

    fn disarm(&mut self) -> Result<()> {
        if let Some(mut pipe) = self.pipe.take() {
            pipe.exchange(Message::Disarm, "DISARMED")?;
        }
        Ok(())
    }
}

struct MockFile(PathBuf);
impl DisplayModeApi for MockFile {
    fn current_mode(&mut self) -> Result<DisplayMode> {
        Ok(serde_json::from_slice(&std::fs::read(&self.0)?)?)
    }
    fn enumerate_modes(&mut self) -> Result<Vec<DisplayMode>> {
        Ok(vec![self.current_mode()?])
    }
    fn test_mode(&self, _: DisplayMode) -> Result<()> {
        Ok(())
    }
    fn apply_mode(&mut self, m: DisplayMode) -> Result<()> {
        Ok(std::fs::write(&self.0, serde_json::to_vec(&m)?)?)
    }
}

fn acknowledge(reply: &str) -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{reply}")?;
    out.flush()?;
    Ok(())
}

pub fn run(mock: Option<&Path>) -> Result<()> {
    #[cfg(not(windows))]
    if mock.is_none() {
        bail!("native display watchdog requires Windows");
    }
    let mut lines = std::io::stdin().lock().lines();
    let first = lines.next().context("arm required")??;
    let Message::Arm {
        device,
        original,
        applied,
    } = serde_json::from_str(&first)?
    else {
        bail!("arm required")
    };
    if let Some(path) = mock {
        return watch(MockFile(path.into()), original, applied, lines);
    }
    #[cfg(windows)]
    {
        watch(super::gdi::Gdi::new(&device)?, original, applied, lines)
    }
    #[cfg(not(windows))]
    bail!("native display watchdog requires Windows ({device})")
}

fn watch(
    mut api: impl DisplayModeApi,
    original: DisplayMode,
    mut applied: DisplayMode,
    lines: impl Iterator<Item = std::io::Result<String>>,
) -> Result<()> {
    // The Windows backend caches its own exact ENUM_CURRENT_SETTINGS record here.
    if api.current_mode()? != original {
        bail!("display changed before arm");
    }
    acknowledge("ARMED")?;
    let mut previous = None;
    for line in lines {
        let Ok(line) = line else { break };
        match serde_json::from_str::<Message>(&line) {
            Ok(Message::Update {
                applied: next,
                pending,
            }) => {
                previous = pending.then_some(applied);
                applied = next;
                if acknowledge("UPDATED").is_err() {
                    break;
                }
            }
            Ok(Message::Disarm) => return acknowledge("DISARMED"),
            _ => break,
        }
    }
    if let Some(prior) = previous {
        if api.current_mode()? == prior {
            applied = prior;
        }
    }
    // Immediate commands have no telemetry subscriber. Keep manual changes visible on stderr.
    let current = api.current_mode()?;
    if current != original && current != applied {
        eprintln!("warning: preserving user display change {current:?}");
    }
    let changed = restore(&mut api, original, applied)?;
    eprintln!("display watchdog EOF restored={changed} original={original:?} applied={applied:?}");
    Ok(())
}
