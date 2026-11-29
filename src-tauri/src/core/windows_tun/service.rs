//! On-demand, one tunnel per service process. SCM enforces the installing
//! user's start permission. Installation and removal are handled by MSI.
use crate::i18n::tr;
use std::io::{self, Write};
use std::net::{Shutdown, TcpStream};
use std::ptr::{null, null_mut};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, DACL_SECURITY_INFORMATION},
    System::Services::*,
};

const NAME: windows_sys::core::PCWSTR = windows_sys::core::w!("ShredingerBoxTun");
static STOP: AtomicBool = AtomicBool::new(false);
static CONNECTION: Mutex<Option<TcpStream>> = Mutex::new(None);

struct Handle(SC_HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseServiceHandle(self.0);
        }
    }
}

fn open(access: u32) -> io::Result<Handle> {
    unsafe {
        let manager = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if manager.is_null() {
            return Err(io::Error::last_os_error());
        }
        let manager = Handle(manager);
        let service = OpenServiceW(manager.0, NAME, access);
        if service.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Handle(service))
    }
}

pub(crate) fn available() -> bool {
    compatible() && open(SERVICE_START).is_ok()
}

fn compatible() -> bool {
    use winreg::{
        enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY},
        RegKey,
    };
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(
            r"Software\ShredingerBox\TunService",
            KEY_READ | KEY_WOW64_64KEY,
        )
        .and_then(|key| key.get_value::<String, _>("Worker"))
        .is_ok_and(|id| id == concat!("1:", env!("SING_BOX_SHA256")))
}

pub(super) fn launch(
    port: u16,
    client: &str,
    server: &str,
    allow_prompt: bool,
) -> io::Result<bool> {
    let service = match open(SERVICE_START) {
        Ok(handle) if compatible() => handle,
        Ok(_) => {
            return Err(io::Error::other(tr(
                "Обнови службу TUN через Настройки",
                "Update the TUN service in Settings",
            )))
        }
        Err(e) if matches!(e.raw_os_error(), Some(1060 | 5)) => {
            if !allow_prompt {
                return Err(io::Error::other(tr(
                    "Для подключения TUN при входе установи службу.",
                    "Install the service to connect TUN at sign-in.",
                )));
            }
            return crate::system::launch_tun_helper(port, client, server);
        }
        Err(e) => return Err(e),
    };
    let args = [port.to_string(), client.to_owned(), server.to_owned()]
        .map(|s| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>());
    let pointers = args.each_ref().map(|s| s.as_ptr());
    // SCM may still be finishing the previous process after the socket closed.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if unsafe { StartServiceW(service.0, 3, pointers.as_ptr()) } != 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_SERVICE_ALREADY_RUNNING as i32) {
            return Err(e);
        }
        if std::time::Instant::now() >= until {
            return Err(io::Error::other(tr(
                "Служба TUN уже занята другим подключением",
                "The TUN service is already in use",
            )));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

// An MSI deferred action invokes this installed executable with the original
// installer's UserSID. No caller-supplied command, file path or service name.
pub(super) fn grant_start(sid: &str) -> io::Result<()> {
    struct Local(*mut std::ffi::c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            unsafe {
                LocalFree(self.0);
            }
        }
    }
    fn check(code: u32) -> io::Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(code as i32))
        }
    }
    if !sid.starts_with("S-1-") || sid.len() > 184 || sid.contains('\0') {
        return Err(io::Error::other("Invalid account SID"));
    }
    let text: Vec<u16> = sid.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut account = Local(null_mut());
        if ConvertStringSidToSidW(text.as_ptr(), &mut account.0) == 0 {
            return Err(io::Error::last_os_error());
        }
        let service = open(0x00060000)?; // READ_CONTROL | WRITE_DAC
        let mut descriptor = Local(null_mut());
        let mut existing = null_mut();
        check(GetSecurityInfo(
            service.0,
            SE_SERVICE,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut existing,
            null_mut(),
            &mut descriptor.0,
        ))?;
        let mut entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: SERVICE_QUERY_STATUS | SERVICE_START,
            grfAccessMode: GRANT_ACCESS,
            ..Default::default()
        };
        BuildTrusteeWithSidW(&mut entry.Trustee, account.0);
        let mut acl = null_mut();
        check(SetEntriesInAclW(1, &entry, existing, &mut acl))?;
        let _storage = Local(acl.cast());
        check(SetSecurityInfo(
            service.0,
            SE_SERVICE,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            acl,
            null(),
        ))?;
    }
    Ok(())
}

unsafe extern "system" fn control(
    code: u32,
    _: u32,
    _: *mut std::ffi::c_void,
    _: *mut std::ffi::c_void,
) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP.store(true, Ordering::Release);
            if let Some(s) = CONNECTION.lock().unwrap().as_ref() {
                let _ = s.shutdown(Shutdown::Both);
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn main(count: u32, argv: *mut *mut u16) {
    STOP.store(false, Ordering::Release);
    let handle = unsafe { RegisterServiceCtrlHandlerExW(NAME, Some(control), null_mut()) };
    if handle.is_null() {
        return;
    }
    let report = |state, accepted, error| unsafe {
        SetServiceStatus(
            handle,
            &SERVICE_STATUS {
                dwServiceType: SERVICE_WIN32_OWN_PROCESS,
                dwCurrentState: state,
                dwControlsAccepted: accepted,
                dwWin32ExitCode: error,
                ..Default::default()
            },
        )
    };
    report(
        SERVICE_RUNNING,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
        0,
    );
    let run = || -> io::Result<()> {
        if count != 4 || argv.is_null() {
            return Err(io::Error::other("Missing TUN session"));
        }
        let mut args = Vec::new();
        for &ptr in &unsafe { std::slice::from_raw_parts(argv, 4) }[1..] {
            if ptr.is_null() {
                return Err(io::Error::other("Missing argument"));
            }
            let length = (0..=super::TOKEN_LEN)
                .find(|&i| unsafe { *ptr.add(i) == 0 })
                .ok_or_else(|| io::Error::other("Invalid argument"))?;
            args.push(
                String::from_utf16(unsafe { std::slice::from_raw_parts(ptr, length) })
                    .map_err(io::Error::other)?,
            );
        }
        let port: u16 = args[0].parse().map_err(io::Error::other)?;
        if port < 1024
            || !args[1..].iter().all(|s| {
                s.len() == super::TOKEN_LEN && s.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        {
            return Err(io::Error::other("Invalid session"));
        }
        let (mut stream, request) = super::receive_request(port, &args[1], &args[2])?;
        *CONNECTION.lock().unwrap() = Some(stream.try_clone()?);
        if !STOP.load(Ordering::Acquire) {
            if let Err(e) = super::run_core(&mut stream, request) {
                writeln!(stream, "{e}")?;
            }
        }
        Ok(())
    };
    let result = run();
    CONNECTION.lock().unwrap().take();
    report(
        SERVICE_STOPPED,
        0,
        if result.is_ok() {
            0
        } else {
            ERROR_INVALID_DATA
        },
    );
}

pub(super) fn dispatch() {
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: NAME.cast_mut(),
            lpServiceProc: Some(main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];
    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr());
    }
}
