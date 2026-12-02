//! `cairn start` (also what a bare `cairn` does): the one command that takes
//! a machine from "nothing running" to "the console is open".
//!
//! Starting Cairn used to be a sequence the user had to get right:
//! `cairn init`, then `cairn daemon` in a terminal that had to stay open,
//! then open http://127.0.0.1:17778 by hand, hoping the daemon was up by
//! then. The installer, tray and clone-and-go each re-implemented their own
//! version of that dance with their own timeouts. This module is the single
//! implementation:
//!
//! 1. console already answers as a cairn console → just open it;
//! 2. otherwise make sure the store exists, spawn `cairn daemon` detached
//!    (no console window, survives this process, stderr appended to
//!    `<home>/daemon.log`), and wait until the console answers;
//! 3. open the console in the default browser (`--no-open` skips it);
//! 4. if it never comes up, say why: the tail of daemon.log, or the
//!    process that is squatting on the port.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What is on the console port right now.
#[derive(Debug, PartialEq, Eq)]
pub enum Probe {
    /// Nothing is listening.
    Down,
    /// A cairn console answered (its page carries the per-launch token).
    Cairn,
    /// Something answered, but it is not a cairn console.
    Foreign,
}

fn resolve(addr: &str) -> Option<SocketAddr> {
    addr.to_socket_addrs().ok()?.next()
}

/// Probe `ui_addr`: connect, `GET /`, and look for the console token.
pub fn probe(ui_addr: &str) -> Probe {
    let Some(sock) = resolve(ui_addr) else {
        return Probe::Down;
    };
    let Ok(mut s) = TcpStream::connect_timeout(&sock, Duration::from_millis(400)) else {
        return Probe::Down;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    if s.write_all(
        format!("GET / HTTP/1.1\r\nHost: {ui_addr}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .is_err()
    {
        return Probe::Foreign;
    }
    let mut buf = Vec::new();
    let _ = s.take(512 * 1024).read_to_end(&mut buf);
    let page = String::from_utf8_lossy(&buf);
    if crate::stop::token_from_page(&page).is_some() {
        Probe::Cairn
    } else if buf.is_empty() {
        // accepted then closed with nothing: a daemon still booting its
        // router, or a dying one. Neither is "foreign" yet.
        Probe::Down
    } else {
        Probe::Foreign
    }
}

/// Last `n` lines of the daemon log, for "it did not start — here is why".
fn log_tail(log: &Path, n: usize) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(log) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|l| l.to_string())
        .collect()
}

/// Spawn `<this exe> --home <home> daemon` fully detached.
fn spawn_daemon(home: &Path, ctl_addr: &str, ui_addr: &str) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    std::fs::create_dir_all(home)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("daemon.log"))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--home")
        .arg(home)
        .arg("daemon")
        .arg("--ctl-addr")
        .arg(ctl_addr)
        .arg("--ui-addr")
        .arg(ui_addr)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        // own process group: a ctrl-c in the shell that ran `cairn start`
        // must not take the daemon down with it
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    // dropping the Child does not kill it on any platform
    cmd.spawn()?;
    Ok(())
}

/// Open `url` in the default browser. Best effort: failure just means the
/// user clicks the printed link.
pub fn open_browser(url: &str) -> bool {
    #[cfg(windows)]
    let r = {
        use std::os::windows::process::CommandExt;
        // `explorer <url>` avoids cmd's `start` quoting rules entirely
        std::process::Command::new("explorer")
            .arg(url)
            .creation_flags(0x0800_0000)
            .spawn()
    };
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open")
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    r.is_ok()
}

pub struct StartOpts {
    pub home: PathBuf,
    pub ctl_addr: String,
    pub ui_addr: String,
    pub open: bool,
    pub wait: Duration,
    pub json: bool,
}

/// Run `cairn start`. Returns an error (non-zero exit) only when the
/// console could not be brought up.
pub fn run(o: StartOpts) -> anyhow::Result<()> {
    let url = format!("http://{}", o.ui_addr);
    let say = |msg: &str| {
        if !o.json {
            println!("{msg}");
        }
    };
    let mut started = false;
    match probe(&o.ui_addr) {
        Probe::Cairn => say("Cairn is already running."),
        Probe::Foreign => {
            anyhow::bail!(
                "another program is using {} — close it, or start Cairn on another port: \
                 cairn start --ui-addr 127.0.0.1:17788 --ctl-addr 127.0.0.1:17787",
                o.ui_addr
            );
        }
        Probe::Down => {
            // the store must exist before the daemon (and anything the tray
            // runs) touches it; opening it creates it
            cairn_store::Store::open(&o.home, std::sync::Arc::new(cairn_core::clock::WallClock))
                .map_err(|e| {
                    anyhow::anyhow!(
                        "cannot create the Cairn folder at {}: {e}",
                        o.home.display()
                    )
                })?;
            say("Starting Cairn…");
            spawn_daemon(&o.home, &o.ctl_addr, &o.ui_addr)?;
            started = true;
            let deadline = Instant::now() + o.wait;
            loop {
                std::thread::sleep(Duration::from_millis(250));
                match probe(&o.ui_addr) {
                    Probe::Cairn => break,
                    Probe::Foreign => anyhow::bail!(
                        "another program grabbed {} while Cairn was starting",
                        o.ui_addr
                    ),
                    Probe::Down if Instant::now() >= deadline => {
                        let log = o.home.join("daemon.log");
                        let mut msg =
                            format!("Cairn did not come up within {}s.", o.wait.as_secs());
                        let tail = log_tail(&log, 8);
                        if !tail.is_empty() {
                            msg.push_str(&format!(
                                "\nLast lines of {}:\n  {}",
                                log.display(),
                                tail.join("\n  ")
                            ));
                        }
                        msg.push_str(
                            "\nRun `cairn daemon` in a terminal to see it live, or `cairn doctor`.",
                        );
                        anyhow::bail!(msg);
                    }
                    Probe::Down => {}
                }
            }
        }
    }
    let opened = o.open && open_browser(&url);
    if o.json {
        println!(
            "{}",
            serde_json::json!({"ok": true, "url": url, "started": started, "opened": opened})
        );
    } else {
        say(&format!("Console: {url}"));
        if o.open && !opened {
            say("(could not open a browser — open the link above)");
        }
        if started {
            say("Cairn keeps syncing in the background. `cairn stop` quits it.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn serve_once(body: &'static str) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                let mut b = [0u8; 1024];
                let _ = s.read(&mut b);
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        addr
    }

    #[test]
    fn probe_tells_cairn_from_foreign_from_down() {
        let cairn = serve_once(
            "<script>window.CAIRN_TOKEN = \"0123456789abcdef0123456789abcdef\";</script>",
        );
        assert_eq!(probe(&cairn), Probe::Cairn);
        let other = serve_once("<html>some other app</html>");
        assert_eq!(probe(&other), Probe::Foreign);
        // a port we just released: nobody there
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        assert_eq!(probe(&free), Probe::Down);
    }

    #[test]
    fn log_tail_skips_blank_lines() {
        let dir = std::env::temp_dir().join(format!("cairn-start-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("daemon.log");
        std::fs::write(&p, "a\n\nb\nc\n\n").unwrap();
        assert_eq!(log_tail(&p, 2), vec!["b".to_string(), "c".to_string()]);
        assert!(log_tail(&dir.join("missing"), 3).is_empty());
    }
}
