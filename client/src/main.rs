use clap::Parser;
use common::Request;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use anyhow::Context;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    if args.command.is_empty() {
        eprintln!("Usage: wslexec <command> [args...]");
        std::process::exit(1);
    }

    let socket_path = Path::new("/mnt/wsl/wslexec.sock");
    let mut stream = UnixStream::connect(socket_path)
        .context("Failed to connect to wslexec socket")?;

    let cwd = std::env::current_dir()?
        .to_string_lossy()
        .to_string();

    let env: HashMap<String, String> = std::env::vars().collect();

    let req = Request {
        cmd: args.command[0].clone(),
        args: args.command.clone(),
        cwd,
        env,
    };

    let body = serde_json::to_vec(&req)?;
    let len = body.len() as u32;

    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(&body)?;

    // Signal Handling
    use signal_hook::iterator::Signals;
    use std::os::unix::io::AsRawFd;
    use nix::sys::socket::{send, MsgFlags};

    let stream_sig = stream.try_clone()?;
    std::thread::spawn(move || {
        // Catch SIGINT, SIGTERM, SIGWINCH
        // Note: SIGWINCH for window resize if we support PTY later
        let mut signals = Signals::new(&[signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM]).expect("signals");
        for sig in signals.forever() {
            let sig_byte = [sig as u8];
            // Send OOB
            let fd = stream_sig.as_raw_fd();
            if let Err(e) = send(fd, &sig_byte, MsgFlags::MSG_OOB) {
                eprintln!("Failed to send signal: {}", e);
                break;
            }
        }
    });

    // Proxy IO
    // We need to read from stdin and write to socket
    // And read from socket and write to stdout
    // This requires threads or non-blocking IO.
    // Threads are easiest for simple sync IO.

    let mut stream_read = stream.try_clone()?;
    let mut stream_write = stream;

    // Thread to read socket -> stdout
    let t1 = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match stream_read.read(&mut buf) {
                Ok(0) => break, // EOF
                Ok(n) => {
                    let _ = std::io::stdout().write_all(&buf[..n]);
                    let _ = std::io::stdout().flush();
                }
                Err(_) => break,
            }
        }
    });

    // Main thread: read stdin -> socket
    // If the process is interactive, this matters.
    // However, if we just pipe, we might close the socket write side when stdin closes?
    // But if we are interactive shell?
    // Let's just loop.
    let mut buf = [0u8; 4096];
    loop {
        match std::io::stdin().read(&mut buf) {
            Ok(0) => break, // EOF
            Ok(n) => {
                if stream_write.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    
    // If stdin closes (EOF), we should maybe shutdown write?
    let _ = stream_write.shutdown(std::net::Shutdown::Write);

    // Wait for reader to finish (remote close)
    let _ = t1.join();

    Ok(())
}
