//! End-to-end checks: drive the same virtconsole and TCP backend as `run`.
use crate::{qemu, test::ChildGuard};
use std::{
    error::Error,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    process::{ChildStdin, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const TIMEOUT: Duration = Duration::from_secs(10);

struct Terminal {
    input: ChildStdin,
    output: Receiver<Vec<u8>>,
    pending: Vec<u8>,
}

impl Terminal {
    fn expect(&mut self, marker: &str, timeout: Duration) -> Result<String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pos) = self
                .pending
                .windows(marker.len())
                .position(|w| w == marker.as_bytes())
            {
                let response = String::from_utf8_lossy(&self.pending[..pos]).into_owned();
                self.pending.drain(..pos + marker.len());
                return Ok(response);
            }
            if self.pending.len() > 256 * 1024 {
                return Err("oversized console response".into());
            }
            let chunk = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|e| format!("waiting for {marker:?}: {e}"))?;
            std::io::stdout().write_all(&chunk)?;
            self.pending.extend(chunk);
            if self
                .pending
                .windows(6)
                .any(|s| s == b"PANIC:" || s == b"panic:")
            {
                return Err("guest panic".into());
            }
        }
    }

    fn check(&mut self, command: &str, expected: &str) -> Result<()> {
        write!(self.input, "{command}\r")?;
        let response = self.expect("ash> ", TIMEOUT)?;
        let (_, body) = response.split_once('\n').ok_or("missing command echo")?;
        if !body.contains(expected) {
            return Err(format!("{command}: expected {expected:?}, received {body:?}").into());
        }
        Ok(())
    }
}

fn echo(addr: SocketAddr) -> Result<()> {
    let mut stream = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    // Include NUL and span both the link MTU and the guest TCP buffer.
    let bytes: Vec<u8> = (0..=255).cycle().take(5888).collect();
    let mut reply = vec![0; bytes.len()];
    stream.write_all(&bytes)?;
    stream.read_exact(&mut reply)?;
    if reply != bytes {
        return Err("TCP echo mismatch".into());
    }
    Ok(())
}

pub fn run(release: bool) -> Result<()> {
    let mut options = qemu::Options::parse(&[])?;
    options.profile = qemu::Profile::Server;
    options.release = release;
    options.cmdline = "log=info".into();
    crate::build(release)?;
    crate::image::prepare(release, &options.cmdline, options.profile)?;
    let addr = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;
    options.echo_port = std::num::NonZeroU16::new(addr.port());
    let mut child = ChildGuard(
        qemu::command(&options)?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut stdout = child.0.stdout.take().unwrap();
    let (send, output) = mpsc::sync_channel(16);
    thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 || send.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut term = Terminal {
        input: child.0.stdin.take().unwrap(),
        output,
        pending: Vec::new(),
    };
    let boot = term.expect("ash> ", Duration::from_secs(90))?;
    for marker in [
        "init: profile server",
        "(ext4, ro), /etc/motd verified",
        "netd: DHCPv4 lease ",
    ] {
        if !boot.contains(marker) {
            return Err(format!("missing {marker}").into());
        }
    }
    term.check("mount", "dev.blk.0 on / type ext4 (ro)")?;
    term.check("ls /etc", "motd")?;
    echo(addr)?;
    term.check("cat /etc/motd", "Welcome to Axon")?;
    term.check("cat /missing", "NotFound")?;
    echo(addr)?;
    term.input.write_all(b"exit\r")?;
    let stopped = term.expect("Service host stopped", TIMEOUT)?;
    if !stopped.contains("status=0 exit=0") {
        return Err("unclean guest shutdown".into());
    }
    let deadline = Instant::now() + TIMEOUT;
    while child.0.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            return Err("QEMU shutdown timed out".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    if !child.0.wait()?.success() {
        return Err("QEMU failed".into());
    }
    println!("\nSERVER PASS: ext4, DHCP, ash and two TCP echo connections");
    Ok(())
}
