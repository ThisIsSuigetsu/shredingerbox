//! A one-connection, headless UAC helper. The UI owns the connection for the
//! lifetime of the tunnel, whether started by UAC or the optional Windows service.
pub(crate) mod service;
use super::{Core, CoreParams};
use crate::{
    i18n::tr,
    settings::{Mode, Settings},
    system,
};
use rand::{distributions::Alphanumeric, Rng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

const TIMEOUT: Duration = Duration::from_secs(15);
const TOKEN_LEN: usize = 32;
const MAX_REQUEST: u64 = 32 * 1024 * 1024;

pub(super) struct Session {
    stream: TcpStream,
    stopped: std::sync::mpsc::Receiver<()>,
}

impl Session {
    pub(super) fn stop(self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Write);
        let _ = self.stopped.recv_timeout(Duration::from_secs(4));
    }
}

#[derive(Serialize, Deserialize)]
struct Request {
    settings: Settings,
    secret: String,
    port: u16,
}

fn token() -> String {
    rand::thread_rng()
        .sample_iter(Alphanumeric)
        .take(TOKEN_LEN)
        .map(char::from)
        .collect()
}

fn check_token(stream: &mut TcpStream, expected: &str) -> io::Result<()> {
    let mut bytes = [0; TOKEN_LEN];
    stream.read_exact(&mut bytes)?;
    if bytes != expected.as_bytes() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Invalid TUN session",
        ));
    }
    Ok(())
}

fn receive_request(port: u16, client: &str, server: &str) -> io::Result<(TcpStream, Request)> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.write_all(client.as_bytes())?;
    check_token(&mut stream, server)?;
    let mut length = [0; 8];
    stream.read_exact(&mut length)?;
    let length = u64::from_be_bytes(length);
    if length > MAX_REQUEST {
        return Err(io::Error::other("TUN configuration is too large"));
    }
    let request = serde_json::from_reader(BufReader::new((&mut stream).take(length)))?;
    Ok((stream, request))
}

// Bind before requesting elevation. Authenticate both ends before sending settings.
fn connect_helper(
    request: Request,
    launch: impl FnOnce(u16, &str, &str) -> io::Result<bool>,
) -> io::Result<TcpStream> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let client = token();
    let server = token();
    if !launch(port, &client, &server)? {
        return Err(io::Error::other(tr(
            "Запуск TUN не подтверждён",
            "TUN launch was not approved",
        )));
    }
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _)) => {
                // Winsock inherits FIONBIO from the listening socket. Only accept()
                // is polled; the handshake and the session reader wait for data.
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(Duration::from_secs(1)))?;
                if check_token(&mut stream, &client).is_err() {
                    continue;
                }
                stream.set_write_timeout(Some(TIMEOUT))?;
                stream.write_all(server.as_bytes())?;
                let bytes = serde_json::to_vec(&request)?;
                if bytes.len() as u64 > MAX_REQUEST {
                    return Err(io::Error::other("TUN configuration is too large"));
                }
                stream.write_all(&(bytes.len() as u64).to_be_bytes())?;
                stream.write_all(&bytes)?;
                stream.set_read_timeout(None)?;
                return Ok(stream);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(30))
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        tr(
            "Нет ответа от процесса TUN",
            "The TUN helper did not respond",
        ),
    ))
}

