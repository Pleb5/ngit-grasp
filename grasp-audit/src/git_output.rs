//! Bound subprocesses used to exercise a service's Git endpoints and checkouts.
use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

pub(crate) trait AuditGitOutput {
    fn audit_output(&mut self) -> io::Result<Output>;
}

impl AuditGitOutput for Command {
    fn audit_output(&mut self) -> io::Result<Output> {
        run_bounded(self, Duration::from_secs(60), 1024 * 1024)
    }
}

pub(crate) fn run_bounded(
    command: &mut Command,
    deadline: Duration,
    stream_limit: usize,
) -> io::Result<Output> {
    // Fixture helpers expose a synchronous API and can be called from a Tokio
    // runtime. Drive both pipes and the deadline on an independent executor.
    command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let command = std::mem::replace(command, Command::new("git"));
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async move {
            let mut child = tokio::process::Command::from(command)
                .kill_on_drop(true)
                .spawn()?;
            let stdout = child.stdout.take().expect("piped stdout");
            let stderr = child.stderr.take().expect("piped stderr");
            let result = tokio::time::timeout(deadline, async {
                let (stdout, stderr) = tokio::try_join!(
                    read_stream(stdout, stream_limit),
                    read_stream(stderr, stream_limit)
                )?;
                Ok(Output {
                    status: child.wait().await?,
                    stdout,
                    stderr,
                })
            })
            .await
            .unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Git command exceeded its deadline",
                ))
            });
            if result.is_err() {
                if let Some(pid) = child.id() {
                    // SAFETY: the child owns this new process group. Its PID
                    // cannot be reused while the group leader remains unreaped.
                    unsafe {
                        libc::kill(-(pid as i32), libc::SIGKILL);
                    }
                    child.wait().await?;
                }
            }
            result
        })
    })
    .join()
    .map_err(|_| io::Error::other("Git subprocess worker panicked"))?
}

async fn read_stream(reader: impl AsyncRead + Unpin, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Git command output exceeded its byte limit",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_both_streams_and_exit_status() {
        let output = run_bounded(
            Command::new("sh").args(["-c", "echo out; echo err >&2; exit 3"]),
            Duration::from_secs(5),
            20,
        )
        .unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
    }

    #[test]
    fn enforces_stream_limit_and_deadline() {
        let deadline = Duration::from_secs(5);
        for script in ["echo oversized", "echo oversized >&2"] {
            let err =
                run_bounded(Command::new("sh").args(["-c", script]), deadline, 4).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
        // The child retains the output descriptors after the shell exits.
        let err = run_bounded(
            Command::new("sh").args(["-c", "sleep 30 &"]),
            Duration::from_millis(100),
            4,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }
}
