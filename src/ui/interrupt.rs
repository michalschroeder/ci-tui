//! SIGINT while the TUI runs: an external `kill -INT` quits like `q`, the
//! terminal's Ctrl-C never does.
//!
//! In raw mode Ctrl-C is a key, so the terminal sends SIGINT (to the whole
//! foreground process group) only while the TUI is suspended in a viewer
//! (`$PAGER` / `$EDITOR`, `o` / `O`): that one is the viewer's, and must
//! neither kill nor quit ci-tui. The two are told apart by origin, not by
//! timing: on Linux a terminal-generated SIGINT has `si_code` `SI_KERNEL`,
//! one sent by a process (`kill`, `sigqueue`, `raise`) has another
//! ([`quits`]). The signal handler writes one byte per quitting SIGINT to a
//! socket; a thread forwards them to [`Interrupts::recv`]. A `kill -INT`
//! sent while a viewer runs waits there and quits once the viewer exited.
//!
//! Elsewhere (other unix) a handler that does nothing keeps the pager's
//! Ctrl-C from killing ci-tui, and SIGINT never quits ([`Interrupts::armed`]
//! is false).

#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
#[cfg(target_os = "linux")]
use tokio::sync::mpsc;

/// The TUI's SIGINT handler, unregistered on drop
pub struct Interrupts {
    /// `None` when registration failed: SIGINT then kills
    #[cfg(unix)]
    action: Option<signal_hook_registry::SigId>,
    /// One message per quitting SIGINT; `None` when not armed
    #[cfg(target_os = "linux")]
    quits: Option<mpsc::UnboundedReceiver<()>>,
}

impl Interrupts {
    /// Register the handler: from here on SIGINT no longer kills the
    /// process (also after the drop: signal-hook never restores the default
    /// action)
    pub fn register() -> Self {
        #[cfg(target_os = "linux")]
        if let Some((action, quits)) = register_quits() {
            return Self {
                action: Some(action),
                quits: Some(quits),
            };
        }
        Self {
            #[cfg(unix)]
            action: register_action(|_| {}),
            #[cfg(target_os = "linux")]
            quits: None,
        }
    }

