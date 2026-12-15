//! Linux process ownership, independent of the provider protocol.
use std::{io, process::ExitStatus, time::Duration};

use anyhow::{Context, Result};
use nix::{
    errno::Errno,
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{ChildStdin, ChildStdout, Command},
    sync::watch,
    time::{Instant, sleep, sleep_until, timeout},
};

const MAX_LINE: usize = 1024 * 1024;
const STDERR_LIMIT: usize = 16 * 1024;
const GRACE: Duration = Duration::from_millis(300);

pub(crate) struct Inactivity {
    duration: Duration,
    deadline: watch::Sender<Option<Instant>>,
}

impl Inactivity {
    pub(crate) fn refresh(&self) {
        self.deadline
            .send_replace(Some(Instant::now() + self.duration));
    }

    pub(crate) fn pause(&self) {
        self.deadline.send_replace(None);
    }
}

async fn expired(updates: &mut watch::Receiver<Option<Instant>>) {
    loop {
        let deadline = *updates.borrow_and_update();
        if let Some(deadline) = deadline {
            tokio::select! {
                biased;
                _ = updates.changed() => {}
                _ = sleep_until(deadline) => return,
            }
        } else {
            let _ = updates.changed().await;
        }
    }
}

#[derive(Debug)]
pub enum Stop {
    Exited,
    Cancelled,
    Timeout,
    Io(String),
}

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stop: Stop,
    pub stderr: String,
}

// The group remains owned until cleanup, even when the leader has exited.
struct Group(Option<Pid>);
impl Group {
    fn signal(&self, signal: Signal) -> io::Result<()> {
        let Some(pid) = self.0 else {
            return Ok(());
        };
        match killpg(pid, signal) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(e) => Err(io::Error::from_raw_os_error(e as i32)),
        }
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        // Also covers unwinding or dropping the runner future.
        let _ = self.signal(Signal::SIGKILL);
    }
}

#[derive(Default)]
struct Lines {
    bytes: Vec<u8>,
    discarding: bool,
}
impl Lines {
    fn feed(&mut self, bytes: &[u8], line: &mut impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        for chunk in bytes.split_inclusive(|b| *b == b'\n') {
            if !self.discarding {
                if self.bytes.len() + chunk.len() > MAX_LINE {
                    self.bytes.clear();
                    self.discarding = true;
                    tracing::warn!(limit = MAX_LINE, "discarding oversized stdout line");
                } else {
                    self.bytes.extend_from_slice(chunk);
                }
            }
            if chunk.last() == Some(&b'\n') {
                self.end(line)?;
            }
        }
        Ok(())
    }
    fn end(&mut self, line: &mut impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        if !self.discarding && !self.bytes.is_empty() {
            line(&self.bytes)?;
        }
        self.bytes.clear();
        self.discarding = false;
        Ok(())
    }
}

fn tail(buffer: &mut Vec<u8>, data: &[u8]) {
    if buffer.len() + data.len() > STDERR_LIMIT {
        let remove = (buffer.len() + data.len() - STDERR_LIMIT).min(buffer.len());
        buffer.drain(..remove);
    }
    buffer.extend_from_slice(&data[data.len().saturating_sub(STDERR_LIMIT)..]);
}

async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            return;
        }
    }
}

async fn drain(mut pipe: impl AsyncRead + Unpin) -> Vec<u8> {
    let mut bytes = [0; 8192];
    let mut last = Vec::new();
    while let Ok(n) = pipe.read(&mut bytes).await {
        if n == 0 {
            break;
        }
        tail(&mut last, &bytes[..n]);
    }
    last
}

