use crate::Result;
use clap::{Parser, Subcommand, ValueEnum};
use localdesk_proto::{
    keymap::web_code_to_hid, MouseButton, PointerAction, MAX_CLIPBOARD_TEXT_BYTES,
};
use localdesk_session::{ClientSessionHandle, FileKnownHostStore, KnownHostStore, UnlockOptions};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    io::{self, BufRead},
    path::PathBuf,
};

#[derive(Parser)]
#[command(
    name = "localdesk-ctl",
    about = "LAN desktop automation. Every connection takes the single active session, including observe mode."
)]
pub struct Cli {
    #[arg(long, global = true)]
    pub json: bool,
    #[arg(long, global = true)]
    pub tofu: bool,
    #[arg(long, global = true)]
    pub fingerprint: Option<String>,
    #[arg(long, global = true)]
    token_stdin: bool,
    #[cfg(unix)]
    #[arg(long, global = true)]
    token_fd: Option<u32>,
    /// Explicit permission for one-shot writes. Agent requires --mode control.
    #[arg(long, global = true)]
    pub control: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Clone, Copy, ValueEnum, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AgentMode {
    Observe,
    Control,
}

#[derive(Subcommand)]
pub enum Command {
    Status {
        target: String,
    },
    Monitors {
        target: String,
    },
    Key {
        target: String,
        #[arg(long)]
        code: String,
        #[arg(long, default_value = "tap")]
        action: String,
    },
    Click {
        target: String,
        #[arg(long)]
        x: f64,
        #[arg(long)]
        y: f64,
        #[arg(long, default_value = "left")]
        button: String,
    },
    Clipboard {
        target: String,
        #[command(subcommand)]
        op: Clipboard,
    },
    Screenshot {
        target: String,
        #[arg(long)]
        out: PathBuf,
    },
    Agent {
        target: String,
        #[arg(long, value_enum, default_value = "observe")]
        mode: AgentMode,
    },
}

#[derive(Subcommand)]
pub enum Clipboard {
    Get,
    Set { text: String },
}

impl Command {
    fn target(&self) -> &str {
        match self {
            Self::Status { target }
            | Self::Monitors { target }
            | Self::Key { target, .. }
            | Self::Click { target, .. }
            | Self::Clipboard { target, .. }
            | Self::Screenshot { target, .. }
            | Self::Agent { target, .. } => target,
        }
    }
    pub fn request(&self, control: bool) -> Result<Option<Request>> {
        let v = match self {
            Self::Status { .. } => json!({"cmd":"status"}),
            Self::Monitors { .. } => json!({"cmd":"monitors"}),
            Self::Key { code, action, .. } => json!({"cmd":"key","code":code,"action":action}),
            Self::Click { x, y, button, .. } => json!({"cmd":"click","x":x,"y":y,"button":button}),
            Self::Clipboard {
                op: Clipboard::Get, ..
            } => json!({"cmd":"clipboard_get"}),
            Self::Clipboard {
                op: Clipboard::Set { text },
                ..
            } => json!({"cmd":"clipboard_set","text":text}),
            Self::Screenshot { .. } | Self::Agent { .. } => return Ok(None),
        };
        let mode = if control {
            AgentMode::Control
        } else {
            AgentMode::Observe
        };
        mode.authorize(&v).map(Some)
    }
}

fn credential(mut reader: impl BufRead) -> Result<String> {
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|_| "ERR_TOKEN")?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

fn select_token(explicit: Option<String>, saved: Option<&str>) -> Result<String> {
    let token = explicit.or_else(|| saved.map(str::to_owned)).ok_or("ERR_TOKEN")?;
    localdesk_transport::validate_pairing_token(&token).map_err(|_| "ERR_TOKEN")?;
    Ok(token)
}

#[test]
fn n3_explicit_precedence() {
    let saved = Some("saved");
    for bad in ["", "bad token", "bad\n"] {
        assert_eq!(select_token(Some(bad.into()), saved), Err("ERR_TOKEN"));
    }
    assert_eq!(select_token(Some("new".into()), saved).as_deref(), Ok("new"));
    assert_eq!(select_token(None, saved).as_deref(), Ok("saved"));
}

impl Cli {
    pub fn options(&self) -> Result<UnlockOptions> {
        let kh = FileKnownHostStore.load().map_err(|_| "ERR_KNOWN_HOSTS")?;
        let target = self.command.target();
        let addr = target
            .parse()
            .ok()
            .or_else(|| kh.as_ref()?.find_by_alias(target).map(|(addr, _)| addr))
            .ok_or("ERR_TARGET")?;
        let saved = kh.as_ref().and_then(|kh| kh.get(&addr));
        if saved.is_none() && !self.tofu && self.fingerprint.is_none() {
            return Err("ERR_UNTRUSTED_HOST");
        }
        let token = select_token(self.explicit_token()?, saved.map(|e| e.token.as_str()))?;
        Ok(UnlockOptions {
            addr,
            fingerprint: self.fingerprint.clone(),
            token: Some(token),
            alias: None,
            tofu: self.tofu,
            persist_known_host: true,
        })
    }
    fn explicit_token(&self) -> Result<Option<String>> {
        #[cfg(unix)]
        if self.token_fd.is_some() {
            return self.inherited_token().map(Some);
        }
        if self.token_stdin {
            return credential(io::stdin().lock()).map(Some);
        }
        match std::env::var("LOCALDESK_TOKEN") {
            Ok(token) => Ok(Some(token)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err("ERR_TOKEN"),
        }
    }
    #[cfg(unix)]
    fn inherited_token(&self) -> Result<String> {
        if let Some(fd) = self.token_fd {
            let file = std::fs::File::open(format!("/dev/fd/{fd}")).map_err(|_| "ERR_TOKEN")?;
            return credential(io::BufReader::new(file));
        }
        Err("ERR_TOKEN")
    }
}

pub enum Request {
    Status,
    Monitors,
    ClipboardGet,
    Write(Write),
}
pub enum Write {
    Key(u32, Option<bool>),
    Move(f32, f32),
    Click(MouseButton, (f32, f32)),
    Pointer(PointerAction, Option<(f32, f32)>),
    Release,
    Clipboard(String),
    Switch(u32),
}
const INVALID: &str = "ERR_INVALID_ARGUMENT";
fn position(v: &Value) -> Result<(f32, f32)> {
    let coordinate = |key: &str| {
        v[key]
            .as_f64()
            .filter(|n| (0.0..=1.0).contains(n))
            .map(|n| n as f32)
            .ok_or(INVALID)
    };
    Ok((coordinate("x")?, coordinate("y")?))
}

impl AgentMode {
    // Only a validated Write can access the control handle. Gate before decoding arguments.
    pub fn authorize(self, v: &Value) -> Result<Request> {
        let cmd = ["cmd", "op", "method", "command", "type"]
            .iter()
            .find_map(|k| v[*k].as_str())
            .ok_or(INVALID)?;
        match cmd {
            "status" => return Ok(Request::Status),
            "monitors" => return Ok(Request::Monitors),
            "clipboard_get" => return Ok(Request::ClipboardGet),
            _ if self == Self::Observe => return Err("ERR_MODE_READONLY"),
            _ => {}
        }
        let args = v.get("params").or_else(|| v.get("args")).unwrap_or(v);
        let button = || match args.get("button").map_or(Some("left"), Value::as_str) {
            Some("left") => Ok(MouseButton::Left),
            Some("right") => Ok(MouseButton::Right),
            Some("middle") => Ok(MouseButton::Middle),
            _ => Err(INVALID),
        };
        let pos = || {
            if args.get("x").is_some() || args.get("y").is_some() {
                position(args).map(Some)
            } else {
                Ok(None)
            }
        };
        let delta = |key: &str| {
            args[key]
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .ok_or(INVALID)
        };
        Ok(Request::Write(match cmd {
            "key" => {
                let code = args["code"]
                    .as_str()
                    .and_then(web_code_to_hid)
                    .ok_or(INVALID)?;
                let pressed = match args.get("action").map_or(Some("tap"), Value::as_str) {
                    Some("tap") => None,
                    Some("down") => Some(true),
                    Some("up") => Some(false),
                    _ => return Err(INVALID),
                };
                Write::Key(code, pressed)
            }
            "click" => Write::Click(button()?, position(args)?),
            "mouse_move" => {
                let (x, y) = position(args)?;
                Write::Move(x, y)
            }
            "mouse_button" => Write::Pointer(
                PointerAction::Button {
                    button: button()?,
                    pressed: args["pressed"].as_bool().ok_or(INVALID)?,
                },
                pos()?,
            ),
            "mouse_wheel" => Write::Pointer(
                PointerAction::Wheel {
                    dx: delta("dx")?,
                    dy: delta("dy")?,
                },
                pos()?,
            ),
            "release_all" => Write::Release,
            "clipboard_set" => Write::Clipboard(
                args["text"]
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= MAX_CLIPBOARD_TEXT_BYTES)
                    .ok_or(INVALID)?
                    .to_owned(),
            ),
            "switch_monitor" => Write::Switch(
                args["index"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or(INVALID)?,
            ),
            _ => return Err("ERR_UNKNOWN_COMMAND"),
        }))
    }
}

impl Write {
    pub fn queue(self, h: &ClientSessionHandle) -> bool {
        match self {
            Self::Key(code, Some(pressed)) => h.send_key(code, pressed),
            Self::Key(code, None) => h.send_key(code, true) && h.send_key(code, false),
            Self::Move(x, y) => h.send_mouse_move(x, y),
            Self::Click(button, pos) => [true, false].into_iter().all(|pressed| {
                h.send_pointer_action(PointerAction::Button { button, pressed }, Some(pos))
            }),
            Self::Pointer(action, pos) => h.send_pointer_action(action, pos),
            Self::Release => h.release_all_inputs(),
            Self::Clipboard(text) => h.send_clipboard_text(text),
            Self::Switch(index) => h.switch_monitor(index),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn readonly_rejects_every_write_before_validation() {
        for cmd in [
            "key",
            "click",
            "mouse_move",
            "mouse_button",
            "mouse_wheel",
            "release_all",
            "clipboard_set",
            "switch_monitor",
        ] {
            assert!(
                matches!(
                    AgentMode::Observe.authorize(&json!({"cmd":cmd})),
                    Err("ERR_MODE_READONLY")
                ),
                "{cmd}"
            );
        }
        assert!(matches!(
            AgentMode::Observe.authorize(&json!({"cmd":"status"})),
            Ok(Request::Status)
        ));
    }
    #[test]
    fn invalid_input_and_implicit_writes_are_rejected_before_connection() {
        for v in [
            json!({"cmd":"click","x":1.1,"y":0}),
            json!({"cmd":"key","code":"bogus"}),
            json!({"cmd":"mouse_button","pressed":1}),
        ] {
            assert!(AgentMode::Control.authorize(&v).is_err());
        }
        let cli = Cli::try_parse_from(["ctl", "key", "127.0.0.1:1", "--code", "KeyA"]).unwrap();
        assert!(cli.command.request(cli.control).is_err());
    }
}

#[test]
fn explicit_control_and_stdin() {
    let parsed = Cli::try_parse_from(["ctl", "--control", "--token-stdin", "key", "target", "--code", "KeyA"]).unwrap();
    assert!(parsed.token_stdin);
    assert_eq!(credential(&b"fixture\r\n"[..]).unwrap(), "fixture");
    assert!(matches!(parsed.command.request(parsed.control), Ok(Some(Request::Write(_)))));
    assert!(matches!(parsed.command.request(false), Err("ERR_MODE_READONLY")));
    let agent = Cli::try_parse_from(["ctl", "agent", "target", "--mode", "control"]).unwrap();
    assert!(matches!(agent.command, Command::Agent {mode: AgentMode::Control, ..}));
}

#[cfg(test)]
#[test]
fn pbt_cli_arguments() {
    crate::pbt::check(|case| {
        let x = case.at(0) % 4;
        let cli = Cli::try_parse_from(["ctl", "--control", "click", "target", "--x", &x.to_string(), "--y", "0"]).unwrap();
        assert_eq!(cli.command.request(cli.control).is_ok(), x <= 1);
    });
}
