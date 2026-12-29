use super::*;
use ::windows::{
    core::{HSTRING, PWSTR},
    Win32::{
        Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, ERROR_PIPE_BUSY},
        Security::{
            Authorization::{
                ConvertSidToStringSidW,
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            GetTokenInformation, GetSidSubAuthority, GetSidSubAuthorityCount, TokenUser,
            TokenIntegrityLevel, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
            TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
        },
        System::{
            Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId},
            Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    },
};
use std::{mem::size_of, os::windows::io::AsRawHandle};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
// This one kernel32 entry point doesn't require the Remote Desktop SDK surface.
#[link(name = "kernel32")]
extern "system" {
    fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
}

struct Owned(HANDLE);
impl Drop for Owned {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct Local(HLOCAL);
impl Drop for Local {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(self.0);
        }
    }
}

struct Peer {
    session: u32,
    sid: String,
    integrity: u32,
}

fn token_info(
    token: &Owned,
    class: TOKEN_INFORMATION_CLASS,
) -> anyhow::Result<Vec<usize>> {
    let mut needed = 0;
    // SAFETY: first query obtains byte size. A word-aligned allocation keeps
    // both the fixed header and the variable-length SID alive for the caller.
    unsafe {
        let _ = GetTokenInformation(token.0, class, None, 0, &mut needed);
        anyhow::ensure!(
            needed as usize >= size_of::<TOKEN_USER>().max(size_of::<TOKEN_MANDATORY_LABEL>())
        );
        let mut data = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
        GetTokenInformation(
            token.0,
            class,
            Some(data.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )?;
        Ok(data)
    }
}

fn peer(pid: u32) -> anyhow::Result<Peer> {
    // SAFETY: retain both handles and backing buffers until all returned
    // pointers have been copied. SID strings are freed via LocalFree.
    unsafe {
        let process = Owned(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?);
        let mut session = 0;
        anyhow::ensure!(ProcessIdToSessionId(pid, &mut session) != 0);
        let mut token = HANDLE::default();
        OpenProcessToken(process.0, TOKEN_QUERY, &mut token)?;
        let token = Owned(token);
        let user = token_info(&token, TokenUser)?;
        let mut raw = PWSTR::null();
        ConvertSidToStringSidW(
            (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid,
            &mut raw,
        )?;
        let _string = Local(HLOCAL(raw.0.cast()));
        let sid = raw.to_string()?;
        let level = token_info(&token, TokenIntegrityLevel)?;
        let label = (*level.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(label);
        anyhow::ensure!(count > 0);
        let integrity = *GetSidSubAuthority(label, u32::from(count - 1));
        Ok(Peer { session, sid, integrity })
    }
}

fn current() -> Result<Peer, IpcError> {
    peer(std::process::id()).map_err(|_| IpcError::Unauthorized)
}

pub(super) fn endpoint(role: &str) -> Result<ControlEndpoint, IpcError> {
    Ok(ControlEndpoint(format!(r"\\.\pipe\localdesk-{role}-{}", current()?.sid)))
}

fn validate(endpoint: &ControlEndpoint) -> Result<(), IpcError> {
    if !endpoint
        .0
        .strip_prefix(r"\\.\pipe\")
        .is_some_and(|s| !s.is_empty() && !s.contains(['\\', '/', '\0']))
    {
        return Err(IpcError::BadRequest);
    }
    Ok(())
}

pub(super) type ServerStream = NamedPipeServer;
pub struct HostControlListener {
    pipe: NamedPipeServer,
    owner: Peer,
    endpoint: ControlEndpoint,
}

pub(super) fn bind_current(
    endpoint: ControlEndpoint,
) -> Result<HostControlListener, IpcError> {
    validate(&endpoint)?;
    let owner = current()?;
    let pipe = create(&endpoint, &owner, true)?;
    Ok(HostControlListener {
        pipe,
        owner,
        endpoint,
    })
}

fn create(
    endpoint: &ControlEndpoint,
    owner: &Peer,
    first: bool,
) -> Result<NamedPipeServer, IpcError> {
    let sddl = build_host_pipe_sddl(&owner.sid).map_err(|_| IpcError::Unauthorized)?;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: both security attributes and the SDDL allocation outlive
    // CreateNamedPipeW. Tokio sets FILE_FLAG_FIRST_PIPE_INSTANCE on first bind.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
            .map_err(|_| IpcError::Unauthorized)?;
        let _sd = Local(HLOCAL(descriptor.0));
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                &endpoint.0,
                std::ptr::addr_of_mut!(attrs).cast(),
            )
            .map_err(|e| {
                if first && e.kind() == io::ErrorKind::PermissionDenied {
                    IpcError::AlreadyRunning
                } else {
                    e.into()
                }
            })
    }
}

impl HostControlListener {
    pub(super) async fn accept_peer(
        &mut self,
    ) -> Result<(ServerStream, bool), IpcError> {
        self.pipe.connect().await?;
        // Keep ownership of the pipe name continuously, including while replying.
        let next = create(&self.endpoint, &self.owner, false)?;
        let stream = std::mem::replace(&mut self.pipe, next);
        let mut pid = 0;
        let authorized = unsafe {
            GetNamedPipeClientProcessId(HANDLE(stream.as_raw_handle()), &mut pid)
        }
            .is_ok()
            && peer(pid)
                .is_ok_and(|client| {
                    evaluate_windows_client_policy(
                            self.owner.session,
                            client.session,
                            &self.owner.sid,
                            &client.sid,
                            client.integrity,
                        )
                        .is_ok()
                });
        Ok((stream, authorized))
    }
}

pub(super) async fn connect(
    endpoint: &ControlEndpoint,
) -> Result<NamedPipeClient, IpcError> {
    validate(endpoint)?;
    let me = current()?;
    let stream = loop {
        match ClientOptions::new().open(&endpoint.0) {
            Ok(pipe) => break pipe,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
                tokio::time::sleep(Duration::from_millis(10)).await
            }
            Err(e) => return Err(e.into()),
        }
    };
    let mut pid = 0;
    unsafe { GetNamedPipeServerProcessId(HANDLE(stream.as_raw_handle()), &mut pid) }
        .map_err(|_| IpcError::Unauthorized)?;
    let server = peer(pid).map_err(|_| IpcError::Unauthorized)?;
    evaluate_windows_server_policy(me.session, server.session, &me.sid, &server.sid)
        .map_err(|_| IpcError::Unauthorized)?;
    Ok(stream)
}