/// A completed process is not a completed provider turn; the caller checks the protocol.
/// `on_line` must be quick (parsing/dispatch); no provider output is logged verbatim.
pub async fn run(
    command: &mut Command,
    duration: Duration,
    cancel: &mut watch::Receiver<bool>,
    mut on_line: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Output> {
    run_with_activity(command, duration, cancel, |line, _| on_line(line)).await
}

pub(crate) async fn run_with_activity(
    command: &mut Command,
    duration: Duration,
    cancel: &mut watch::Receiver<bool>,
    mut on_line: impl FnMut(&[u8], &Inactivity) -> Result<()>,
) -> Result<Output> {
    supervise(
        command,
        duration,
        cancel,
        false,
        async |stdout, _, activity| {
            let mut on_line = |line: &[u8]| on_line(line, activity);
            let mut lines = Lines::default();
            let mut buffer = [0; 8192];
            loop {
                let n = stdout.read(&mut buffer).await?;
                if n == 0 {
                    return lines.end(&mut on_line);
                }
                lines.feed(&buffer[..n], &mut on_line)?;
            }
        },
    )
    .await
}

pub(crate) async fn interact(
    command: &mut Command,
    duration: Duration,
    cancel: &mut watch::Receiver<bool>,
    drive: impl AsyncFnOnce(&mut ChildStdout, ChildStdin, &Inactivity) -> Result<()> + Send,
) -> Result<Output> {
    supervise(
        command,
        duration,
        cancel,
        true,
        async |stdout, stdin, activity| {
            drive(stdout, stdin.context("missing stdin pipe")?, activity).await?;
            drain(stdout).await;
            Ok(())
        },
    )
    .await
}

async fn supervise(
    command: &mut Command,
    duration: Duration,
    cancel: &mut watch::Receiver<bool>,
    interactive: bool,
    drive: impl AsyncFnOnce(&mut ChildStdout, Option<ChildStdin>, &Inactivity) -> Result<()>,
) -> Result<Output> {
    use std::process::Stdio;
    command
        .stdin(if interactive {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = command.spawn().context("could not launch executable")?;
    let pid = child.id().context("child has no process id")?;
    let mut group = Group(Some(Pid::from_raw(i32::try_from(pid)?)));
    let mut stdout = child.stdout.take().context("missing stdout pipe")?;
    let mut stderr = child.stderr.take().context("missing stderr pipe")?;
    let mut err_buf = [0; 8192];
    let mut diagnostic = Vec::new();
    let (mut out_eof, mut err_eof) = (false, false);
    let mut status = None;
    let (deadline, mut updates) = watch::channel(Some(Instant::now() + duration));
    let activity = Inactivity { duration, deadline };
    let deadline = expired(&mut updates);
    tokio::pin!(deadline);
    let stop = {
        let read = drive(&mut stdout, child.stdin.take(), &activity);
        tokio::pin!(read);
        loop {
            if status.is_some() && out_eof && err_eof {
                break Stop::Exited;
            }
            tokio::select! {
                _ = cancelled(cancel) => break Stop::Cancelled,
                _ = &mut deadline => break Stop::Timeout,
                result = &mut read, if !out_eof => match result {
                    Ok(()) => out_eof = true,
                    Err(e) => break Stop::Io(e.to_string()),
                },
                read = stderr.read(&mut err_buf), if !err_eof => match read {
                    Ok(0) => err_eof = true,
                    Ok(n) => tail(&mut diagnostic, &err_buf[..n]),
                    Err(e) => break Stop::Io(e.to_string()),
                },
                exit = child.wait(), if status.is_none() => match exit {
                    Ok(exit) => status = Some(exit),
                    Err(e) => break Stop::Io(e.to_string()),
                },
            }
        }
    };

    if !matches!(stop, Stop::Exited) {
        tracing::info!(pid, "interrupting process group");
        group
            .signal(Signal::SIGINT)
            .context("could not interrupt process group")?;
        // Drain while the group gets its grace period, avoiding full-pipe deadlocks.
        let ((), (), bytes) = tokio::join!(
            sleep(GRACE),
            async {
                let _ = timeout(GRACE, drain(&mut stdout)).await;
            },
            async { timeout(GRACE, drain(&mut stderr)).await.unwrap_or_default() }
        );
        tail(&mut diagnostic, &bytes);
    }
    // Normal exit can also leave descendants holding no pipes. Kill that group too.
    group
        .signal(Signal::SIGKILL)
        .context("could not terminate process group")?;
    group.0 = None;
    let status = match status {
        Some(status) => status,
        None => timeout(Duration::from_secs(3), child.wait())
            .await
            .context("child did not exit after SIGKILL")??,
    };
    // Bound draining: a process that escaped the group might still hold the pipes.
    let bytes = timeout(Duration::from_millis(300), drain(&mut stderr))
        .await
        .unwrap_or_default();
    tail(&mut diagnostic, &bytes);
    tracing::debug!(pid, code = status.code(), "process reaped");
    Ok(Output {
        status,
        stop,
        stderr: String::from_utf8_lossy(&diagnostic).into_owned(),
    })
}
