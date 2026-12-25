//! The IPC channel of Node's child_process (fork, stdio "ipc", serialization "json"): one JSON message per line on a
//! Unix socket pair, the child's end at the descriptor NODE_CHANNEL_FD names. The light host is the child of the
//! supervisor on one, and the parent of the calling workers on others.
//!
//! On Windows the channel is the child's stdin and stdout, the same lines on them: pipes without a name another process
//! could open, closed by the system with the parent. NODE_CHANNEL_FD is "stdio" there; a line of stdout that is not
//! JSON is a log line.

use serde_json::Value;
#[cfg(unix)]
use std::os::fd::{FromRawFd, RawFd};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// The sending side: messages queued in order, written by a task of their own. False once the channel is closed.
#[derive(Clone)]
pub struct Sender(mpsc::UnboundedSender<String>);

impl Sender {
    pub fn send(&self, v: &Value) -> bool {
        self.0.send(format!("{}\n", crate::js::stringify(v))).is_ok()
    }

    pub fn connected(&self) -> bool {
        !self.0.is_closed()
    }

    /// The end of the sending side, after what is queued: the other process sees its channel closed.
    #[cfg(windows)]
    pub fn close(&self) {
        let _ = self.0.send(String::new());
    }
}

/// This process's end of a channel.
#[cfg(unix)]
pub type Stream = tokio::net::UnixStream;

#[cfg(windows)]
pub struct Stream {
    read: Box<dyn tokio::io::AsyncRead + Unpin>,
    write: Box<dyn tokio::io::AsyncWrite + Unpin>,
    /// the channel to the parent: this process ends with it
    parent: bool,
}

/// A child whose parent is gone has this long to end by itself: longer than the stop of the light host takes
/// (stop_grace_ms of host.rs).
#[cfg(windows)]
const ORPHAN_GRACE: std::time::Duration = std::time::Duration::from_secs(35);

/// Splits a channel into its sender and the messages it receives; the receiver ends when the other side closes it.
/// The internal messages of Node (cmd NODE_...) are left out.
pub fn open(stream: Stream) -> (Sender, mpsc::UnboundedReceiver<Value>) {
    #[cfg(unix)]
    let (read, mut write) = stream.into_split();
    #[cfg(windows)]
    let Stream { read, mut write, parent } = stream;
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<Value>();
    tokio::task::spawn_local(async move {
        while let Some(line) = out_rx.recv().await {
            #[cfg(windows)]
            if line.is_empty() {
                break;
            }
            if write.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    tokio::task::spawn_local(async move {
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            if v.get("cmd").and_then(Value::as_str).is_some_and(|c| c.starts_with("NODE_")) {
                continue;
            }
            if in_tx.send(v).is_err() {
                break;
            }
        }
        #[cfg(windows)]
        if parent {
            std::thread::spawn(|| {
                std::thread::sleep(ORPHAN_GRACE);
                std::process::exit(1);
            });
        }
    });
    (Sender(out_tx), in_rx)
}

/// The channel this process was given by its parent, when there is one.
#[cfg(windows)]
pub fn from_env() -> Option<Stream> {
    std::env::var("NODE_CHANNEL_FD").ok().filter(|c| c == STDIO)?;
    Some(Stream { read: Box::new(tokio::io::stdin()), write: Box::new(tokio::io::stdout()), parent: true })
}

/// The channel this process was given by a Node parent, when there is one.
#[cfg(unix)]
pub fn from_env() -> Option<tokio::net::UnixStream> {
    let fd: RawFd = std::env::var("NODE_CHANNEL_FD").ok()?.parse().ok()?;
    // SAFETY: the descriptor Node opened for this process, used by nothing else
    let s = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
    s.set_nonblocking(true).ok()?;
    tokio::net::UnixStream::from_std(s).ok()
}

/// A socket pair for a Node child: this process keeps the first end, the child gets the second as descriptor 3.
#[cfg(unix)]
pub fn pair() -> std::io::Result<(tokio::net::UnixStream, std::os::unix::net::UnixStream)> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    ours.set_nonblocking(true)?;
    Ok((tokio::net::UnixStream::from_std(ours)?, theirs))
}

/// The descriptor of the channel in a Node child.
#[cfg(unix)]
pub const CHILD_FD: RawFd = 3;

/// The channel in a child on Windows, its stdin and stdout.
#[cfg(windows)]
const STDIO: &str = "stdio";

/// Starts `cmd` with a new channel as its stdin and stdout, without a console window of its own.
#[cfg(windows)]
pub fn spawn_with_channel(cmd: &mut tokio::process::Command) -> std::io::Result<(tokio::process::Child, Stream)> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.env("NODE_CHANNEL_FD", STDIO).creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn()?;
    let (Some(read), Some(write)) = (child.stdout.take(), child.stdin.take()) else { return Err(std::io::ErrorKind::BrokenPipe.into()) };
    Ok((child, Stream { read: Box::new(read), write: Box::new(write), parent: false }))
}

/// Starts `cmd` as Node's fork starts a child: the other end of a new channel as its descriptor 3, NODE_CHANNEL_FD and
/// the JSON serialization set (after the environment the caller gave). `own_session`: in a session and process group of
/// its own, as the option detached of Node, so a signal to the group reaches what it starts too.
#[cfg(unix)]
pub fn spawn_with_channel(cmd: &mut tokio::process::Command, own_session: bool) -> std::io::Result<(tokio::process::Child, tokio::net::UnixStream)> {
    use std::os::fd::AsRawFd;
    let (ours, theirs) = pair()?;
    let fd = theirs.as_raw_fd();
    cmd.env("NODE_CHANNEL_FD", CHILD_FD.to_string()).env("NODE_CHANNEL_SERIALIZATION_MODE", "json");
    // SAFETY: only async-signal-safe calls between fork and exec
    unsafe {
        cmd.pre_exec(move || {
            if own_session && libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if fd == CHILD_FD {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            } else if libc::dup2(fd, CHILD_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    drop(theirs);
    Ok((child, ours))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_lines_both_ways_without_the_messages_of_node() {
        crate::agent::testing::run(async {
            #[cfg(unix)]
            let (a, b) = tokio::net::UnixStream::pair().expect("pair");
            #[cfg(windows)]
            let (a, b) = {
                let (a, b) = tokio::io::duplex(1024);
                let end = |s| {
                    let (read, write) = tokio::io::split(s);
                    Stream { read: Box::new(read), write: Box::new(write), parent: false }
                };
                (end(a), end(b))
            };
            let (a_tx, mut a_rx) = open(a);
            let (b_tx, mut b_rx) = open(b);
            assert!(a_tx.send(&json!({"op": "start", "slot": 2})));
            assert!(b_tx.send(&json!({"cmd": "NODE_HANDLE_ACK"})));
            assert!(b_tx.send(&json!({"slot": 2, "event": "started"})));
            assert_eq!(b_rx.recv().await, Some(json!({"op": "start", "slot": 2})));
            assert_eq!(a_rx.recv().await, Some(json!({"slot": 2, "event": "started"})));
            drop(b_tx);
            drop(b_rx);
        });
    }
}
