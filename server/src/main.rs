use common::Request;
use nix::sched::{setns, CloneFlags};
use nix::sys::socket::{accept, bind, listen, socket, AddressFamily, SockFlag, SockType, UnixAddr};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::{close, execvp, fork, ForkResult};

use std::ffi::{CString, CStr};
use std::fs::File;
use std::io::Read;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::Path;
use anyhow::Context;

fn main() -> anyhow::Result<()> {
    env_logger::init();
    let socket_path = Path::new("/mnt/wsl/wslexec.sock");

    if socket_path.exists() {
        std::fs::remove_file(socket_path).context("Failed to remove existing socket")?;
    }

    // nix 0.27 socket returns OwnedFd
    let socket_fd = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::empty(),
        None,
    ).context("Failed to create socket")?;

    let addr = UnixAddr::new(socket_path).context("Failed to create unix addr")?;
    bind(socket_fd.as_raw_fd(), &addr).context("Failed to bind socket")?;
    // listen expects AsFd, OwnedFd implements AsFd
    listen(&socket_fd, 10).context("Failed to listen on socket")?;

    // Set permissions to 777 so any distro user can connect
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(socket_path).context("Failed to get socket metadata")?.permissions();
    perms.set_mode(0o777);
    std::fs::set_permissions(socket_path, perms).context("Failed to set socket permissions")?;

    log::info!("Server listening on {:?}", socket_path);

    loop {
        // Reap any exited handler children so they don't linger as zombies.
        while matches!(
            waitpid(None, Some(WaitPidFlag::WNOHANG)),
            Ok(WaitStatus::Exited(..) | WaitStatus::Signaled(..))
        ) {}

        // accept returns Result<RawFd> (i32) in 0.27? Or OwnedFd?
        match accept(socket_fd.as_raw_fd()) {
            Ok(client_fd) => {
                match unsafe { fork() } {
                    Ok(ForkResult::Parent { child: _ }) => {
                        let _ = close(client_fd);
                    }
                    Ok(ForkResult::Child) => {
                        // We are in child.
                        close(socket_fd.as_raw_fd())?;
                        if let Err(e) = handle_client(client_fd) {
                             log::error!("Handler failed: {}", e);
                        }
                        std::process::exit(0);
                    }
                    Err(e) => {
                        log::error!("Fork failed: {}", e);
                        let _ = close(client_fd);
                    }
                }
            }
            Err(e) => {
                log::error!("Accept failed: {}", e);
                continue;
            }
        };
    }
}