pub(super) async fn start(
    app: &AppHandle,
    core: &Core,
    settings: &Settings,
    generation: u64,
    allow_prompt: bool,
) -> Result<(), String> {
    let request = Request {
        settings: settings.clone(),
        secret: core.secret.clone(),
        port: core.api_port,
    };
    let stream = tauri::async_runtime::spawn_blocking(move || {
        connect_helper(request, |port, client, server| {
            service::launch(port, client, server, allow_prompt)
        })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    let reader = stream.try_clone().map_err(|e| e.to_string())?;
    let (on_stop, stopped) = std::sync::mpsc::channel();
    {
        let mut session = core.windows_tun.lock().unwrap();
        if core.generation() != generation {
            return Err(tr("Подключение отменено", "Connection cancelled").into());
        }
        *session = Some(Session { stream, stopped });
    }
    let handle = app.clone();
    let (finished, mut exit) = tokio::sync::oneshot::channel();
    let (spawned, mut pid) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let state = handle.state::<crate::AppState>();
        let mut last = String::new();
        let mut spawned = Some(spawned);
        for result in BufReader::new(reader).lines() {
            let line = match result {
                Ok(line) if line.trim().is_empty() => continue,
                Ok(line) => line,
                Err(e) => {
                    last = format!("{}: {e}", tr("Ошибка канала TUN", "TUN channel error"));
                    state.core.push_log(last.clone());
                    break;
                }
            };
            if let Some(sender) = spawned.take() {
                if let Some(id) = line
                    .strip_prefix("TUN ")
                    .and_then(|s| s.parse::<u32>().ok())
                {
                    let _ = sender.send(id);
                    continue;
                }
            }
            if state.core.generation() != generation {
                continue;
            }
            let detail = if line.starts_with("sing-box: exit code:") && !last.is_empty() {
                format!("{last} ({line})")
            } else {
                line.clone()
            };
            state.core.push_log(line.clone());
            let _ = handle.emit("core-log", &line);
            last = detail;
        }
        let _ = on_stop.send(());
        let mut session = state.core.windows_tun.lock().unwrap();
        if state.core.generation() == generation {
            session.take();
            state.core.mark_stopped();
            drop(session);
            crate::update_indicators(&handle);
            let _ = handle.emit("core-exit", serde_json::json!({"code": null, "last": last}));
        }
        let _ = finished.send(last);
    });
    // A successful UAC prompt alone does not mean the adapter was created.
    let mut child_id = None;
    let deadline = Instant::now() + Duration::from_secs(30);
    while core.generation() == generation && Instant::now() < deadline {
        if let Ok(last) = exit.try_recv() {
            return Err(if last.is_empty() {
                tr("Ядро TUN завершилось", "The TUN core exited").into()
            } else {
                last
            });
        }
        if child_id.is_none() {
            child_id = pid.try_recv().ok();
        }
        if child_id.is_some_and(|id| owns_controller(id, core.api_port))
            && core.generation() == generation
        {
            let session = core.windows_tun.lock().unwrap();
            if session.is_none() || core.generation() != generation {
                continue;
            }
            *core.mode.lock().unwrap() = Some(Mode::Tun);
            crate::traffic::spawn_counter(
                app.clone(),
                generation,
                core.api_port,
                core.secret.clone(),
            );
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if core.generation() == generation {
        core.stop();
    }
    Err(tr("Не удалось подключить TUN", "Could not connect TUN").into())
}

// Another session can already have a Clash controller on this port. Only the
// listener belonging to the child we launched counts as a successful start.
fn owns_controller(pid: u32, port: u16) -> bool {
    use windows_sys::Win32::{
        Foundation::ERROR_INSUFFICIENT_BUFFER, NetworkManagement::IpHelper::*,
        Networking::WinSock::AF_INET,
    };
    let mut size = 0;
    let mut table = Vec::<u32>::new();
    loop {
        let ptr = if table.is_empty() {
            std::ptr::null_mut()
        } else {
            table.as_mut_ptr().cast()
        };
        let err = unsafe {
            GetExtendedTcpTable(
                ptr,
                &mut size,
                0,
                AF_INET as u32,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if err == ERROR_INSUFFICIENT_BUFFER {
            table.resize((size as usize).div_ceil(4), 0);
            continue;
        }
        if err != 0 || table.is_empty() {
            return false;
        }
        // MIB_TCPTABLE_OWNER_PID starts with a DWORD count, then DWORD-aligned rows.
        let bytes = (table.len() - 1) * 4;
        let count = table[0] as usize;
        if count > bytes / std::mem::size_of::<MIB_TCPROW_OWNER_PID>() {
            return false;
        }
        let rows = unsafe {
            std::slice::from_raw_parts(table[1..].as_ptr().cast::<MIB_TCPROW_OWNER_PID>(), count)
        };
        return rows.iter().any(|r| {
            r.dwOwningPid == pid
                && u16::from_be(r.dwLocalPort as u16) == port
                && r.dwLocalAddr == u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets())
        });
    }
}

// The OS closes the last job handle on helper exit, including abnormal exit.
// Its child inherits membership in the job, but not the job handle.
fn contain_children() -> io::Result<()> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::{JobObjects::*, Threading::GetCurrentProcess},
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(job, GetCurrentProcess()) == 0
        {
            let error = io::Error::last_os_error();
            CloseHandle(job);
            return Err(error);
        }
    }
    Ok(())
}

fn run_core(stream: &mut TcpStream, request: Request) -> io::Result<()> {
    if request.settings.mode != Mode::Tun
        || request.port < 1024
        || request.secret.len() < 24
        || !request.secret.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(io::Error::other(
            "Invalid TUN settings or controller credentials",
        ));
    }
    // Never consume a caller-supplied executable, config path, raw sing-box
    // configuration or working directory with administrator rights.
    let config = Core::render_config(
        &request.settings,
        &CoreParams {
            api_port: request.port,
            secret: request.secret,
        },
    )
    .map_err(io::Error::other)?;
    let base =
        dirs::data_local_dir().ok_or_else(|| io::Error::other("Local AppData unavailable"))?;
    let work = tempfile::Builder::new()
        .prefix("ShredingerBox-TUN-")
        .tempdir_in(base)?;
    let binary = work.path().join("sing-box.exe");
    std::fs::copy(
        std::env::current_exe()?.with_file_name("sing-box.exe"),
        &binary,
    )?;
    let mut hash = Sha256::new();
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&binary)?;
    io::copy(&mut file, &mut hash)?;
    if format!("{:x}", hash.finalize()) != env!("SING_BOX_SHA256") {
        return Err(io::Error::other("sing-box.exe: SHA256 mismatch"));
    }
    contain_children()?;
    supervise(stream, &binary, work.path(), &config)
}

