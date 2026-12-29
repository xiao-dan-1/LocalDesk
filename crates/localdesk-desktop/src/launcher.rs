use crate::prefs::Prefs;
use anyhow::{ensure, Context, Result};
use localdesk_control::{hosts::normalize_fingerprint, identity::SecretToken};
use std::{net::SocketAddr, path::PathBuf, process::Stdio};
use tokio::{
    process::{Command, Child},
    io::AsyncWriteExt,
};
pub fn sibling() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("LOCALDESK_BIN") {
        return Ok(p.into());
    }
    Ok(
        std::env::current_exe()?
            .with_file_name(if cfg!(windows) { "localdesk.exe" } else { "localdesk" }),
    )
}

pub fn command(path: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(path);
    #[cfg(windows)] cmd.creation_flags(0x08000000);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd
}

pub struct ViewerLaunchRequest {
    pub addr: SocketAddr,
    pub fingerprint: Option<String>,
    pub alias: Option<String>,
    pub tofu: bool,
    pub token: Option<SecretToken>,
    pub options: Prefs,
    pub view_only: bool,
}

#[derive(Debug)]
pub struct LaunchSpec {
    pub args: Vec<String>,
    pub stdin_secret: Option<SecretToken>,
}

pub fn build_viewer_launch_spec(request: ViewerLaunchRequest) -> Result<LaunchSpec> {
    let ViewerLaunchRequest {
        addr,
        fingerprint,
        alias,
        tofu,
        token,
        options,
        view_only,
    } = request;
    ensure!(addr.port() != 0 && ! addr.ip().is_unspecified(), "无效地址");
    let mut args = vec!["viewer".to_owned(), addr.to_string()];
    if let Some(fp) = fingerprint {
        args.extend(["--fingerprint".into(), normalize_fingerprint(&fp)?]);
    } else {
        ensure!(tofu && token.is_some(), "首次连接需确认信任");
        args.push("--tofu".into());
    }
    if let Some(name) = alias {
        localdesk_transport::validate_host_alias(&name)?;
        args.push(format!("--alias={name}"));
    }
    for (enabled, key) in [
        (options.fullscreen, "--fullscreen"),
        (options.osd, "--osd"),
        (options.match_resolution, "--match-resolution"),
        (view_only, "--no-input"),
        (!options.auto_reconnect, "--no-reconnect"),
        (token.is_some(), "--token-stdin"),
    ] {
        if enabled {
            args.push(key.into())
        }
    }
    if let Some(secret) = &token {
        ensure!(
            ! args.iter().any(| a | a == secret.as_str() || a.strip_prefix("--alias=") ==
            Some(secret.as_str())), "不要将配对码用作别名"
        );
    }
    Ok(LaunchSpec {
        args,
        stdin_secret: token,
    })
}

pub async fn spawn_viewer(spec: LaunchSpec) -> Result<Child> {
    launch(sibling()?, spec).await
}

async fn launch(bin: PathBuf, spec: LaunchSpec) -> Result<Child> {
    let mut cmd = command(bin);
    cmd.args(spec.args);
    if spec.stdin_secret.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.kill_on_drop(true).spawn()?;
    if let Some(token) = spec.stdin_secret {
        let mut pipe = child.stdin.take().context("缺少匿名管道")?;
        pipe.write_all(token.as_str().as_bytes()).await?;
        pipe.write_all(b"\n").await?;
    }
    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> Result<ViewerLaunchRequest> {
        Ok(ViewerLaunchRequest {
            addr: "127.0.0.1:9443".parse()?,
            fingerprint: None,
            alias: Some("desk".into()),
            tofu: true,
            token: Some(SecretToken::new("test-canary".into())?),
            options: Prefs {
                fullscreen: true,
                osd: true,
                match_resolution: true,
                auto_reconnect: false,
                ..Prefs::default()
            },
            view_only: true,
        })
    }
    #[test]
    fn credential_never_in_args_or_debug() -> Result<()> {
        let spec = build_viewer_launch_spec(request()?)?;
        assert!(
            ! spec.args.iter().any(| s | s == "--token" || s.contains("test-canary"))
        );
        assert!(! format!("{spec:?}") .contains("test-canary"));
        for flag in [
            "--fullscreen",
            "--osd",
            "--match-resolution",
            "--no-input",
            "--no-reconnect",
            "--token-stdin",
            "--tofu",
        ] {
            assert!(spec.args.iter().any(| s | s == flag));
        }
        let mut saved = request()?;
        saved.token = None;
        saved.fingerprint = Some("ab".repeat(32));
        let spec = build_viewer_launch_spec(saved)?;
        assert!(
            spec.stdin_secret.is_none() && ! spec.args.iter().any(| s | s
            .contains("token") || s == "--tofu")
        );
        Ok(())
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn real_anonymous_pipe_closes_after_line() -> Result<()> {
        let mut spec = build_viewer_launch_spec(request()?)?;
        spec.args
            .splice(
                0..0,
                [
                    "-c".into(),
                    r#"read -r line && test "$line" = test-canary && ! read -r extra && test "${*#*test-canary}" = "$*""#
                        .into(),
                ],
            );
        let mut c = launch("/bin/sh".into(), spec).await?;
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), c.wait()). await
            ??.success()
        );
        Ok(())
    }
}
