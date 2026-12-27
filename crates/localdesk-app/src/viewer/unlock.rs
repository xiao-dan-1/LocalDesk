use anyhow::{Context, Result};
pub use localdesk_session::UnlockOptions;

pub async fn run_unlock(opts: UnlockOptions) -> Result<()> {
    let message = localdesk_session::run_unlock_with_password(opts, read_password_masked).await?;
    println!("Unlock succeeded: {message}");
    Ok(())
}

fn read_password_masked(host_name: &str) -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};

    let mut line = String::new();
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        stdin
            .lock()
            .read_line(&mut line)
            .context("read unlock password from stdin")?;
        return Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string());
    }

    eprint!("Password for remote host '{host_name}': ");
    let _ = std::io::stderr().flush();

    #[cfg(unix)]
    struct EchoGuard;
    #[cfg(unix)]
    impl EchoGuard {
        fn disable() -> Result<Self> {
            let status = std::process::Command::new("stty")
                .arg("-echo")
                .status()
                .context("disable terminal echo via stty")?;
            if !status.success() {
                anyhow::bail!("stty -echo failed with status {status}");
            }
            Ok(Self)
        }
    }
    #[cfg(unix)]
    impl Drop for EchoGuard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("stty").arg("echo").status();
        }
    }

    #[cfg(windows)]
    type EchoGuard = crate::win_console::ConsoleEchoGuard;

    #[cfg(any(unix, windows))]
    let _echo_guard = EchoGuard::disable()?;

    let read_res = stdin.lock().read_line(&mut line);
    eprintln!();
    read_res.context("read unlock password")?;
    Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string())
}
