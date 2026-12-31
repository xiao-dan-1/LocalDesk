use anyhow::{Context, Result};
pub use localdesk_session::UnlockOptions;

pub async fn run_unlock(opts: UnlockOptions) -> Result<()> {
    let message = localdesk_session::run_unlock_with_password(opts, read_password_masked).await?;
    println!("Unlock succeeded: {message}");
    Ok(())
}

fn password_line(line: &mut str, read: std::io::Result<usize>) -> Result<String> {
    let line = crate::PasswordScrub(line);
    read.context("read unlock password")?;
    Ok(line.0.trim_end_matches(['\r', '\n']).to_owned())
}

#[test]
fn read_error_wipes_partial_password() {
    let mut line = String::from("partial");
    assert!(password_line(&mut line, Err(std::io::Error::other("read failed"))).is_err());
    assert_eq!(line.as_bytes(), &[0; 7]);
}

fn read_password_masked(host_name: &str) -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};

    let mut line = String::new();
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let read = stdin.lock().read_line(&mut line);
        return password_line(&mut line, read);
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
    password_line(&mut line, read_res)
}
