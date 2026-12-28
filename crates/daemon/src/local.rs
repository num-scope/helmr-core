#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[cfg(windows)]
pub fn spawn_detached(fake: bool) -> io::Result<OwnedHandle> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateProcessW, PROCESS_INFORMATION,
        STARTUPINFOW,
    };

    let exe: Vec<_> = std::env::current_exe()?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let args = if fake {
        "helmr-core daemon --fake"
    } else {
        "helmr-core daemon"
    };
    let mut line: Vec<_> = args.encode_utf16().chain([0]).collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // Redirecting stdio alone leaves inherited CLI pipes open until the daemon exits.
    // SAFETY: Both strings are NUL-terminated, the command line is writable, and
    // on success we take ownership of both handles returned by CreateProcessW.
    unsafe {
        if CreateProcessW(
            exe.as_ptr(),
            line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP,
            ptr::null(),
            ptr::null(),
            &startup,
            &mut process,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        drop(OwnedHandle::from_raw_handle(process.hThread));
        Ok(OwnedHandle::from_raw_handle(process.hProcess))
    }
}

#[cfg(windows)]
pub fn exited(child: &OwnedHandle) -> io::Result<bool> {
    use windows_sys::Win32::{
        Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::WaitForSingleObject,
    };
    // SAFETY: The process handle stays open for the duration of the poll.
    match unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(unix)]
type Connection = tokio::net::UnixStream;
#[cfg(windows)]
type Connection = tokio::net::windows::named_pipe::NamedPipeServer;

pub struct Listener {
    path: PathBuf,
    #[cfg(unix)]
    inner: tokio::net::UnixListener,
    #[cfg(windows)]
    inner: Connection,
    #[cfg(windows)]
    name: String,
}

impl Listener {
    #[cfg(unix)]
    pub fn bind(home: &Path) -> io::Result<Self> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let path = home.join("core.sock");
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if !meta.file_type().is_socket() {
                return Err(io::Error::other("unexpected file at socket path"));
            }
            fs::remove_file(&path)?;
        }
        let inner = tokio::net::UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok(Self { path, inner })
    }

    #[cfg(windows)]
    pub fn bind(home: &Path) -> io::Result<Self> {
        use tokio::net::windows::named_pipe::ServerOptions;
        let path = home.join("core.pipe");
        let id = uuid::Uuid::new_v4().simple().to_string();
        let name = format!(r"\\.\pipe\helmr-{id}");
        let inner = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&name)?;
        let tmp = home.join(&id);
        fs::write(&tmp, id)?;
        fs::rename(tmp, &path)?;
        Ok(Self { path, inner, name })
    }

    pub async fn accept(&mut self) -> io::Result<Connection> {
        #[cfg(unix)]
        return self.inner.accept().await.map(|(conn, _)| conn);
        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;
            self.inner.connect().await?;
            let next = ServerOptions::new()
                .reject_remote_clients(true)
                .create(&self.name)?;
            Ok(std::mem::replace(&mut self.inner, next))
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
pub async fn shutdown_signal() -> io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! { _=term.recv()=>{}, _=interrupt.recv()=>{} }
    Ok(())
}

#[cfg(windows)]
pub async fn shutdown_signal() -> io::Result<()> {
    tokio::signal::ctrl_c().await
}
