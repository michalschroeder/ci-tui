//! Running a short-lived helper process with a time bound.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// Output of a process run by [`run_with_timeout`].
#[derive(Debug)]
pub(crate) struct ProcessOutput {
    /// Exit code; `None` when the process was killed by a signal
    pub code: Option<i32>,
    pub stdout: String,
}

/// Run `command` with `stdin` as input to completion, capturing stdout
/// (stderr discarded);
/// kill it and return a `TimedOut` error once `timeout` elapses.
///
/// Sync (callers run in blocking contexts), no wait-timeout crate: waits
/// for stdout EOF with `recv_timeout`, which arrives as soon as the child exits.
pub(crate) fn run_with_timeout(
    mut command: Command,
    stdin: &str,
    timeout: Duration,
) -> std::io::Result<ProcessOutput> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // Feed stdin on a thread: a large input must not block us before the
    // timeout is armed. Write errors (EPIPE: child exited without reading
    // it all) are ignored — the exit status tells the story.
    if let Some(mut pipe) = child.stdin.take() {
        let input = stdin.to_owned();
        std::thread::spawn(move || {
            let _ = pipe.write_all(input.as_bytes());
        });
    }
    // Drain stdout on a thread so a chatty child never blocks on a full pipe
    let stdout = drain(child.stdout.take());

    let stdout = match stdout.recv_timeout(timeout) {
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "timed out after {}",
                    crate::utils::time::format_from_duration(timeout)
                ),
            ));
        }
        result => result.unwrap_or_default(),
    };
    let status = child.wait()?;

    Ok(ProcessOutput {
        code: status.code(),
        stdout,
    })
}

/// Read a child pipe to EOF on a background thread (lossy UTF-8); the
/// contents arrive on the returned channel.
fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kills_child_and_returns_timed_out() {
        let mut command = Command::new("sleep");
        command.arg("5");
        let started = std::time::Instant::now();

        let err = run_with_timeout(command, "", Duration::from_secs(1)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(err.to_string(), "timed out after 1s");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn captures_exit_code_and_stdout_only() {
        let mut command = Command::new("sh");
        command.args(["-c", "echo out; echo err >&2; exit 2"]);

        let output = run_with_timeout(command, "", Duration::from_secs(10)).unwrap();
        assert_eq!(output.code, Some(2));
        assert_eq!(output.stdout, "out\n");
    }

    #[test]
    fn feeds_stdin() {
        let command = Command::new("cat");
        let output = run_with_timeout(command, "a\nb\n", Duration::from_secs(10)).unwrap();
        assert_eq!(output.stdout, "a\nb\n");
    }

    #[test]
    fn child_ignoring_large_stdin_is_not_an_error() {
        // `true` exits without reading: the writer hits EPIPE, ignored
        let command = Command::new("true");
        let input = "x".repeat(1 << 20);
        let output = run_with_timeout(command, &input, Duration::from_secs(10)).unwrap();
        assert_eq!(output.code, Some(0));
    }

    #[test]
    fn spawn_failure_is_error() {
        let command = Command::new("definitely-not-a-real-binary-ci-tui");
        assert!(run_with_timeout(command, "", Duration::from_secs(1)).is_err());
    }
}
