use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use orch::process::{self, Stop};
use tokio::{process::Command, sync::watch, task::JoinHandle, time::Instant};

const REFRESH: Duration = Duration::from_secs(2);
const TIMEOUT: Duration = Duration::from_secs(2);
const UNAVAILABLE: &str = "Git no disponible";

#[derive(Default)]
pub(super) struct Git {
    cwd: Option<PathBuf>,
    label: Option<String>,
    next_check: Option<Instant>,
    job: Option<Query>,
}

struct Query {
    cancel: watch::Sender<bool>,
    task: JoinHandle<Option<String>>,
}

impl Git {
    pub(super) fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    pub(super) async fn refresh(&mut self, cwd: Option<&Path>) -> bool {
        let switched = self.cwd.as_deref() != cwd;
        let mut changed = switched;
        if switched {
            self.cwd = cwd.map(Path::to_owned);
            self.label = None;
            self.next_check = None;
            if let Some(job) = &self.job {
                job.cancel.send_replace(true);
            }
        }
        if self.job.as_ref().is_some_and(|job| job.task.is_finished())
            && let Some(job) = self.job.take()
        {
            let cancelled = *job.cancel.borrow();
            let label = job.task.await.unwrap_or_else(|_| Some(UNAVAILABLE.into()));
            if !cancelled {
                changed |= self.label != label;
                self.label = label;
                self.next_check = Some(Instant::now() + REFRESH);
            }
        }
        if self.job.is_none()
            && self.next_check.is_none_or(|next| Instant::now() >= next)
            && let Some(cwd) = self.cwd.clone()
        {
            let (cancel, receiver) = watch::channel(false);
            self.job = Some(Query {
                cancel,
                task: tokio::spawn(query(cwd, receiver)),
            });
        }
        changed
    }

    pub(super) async fn shutdown(self) {
        if let Some(job) = self.job {
            job.cancel.send_replace(true);
            let _ = job.task.await;
        }
    }
}

async fn query(cwd: PathBuf, mut cancel: watch::Receiver<bool>) -> Option<String> {
    let mut command = Command::new("git");
    command
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v2",
            "--branch",
            "--no-ahead-behind",
            "--untracked-files=normal",
        ])
        .current_dir(cwd)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");

    let mut summary = Summary::default();
    match process::run(&mut command, TIMEOUT, &mut cancel, |line| {
        summary.feed(line);
        Ok(())
    })
    .await
    {
        Ok(output) if matches!(output.stop, Stop::Exited) && output.status.success() => {
            Some(summary.label().unwrap_or_else(|| UNAVAILABLE.into()))
        }
        Ok(output)
            if matches!(output.stop, Stop::Cancelled)
                || matches!(output.stop, Stop::Exited)
                    && output.stderr.starts_with("fatal: not a git repository") =>
        {
            None
        }
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            None
        }
        _ => Some(UNAVAILABLE.into()),
    }
}

#[derive(Default)]
struct Summary {
    branch: Option<String>,
    changes: usize,
    untracked: usize,
}

impl Summary {
    fn feed(&mut self, line: &[u8]) {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        match line {
            [b'1' | b'2' | b'u', b' ', ..] => self.changes += 1,
            [b'?', b' ', ..] => self.untracked += 1,
            _ => {
                if let Some(head) = line.strip_prefix(b"# branch.head ") {
                    self.branch = Some(if head == b"(detached)" {
                        "HEAD separado".into()
                    } else {
                        String::from_utf8_lossy(head).into_owned()
                    });
                }
            }
        }
    }

    fn label(self) -> Option<String> {
        let mut label = format!("Git {}", self.branch?);
        match self.changes {
            0 if self.untracked == 0 => label.push_str(" · sin cambios"),
            0 => {}
            1 => label.push_str(" · 1 cambio"),
            n => label.push_str(&format!(" · {n} cambios")),
        }
        if self.untracked > 0 {
            label.push_str(&format!(" · {} sin seguimiento", self.untracked));
        }
        Some(label)
    }
}
