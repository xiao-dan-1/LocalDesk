use super::*;
use ::windows::{
    core::{HSTRING, PWSTR},
    Win32::{
        Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, ERROR_PIPE_BUSY},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT,
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            GetAce, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
            IsValidAcl, IsValidSid, ACCESS_ALLOWED_ACE, ACE_HEADER, DACL_SECURITY_INFORMATION,
            OWNER_SECURITY_INFORMATION, PSID, SID, TokenUser,
            TokenIntegrityLevel, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
            TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
        },
        System::{
            Pipes::{
                GetNamedPipeClientProcessId, GetNamedPipeClientSessionId, GetNamedPipeServerSessionId,
            },
            Threading::{
                GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    },
};
use std::{
    mem::{offset_of, size_of},
    os::windows::io::AsRawHandle,
    ptr,
};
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

struct PipeUser {
    session: u32,
    sid: String,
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

// SAFETY: sid must point to a complete SID in a live token or descriptor buffer.
unsafe fn sid_string(sid: PSID) -> anyhow::Result<String> {
    anyhow::ensure!(!sid.is_invalid() && unsafe { IsValidSid(sid) }.as_bool());
    let mut raw = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut raw)? };
    let _string = Local(HLOCAL(raw.0.cast()));
    Ok(unsafe { raw.to_string()? })
}

fn token_user(process: HANDLE) -> anyhow::Result<(Owned, String)> {
    // SAFETY: the process is borrowed. Only the new token handle is owned.
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
    let token = Owned(token);
    let data = token_info(&token, TokenUser)?;
    let sid = unsafe { sid_string((*data.as_ptr().cast::<TOKEN_USER>()).User.Sid)? };
    Ok((token, sid))
}

fn current() -> Result<PipeUser, IpcError> {
    let mut session = 0;
    // GetCurrentProcess returns a pseudo-handle which must not be closed.
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 {
        return Err(IpcError::Unauthorized);
    }
    let (_, sid) = token_user(unsafe { GetCurrentProcess() }).map_err(|_| IpcError::Unauthorized)?;
    Ok(PipeUser { session, sid })
}

fn authorize_client(pipe: &ServerStream, owner: &PipeUser) -> anyhow::Result<()> {
    let handle = HANDLE(pipe.as_raw_handle());
    let mut session = 0;
    let mut pid = 0;
    // SAFETY: the connected pipe is borrowed throughout both identity queries.
    let process = unsafe {
        GetNamedPipeClientSessionId(handle, &mut session)?;
        GetNamedPipeClientProcessId(handle, &mut pid)?;
        Owned(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?)
    };
    let (token, sid) = token_user(process.0)?;
    let level = token_info(&token, TokenIntegrityLevel)?;
    // SAFETY: the mandatory label and its SID remain backed by level.
    let integrity = unsafe {
        let label = (*level.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        anyhow::ensure!(!label.is_invalid() && IsValidSid(label).as_bool());
        let count = *GetSidSubAuthorityCount(label);
        anyhow::ensure!(count > 0);
        *GetSidSubAuthority(label, u32::from(count - 1))
    };
    evaluate_windows_client_policy(owner.session, session, &owner.sid, &sid, integrity)
        .map_err(anyhow::Error::msg)
}

// SAFETY: ace points into a live, validated ACL returned by GetSecurityInfo.
unsafe fn allowed_ace(ace: *mut std::ffi::c_void) -> anyhow::Result<(u8, String)> {
    anyhow::ensure!(!ace.is_null());
    let header = unsafe { ace.cast::<ACE_HEADER>().read_unaligned() };
    // Other ACE types may not have a SID at this offset.
    anyhow::ensure!(header.AceType == ACCESS_ALLOWED_ACE_TYPE);
    let size = usize::from(header.AceSize);
    const START: usize = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
    const FIXED: usize = START + offset_of!(SID, SubAuthority);
    anyhow::ensure!(size >= FIXED);
    let sid = unsafe { ace.cast::<u8>().add(START) };
    let count = unsafe { *sid.add(offset_of!(SID, SubAuthorityCount)) };
    anyhow::ensure!(FIXED + usize::from(count) * size_of::<u32>() <= size);
    let trustee = unsafe { sid_string(PSID(sid.cast()))? };
    Ok((header.AceType, trustee))
}

fn authorize_server(pipe: &NamedPipeClient, me: &PipeUser) -> anyhow::Result<()> {
    // Authenticate the already-open object. A Medium IL client must not need
    // permission to query an elevated server process or its access token.
    let handle = HANDLE(pipe.as_raw_handle());
    let mut session = 0;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let mut owner = PSID::default();
    let mut dacl = ptr::null_mut();
    // SAFETY: the descriptor owns the returned owner SID, ACL and ACEs.
    // Keep it alive until all SIDs have been copied, including on early errors.
    unsafe {
        GetNamedPipeServerSessionId(handle, &mut session)?;
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            Some(&mut descriptor),
        ).ok()?;
        anyhow::ensure!(!descriptor.is_invalid());
        let _descriptor = Local(HLOCAL(descriptor.0));
        let owner_sid = sid_string(owner)?;
        anyhow::ensure!(!dacl.is_null() && IsValidAcl(dacl).as_bool());
        let count = (*dacl).AceCount;
        let mut entries = Vec::with_capacity(usize::from(count));
        for index in 0..count {
            let mut ace = ptr::null_mut();
            GetAce(dacl, u32::from(index), &mut ace)?;
            entries.push(allowed_ace(ace)?);
        }
        evaluate_windows_server_policy(me.session, session, &me.sid, &owner_sid, &entries)
            .map_err(anyhow::Error::msg)
    }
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
    owner: PipeUser,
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
    owner: &PipeUser,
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
    ) -> Result<super::PeerAuth, IpcError> {
        self.pipe.connect().await?;
        // Keep ownership of the pipe name continuously, including while replying.
        let next = create(&self.endpoint, &self.owner, false)?;
        let stream = std::mem::replace(&mut self.pipe, next);
        let authorized = authorize_client(&stream, &self.owner).is_ok();
        Ok(super::peer::classify(stream, authorized))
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
    authorize_server(&stream, &me).map_err(|_| IpcError::Unauthorized)?;
    Ok(stream)
}

pub(super) async fn finish_reply(stream: &mut ServerStream) -> Result<(), IpcError> {
    wait_for_pipe_reader(stream).await;
    let _ = stream.disconnect();
    Ok(())
}