    /// SIGINT can quit (Linux, registration worked): else [`Self::recv`]
    /// never resolves
    pub fn armed(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.quits.is_some();
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Resolves at the next quitting SIGINT (including one received while
    /// not polled); never when not [armed](Self::armed). Cancel safe (a
    /// `select!` branch).
    pub async fn recv(&mut self) {
        #[cfg(target_os = "linux")]
        let quit = match &mut self.quits {
            Some(quits) => quits.recv().await.is_some(),
            None => false,
        };
        #[cfg(not(target_os = "linux"))]
        let quit = false;
        if !quit {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for Interrupts {
    /// Remove the action, and with it the socket's write end (the forwarding
    /// thread then ends); SIGINT stays ignored, not killing the process
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(action) = self.action.take() {
            signal_hook_registry::unregister(action);
        }
    }
}

/// A SIGINT with this `si_code` quits the TUI: anything but the terminal's
/// (`SI_KERNEL`: Ctrl-C in a viewer, raw mode turns it into a key otherwise)
#[cfg(target_os = "linux")]
fn quits(si_code: libc::c_int) -> bool {
    si_code != libc::SI_KERNEL
}

/// The action writing to a socket and the receiver its forwarding thread
/// sends to; `None` if any step fails
#[cfg(target_os = "linux")]
fn register_quits() -> Option<(signal_hook_registry::SigId, mpsc::UnboundedReceiver<()>)> {
    use std::io::Write;
    let (reader, writer) = UnixStream::pair().ok()?;
    // Never block in the handler (a full socket already holds a quit)
    writer.set_nonblocking(true).ok()?;
    let action = register_action(move |info| {
        if quits(info.si_code) {
            let _ = (&writer).write(&[1]);
        }
    })?;
    let (sender, receiver) = mpsc::unbounded_channel();
    let thread = std::thread::Builder::new().name("ci-tui-sigint".into());
    if thread.spawn(move || forward(reader, &sender)).is_err() {
        signal_hook_registry::unregister(action);
        return None;
    }
    Some((action, receiver))
}

/// Run `action` on each SIGINT, in the signal handler
#[cfg(unix)]
fn register_action(
    action: impl Fn(&libc::siginfo_t) + Send + Sync + 'static,
) -> Option<signal_hook_registry::SigId> {
    // SAFETY: the actions passed here are async-signal-safe: they read
    // `siginfo` and at most call write(2), with no allocation or lock
    unsafe { signal_hook_registry::register_sigaction(libc::SIGINT, action) }.ok()
}

/// A message per read (blocking; one is enough to quit), until the write end
/// is gone (the action was unregistered) or the receiver is
#[cfg(target_os = "linux")]
fn forward(mut reader: UnixStream, quits: &mpsc::UnboundedSender<()>) {
    use std::io::Read;
    let mut bytes = [0; 64];
    loop {
        match reader.read(&mut bytes) {
            Ok(0) => return,
            Ok(_) if quits.send(()).is_err() => return,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    /// Long enough for a delivered SIGINT to be noticed
    const NOTICED: Duration = Duration::from_secs(5);

    /// Tests send SIGINT to their own process: one at a time, so one test's
    /// signal never reaches another's handler (`cargo test` threads;
    /// nextest runs each test in its own process anyway)
    static SIGNALS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// SIGINT to this thread, like `kill -INT <pid>` but `SI_TKILL`; the
    /// handlers ran when it returns (a handler must be registered first,
    /// else it kills the test run)
    fn raise() {
        // SAFETY: plain libc call, no memory involved
        let status = unsafe { libc::raise(libc::SIGINT) };
        assert_eq!(status, 0, "raise failed");
    }

    #[rstest::rstest]
    #[case::terminal(libc::SI_KERNEL, false)]
    #[case::kill(libc::SI_USER, true)]
    #[case::sigqueue(libc::SI_QUEUE, true)]
    #[case::tgkill(libc::SI_TKILL, true)]
    fn test_quits_by_origin(#[case] si_code: libc::c_int, #[case] quit: bool) {
        assert_eq!(quits(si_code), quit);
    }

    #[tokio::test]
    async fn test_sigint_from_a_process_quits() {
        let _serial = SIGNALS.lock().await;
        let mut interrupts = Interrupts::register();
        assert!(interrupts.armed());
        raise();
        let quit = timeout(NOTICED, interrupts.recv()).await;
        assert!(quit.is_ok(), "SIGINT from a process did not quit");
    }

    /// Whether `interrupts` got a quitting SIGINT so far: drops it (no more
    /// writes, the forwarding thread passes on what it read, then ends)
    async fn quit_so_far(mut interrupts: Interrupts) -> bool {
        let mut quits = interrupts.quits.take().expect("armed");
        drop(interrupts);
        let next = timeout(NOTICED, quits.recv()).await;
        next.expect("forwarding thread ended").is_some()
    }

    /// Marks the child process of [`test_terminal_sigint_does_not_quit`]
    const PTY_CHILD: &str = "CI_TUI_TEST_PTY_CHILD";

    /// A pty: (master, slave)
    fn open_pty() -> (std::fs::File, std::os::fd::OwnedFd) {
        use std::os::fd::FromRawFd;
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: two out-pointers to ints; null name, termios and winsize
        // are allowed (defaults)
        let status = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(status, 0, "openpty: {}", std::io::Error::last_os_error());
        // SAFETY: fresh descriptors nothing else owns
        unsafe {
            (
                std::fs::File::from_raw_fd(master),
                std::os::fd::OwnedFd::from_raw_fd(slave),
            )
        }
    }

    #[test]
    fn test_terminal_sigint_does_not_quit() {
        // Ctrl-C typed on a terminal (a pty) whose foreground process group
        // is a child running `terminal_sigint_child`: the terminal sends
        // SIGINT like to a pager's group
        use std::io::{BufRead, Write};
        use std::os::unix::process::CommandExt;
        let (mut master, slave) = open_pty();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["ui::interrupt::tests::terminal_sigint_child", "--exact"])
            .args(["--ignored", "--nocapture"])
            .env(PTY_CHILD, "1")
            .stdin(slave)
            .stdout(std::process::Stdio::piped());
        // SAFETY: setsid and ioctl are async-signal-safe. The child leads a
        // new session whose controlling terminal is the pty (stdin), so its
        // process group is the pty's foreground group.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().expect("spawn the test binary");
        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut lines = stdout.lines().map_while(Result::ok);
        let ready = lines.by_ref().any(|line| line == "ready");
        assert!(ready, "child never got ready");
        master.write_all(&[3]).expect("type Ctrl-C");
        // Read on: a closed pipe would fail the child's test output
        let rest: Vec<String> = lines.collect();
        let status = child.wait().expect("child exits");
        assert!(status.success(), "child: {status}\n{}", rest.join("\n"));
    }

    #[tokio::test]
    #[ignore = "child process of test_terminal_sigint_does_not_quit"]
    async fn terminal_sigint_child() {
        if std::env::var_os(PTY_CHILD).is_none() {
            return;
        }
        let interrupts = Interrupts::register();
        let probe = tokio::signal::unix::SignalKind::interrupt();
        let mut probe = tokio::signal::unix::signal(probe).expect("register SIGINT");
        println!("ready");
        let seen = timeout(NOTICED, probe.recv()).await;
        assert!(seen.is_ok(), "no SIGINT from the terminal");
        // Both actions ran in the same handler, before the probe woke
        assert!(!quit_so_far(interrupts).await, "the terminal's Ctrl-C quit");
    }

    #[tokio::test]
    async fn test_drop_unregisters_the_handler() {
        let _serial = SIGNALS.lock().await;
        let mut first = Interrupts::register();
        let mut quits = first.quits.take().expect("armed");
        // Keeps SIGINT from killing the test once `first` is gone
        let _second = Interrupts::register();
        drop(first);
        raise();
        let next = timeout(NOTICED, quits.recv()).await;
        let next = next.expect("forwarding thread did not end");
        assert!(next.is_none(), "the dropped handler still sent a quit");
    }
}