fn handle_client(fd: i32) -> anyhow::Result<()> {
    let mut file = unsafe { File::from_raw_fd(fd) };

    // 1. Get Peer PID
    let peer_pid = match get_peer_pid(&file) {
        Ok(pid) => pid,
        Err(e) => {
            log::error!("Failed to get peer PID: {}", e);
            return Err(e);
        }
    };
    log::info!("Connection from PID: {}", peer_pid);

    // 2. Read Request
    let mut len_buf = [0u8; 4];
    if let Err(e) = file.read_exact(&mut len_buf) {
        log::error!("Failed to read length: {}", e);
        return Err(anyhow::Error::new(e));
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    let mut body_buf = vec![0u8; len];
    if let Err(e) = file.read_exact(&mut body_buf) {
        log::error!("Failed to read body: {}", e);
        return Err(anyhow::Error::new(e));
    }

    let req: Request = match serde_json::from_slice(&body_buf) {
        Ok(r) => r,
        Err(e) => {
            log::error!("Failed to parse request: {}", e);
            return Err(anyhow::Error::new(e));
        }
    };

    // 3. Enter Peer Mount Namespace
    // We open /proc/PID/ns/mnt and use setns to enter it.
    let mnt_ns_path = format!("/proc/{}/ns/mnt", peer_pid);
    let mnt_fd = File::open(&mnt_ns_path).context(format!("Failed to open mount ns: {}", mnt_ns_path))?;
    
    if let Err(e) = setns(&mnt_fd, CloneFlags::CLONE_NEWNS) {
        log::error!("Failed to setns (mnt): {}", e);
        return Err(anyhow::Error::new(e));
    }
    log::info!("Entered mount namespace of PID {}", peer_pid);

    // 4. Remount /proc (Fix for Root PID NS + Distro Mount NS)
    // We unshare mount namespace to make a private copy, then mount a fresh procfs.
    // This allows us to see our own process (Root PID NS) in /proc, even though we are in Distro Mount NS.
    use nix::sched::unshare;
    use nix::mount::{mount, MsFlags};

    if let Err(e) = unshare(CloneFlags::CLONE_NEWNS) {
        log::error!("Failed to unshare mount ns: {}", e);
        return Err(anyhow::Error::new(e));
    }

    let none: Option<&str> = None;
    // Make everything private to avoid propagating our /proc mount back 
    // (though we are in a new NS, usually good practice or required for some mounts)
    if let Err(e) = mount(none, "/", none, MsFlags::MS_REC | MsFlags::MS_PRIVATE, none) {
         log::error!("Failed to make mounts private: {}", e);
         return Err(anyhow::Error::new(e));
    }

    let proc_target = Path::new("/proc");
    // Mount proc. Source can be "proc".
    if let Err(e) = mount(Some("proc"), proc_target, Some("proc"), MsFlags::empty(), none) {
         log::error!("Failed to mount /proc: {}", e);
         return Err(anyhow::Error::new(e));
    }
    log::info!("Remounted /proc successfully");

    // 7. Change Directory to Client CWD
    if let Err(e) = std::env::set_current_dir(&req.cwd) {
        log::error!("Failed to set cwd to {}: {}", req.cwd, e);
        // Try fallback to /
        let _ = std::env::set_current_dir("/");
    }

    // 8. Build Exec Args
    let cmd = CString::new(req.cmd.clone()).unwrap();
    let args: Vec<CString> = req.args.iter()
        .map(|s| CString::new(s.clone()).unwrap())
        .collect();
    
    // Set Env
    for (k, v) in req.env {
        std::env::set_var(k, v);
    }
    
    // 9. IO Multiplexing / Shim Logic
    use nix::unistd::{pipe, dup2};
    use nix::poll::{poll, PollFd, PollFlags};
    use nix::sys::signal::{kill, Signal};
    use nix::sys::socket::{recv, MsgFlags};

    // Create pipes
    let (stdin_r, stdin_w) = pipe().context("pipe stdin")?;
    let (stdout_r, stdout_w) = pipe().context("pipe stdout")?;
    let (stderr_r, stderr_w) = pipe().context("pipe stderr")?;

    match unsafe { fork() } {
        Ok(ForkResult::Parent { child }) => {
            // SHIM PROCESS
            // Close unused ends
            close(stdin_r.as_raw_fd()).ok();
            close(stdout_w.as_raw_fd()).ok();
            close(stderr_w.as_raw_fd()).ok();

            // We need to poll:
            // 1. Client Socket (Read -> Stdin Pipe, OOB -> Signal)
            // 2. Stdout Pipe (Read -> Client Socket)
            // 3. Stderr Pipe (Read -> Client Socket)
            
            // Note: fd is the client socket
            let mut buf = [0u8; 4096];
            
            loop {
                // Check if child is alive
                use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
                match waitpid(child, Some(WaitPidFlag::WNOHANG)) {
                    Ok(WaitStatus::Exited(_, code)) => {
                        log::info!("Child exited with code {}", code);
                        break;
                    }
                    Ok(WaitStatus::Signaled(_, sig, _)) => {
                        log::info!("Child killed by signal {:?}", sig);
                        break;
                    }
                    Err(nix::errno::Errno::ECHILD) => break,
                    _ => {}
                }

                // PollFd::new expects &BorrowedFd
                // We create BorrowedFd from raw fd.
                let fd_borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
                let stdout_borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(stdout_r.as_raw_fd()) };
                let stderr_borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(stderr_r.as_raw_fd()) };

                // Note: poll() in nix 0.27 takes `&mut [PollFd]`.
                // PollFd structure might own the fd or borrow?
                // PollFd::new(fd: &'a F, events: PollFlags)
                let mut poll_fds = [
                    PollFd::new(&fd_borrowed, PollFlags::POLLIN | PollFlags::POLLPRI),
                    PollFd::new(&stdout_borrowed, PollFlags::POLLIN),
                    PollFd::new(&stderr_borrowed, PollFlags::POLLIN),
                ];

                if let Err(e) = poll(&mut poll_fds, 100) { // 100ms timeout to check waitpid
                     if e != nix::errno::Errno::EINTR {
                        log::error!("Poll error: {}", e);
                        break;
                     }
                }

                // Check Socket
                if let Some(revents) = poll_fds[0].revents() {
                    if revents.contains(PollFlags::POLLPRI) {
                        // OOB Data -> Signal
                        let mut oob_buf = [0u8; 1];
                        match recv(fd, &mut oob_buf, MsgFlags::MSG_OOB) {
                            Ok(n) if n > 0 => {
                                let sig_num = oob_buf[0] as i32;
                                log::info!("Received OOB signal: {}", sig_num);
                                if let Ok(sig) = Signal::try_from(sig_num) {
                                     let _ = kill(child, sig);
                                }
                            }
                            _ => {}
                        }
                    }
                    if revents.contains(PollFlags::POLLIN) {
                        // Regular Data -> Stdin
                        match nix::unistd::read(fd, &mut buf) {
                            Ok(0) => {
                                // EOF from client -> Close Stdin
                                close(stdin_w.as_raw_fd()).ok();
                            }
                            Ok(n) => {
                                let _ = nix::unistd::write(stdin_w.as_raw_fd(), &buf[..n]);
                            }
                            Err(_) => {}
                        }
                    }
                    if revents.contains(PollFlags::POLLHUP) {
                         close(stdin_w.as_raw_fd()).ok();
                    }
                }

                // Check Stdout
                if let Some(revents) = poll_fds[1].revents() {
                     if revents.contains(PollFlags::POLLIN) {
                        match nix::unistd::read(stdout_r.as_raw_fd(), &mut buf) {
                            Ok(n) if n > 0 => {
                                let _ = nix::unistd::write(fd, &buf[..n]);
                            }
                            _ => {}
                        }
                     }
                }

                // Check Stderr
                if let Some(revents) = poll_fds[2].revents() {
                     if revents.contains(PollFlags::POLLIN) {
                        match nix::unistd::read(stderr_r.as_raw_fd(), &mut buf) {
                            Ok(n) if n > 0 => {
                                let _ = nix::unistd::write(fd, &buf[..n]);
                            }
                            _ => {}
                        }
                     }
                }
            }
        }
        Ok(ForkResult::Child) => {
            // WORKER PROCESS
            // Close unused ends
            close(stdin_w.as_raw_fd()).ok();
            close(stdout_r.as_raw_fd()).ok();
            close(stderr_r.as_raw_fd()).ok();

            // Dup2
            dup2(stdin_r.as_raw_fd(), 0).expect("dup2 0");
            dup2(stdout_w.as_raw_fd(), 1).expect("dup2 0");
            dup2(stderr_w.as_raw_fd(), 2).expect("dup2 0");

            log::info!("Execing: {:?}", cmd);
            let args_ref: Vec<&CStr> = args.iter().map(|s| s.as_c_str()).collect();
            let _ = execvp(&cmd, &args_ref);
            eprintln!("Exec failed");
            std::process::exit(1);
        }
        Err(e) => {
            log::error!("Fork Shim failed: {}", e);
        }
    }
    
    Ok(())
}


fn get_peer_pid<F: std::os::unix::io::AsFd>(fd: &F) -> anyhow::Result<i32> {
    use nix::sys::socket::getsockopt;
    use nix::sys::socket::sockopt::PeerCredentials;
    
    let creds = getsockopt(fd, PeerCredentials)?;
    Ok(creds.pid() as i32)
}