fn supervise(
    stream: &mut TcpStream,
    binary: &std::path::Path,
    work: &std::path::Path,
    config: &str,
) -> io::Result<()> {
    let (mut logs, writer) = io::pipe()?;
    let mut child = Command::new(binary)
        .current_dir(work)
        .args(["run", "--disable-color", "-c", "stdin"])
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        .spawn()?;
    writeln!(stream, "TUN {}", child.id())?;
    let mut output = stream.try_clone()?;
    let logger = std::thread::spawn(move || io::copy(&mut logs, &mut output));
    child.stdin.take().unwrap().write_all(config.as_bytes())?;
    stream.set_read_timeout(Some(Duration::from_millis(150)))?;
    let mut stop = [0];
    loop {
        if let Some(status) = child.try_wait()? {
            let _ = logger.join();
            if !status.success() {
                writeln!(stream, "sing-box: {status}")?;
            }
            return Ok(());
        }
        match stream.read(&mut stop) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            _ => {
                let _ = child.kill();
                child.wait()?;
                break;
            }
        }
    }
    let _ = logger.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_requested_helper_receives_the_configuration() {
        let secret = token();
        let request = Request {
            settings: Settings::default(),
            secret: secret.clone(),
            port: 9097,
        };
        let (sent, received) = std::sync::mpsc::channel();
        let mut session = connect_helper(request, |port, client, server| {
            let (client, server) = (client.to_owned(), server.to_owned());
            std::thread::spawn(move || {
                let mut other = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
                other.write_all(&[0; TOKEN_LEN]).unwrap();
                let mut byte = [0];
                assert_eq!(other.read(&mut byte).unwrap(), 0);
                let (mut stream, request) = receive_request(port, &client, &server).unwrap();
                sent.send(request.secret).unwrap();
                // Wait until the UI has finished connecting before starting the core.
                let mut ack = [0];
                stream.read_exact(&mut ack).unwrap();
                std::thread::sleep(Duration::from_millis(150));
                stream.write_all(b"TUN 42\n").unwrap();
            });
            Ok(true)
        })
        .unwrap();
        assert_eq!(received.recv_timeout(TIMEOUT).unwrap(), secret);
        session.write_all(b"1").unwrap();
        let mut line = String::new();
        BufReader::new(session).read_line(&mut line).unwrap();
        assert_eq!(line, "TUN 42\n");
    }

    #[test]
    fn denied_elevation_returns_without_opening_a_session() {
        let request = Request {
            settings: Settings::default(),
            secret: token(),
            port: 9097,
        };
        assert!(connect_helper(request, |_, _, _| Ok(false)).is_err());
    }

    #[test]
    fn disconnect_stops_only_the_launched_core() {
        let unrelated = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let unrelated_port = unrelated.local_addr().unwrap().port();
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let ui = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut helper, _) = listener.accept().unwrap();
        let config = serde_json::json!({"experimental": {"clash_api": {
            "external_controller": format!("127.0.0.1:{port}"), "secret": token()
        }}})
        .to_string();
        let binary = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("sing-box.exe");
        let worker =
            std::thread::spawn(move || supervise(&mut helper, &binary, dir.path(), &config));
        ui.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut reader = BufReader::new(ui);
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        let pid: u32 = first.trim().strip_prefix("TUN ").unwrap().parse().unwrap();
        let deadline = Instant::now() + TIMEOUT;
        while !owns_controller(pid, port) {
            assert!(Instant::now() < deadline, "core did not start");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!owns_controller(pid, unrelated_port));
        reader
            .get_ref()
            .shutdown(std::net::Shutdown::Write)
            .unwrap();
        worker.join().unwrap().unwrap();
        assert!(!owns_controller(pid, port));
        assert!(owns_controller(std::process::id(), unrelated_port));
    }
}

/// Dispatch before Tauri, single-instance handling, settings, or WebView2.
pub(crate) fn dispatch() -> bool {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--tun-service") => {
            service::dispatch();
            return true;
        }
        Some("--grant-tun-start") => {
            let sid = args.next().unwrap_or_default();
            std::process::exit(if service::grant_start(&sid).is_ok() {
                0
            } else {
                1
            });
        }
        Some("--tun-helper") => (),
        _ => return false,
    }
    let mut run = || -> io::Result<()> {
        let port: u16 = args
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| io::Error::other("Invalid port"))?;
        let client = args.next().unwrap_or_default();
        let server = args.next().unwrap_or_default();
        if !system::is_elevated()
            || client.len() != TOKEN_LEN
            || server.len() != TOKEN_LEN
            || args.next().is_some()
        {
            return Err(io::Error::other("Invalid TUN session"));
        }
        let (mut stream, request) = receive_request(port, &client, &server)?;
        if let Err(e) = run_core(&mut stream, request) {
            writeln!(stream, "{e}")?;
        }
        Ok(())
    };
    let _ = run();
    true
}
