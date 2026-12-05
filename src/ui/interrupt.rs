//! SIGINT while the TUI runs: quits like `q`, except while a viewer
//! (`$PAGER` / `$EDITOR`, `o` / `O`) owns the terminal.
//!
//! In raw mode Ctrl-C is a key, so SIGINT reaches ci-tui only from an
//! external `kill -INT` or, with the TUI suspended in a viewer, from Ctrl-C
//! there (the terminal sends it to the whole foreground process group). That
//! one must neither kill ci-tui nor quit it once the viewer exits.
//!
//! A flag set in the signal handler itself (`signal_hook::flag`) says whether
//! a SIGINT is due; the tokio [`Signal`](tokio::signal::unix::Signal) only
//! wakes [`Interrupts::recv`]. The kernel runs the handler before the
//! viewer's wait returns, so the pager's Ctrl-C is in the flag by the time
//! [`Interrupts::viewer_closed`] clears it, while its wakeup may come later
//! (it then finds the flag clear).

#[cfg(unix)]
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

/// The TUI's SIGINT handler (unix; never fires elsewhere)
pub struct Interrupts {
    /// `None` when registration failed: SIGINT then never quits
    #[cfg(unix)]
    handler: Option<Handler>,
}

impl Interrupts {
    /// Register the handler: from here on SIGINT no longer kills the
    /// process (neither tokio nor signal-hook unregisters it, so the default
    /// action stays off for the process lifetime)
    pub fn register() -> Self {
        Self {
            #[cfg(unix)]
            handler: Handler::register(),
        }
    }

    /// A handler is registered (unix, registration worked): else
    /// [`Self::recv`] never resolves
    pub fn armed(&self) -> bool {
        #[cfg(unix)]
        return self.handler.is_some();
        #[cfg(not(unix))]
        false
    }

    /// Resolves at the next SIGINT not cleared by [`Self::viewer_closed`];
    /// never without a handler. Cancel safe (a `select!` branch).
    pub async fn recv(&mut self) {
        #[cfg(unix)]
        if let Some(handler) = &mut self.handler {
            return handler.recv().await;
        }
        std::future::pending::<()>().await;
    }

    /// A viewer exited: drop the SIGINTs delivered while it ran (Ctrl-C in
    /// the pager), including one whose wakeup is still to come
    pub fn viewer_closed(&mut self) {
        #[cfg(unix)]
        if let Some(handler) = &self.handler {
            handler.due.store(false, Ordering::SeqCst);
        }
    }
}

/// Registered SIGINT handlers: the flag and the wakeup
#[cfg(unix)]
struct Handler {
    /// Set by the signal handler, cleared when taken or at viewer exit
    due: Arc<AtomicBool>,
    wakeup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Handler {
    /// Both handlers, `None` if either fails
    fn register() -> Option<Self> {
        let wakeup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
        let due = Arc::new(AtomicBool::new(false));
        signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&due)).ok()?;
        Some(Self {
            due,
            wakeup: wakeup.ok()?,
        })
    }

    /// A wakeup with the flag clear (its SIGINT was dropped) waits on
    async fn recv(&mut self) {
        while !self.due.swap(false, Ordering::SeqCst) {
            self.wait().await;
        }
    }

    /// The next wakeup; never once the signal driver is gone
    async fn wait(&mut self) {
        if self.wakeup.recv().await.is_none() {
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use signal_hook::consts::SIGINT;
    use std::time::Duration;
    use tokio::signal::unix::{signal, Signal, SignalKind};
    use tokio::time::timeout;
    use tokio_test::{assert_pending, assert_ready, task};

    /// Long enough for a delivered SIGINT to be noticed
    const NOTICED: Duration = Duration::from_secs(5);

    /// Tests send SIGINT to their own process: one at a time, so one test's
    /// signal never reaches another's handler (`cargo test` threads;
    /// nextest runs each test in its own process anyway)
    static SIGNALS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A second tokio handler, registered before a SIGINT is sent: see
    /// [`delivered`]
    fn probe() -> Signal {
        signal(SignalKind::interrupt()).expect("register SIGINT")
    }

    /// SIGINT to this process (like `kill -INT <pid>`; a handler must be
    /// registered first, else it kills the test run)
    fn raise() {
        signal_hook::low_level::raise(SIGINT).expect("raise SIGINT");
    }

    /// Returns once the signal driver handed the SIGINT sent to every tokio
    /// handler (`probe` saw it)
    async fn delivered(probe: &mut Signal) {
        let seen = timeout(NOTICED, probe.recv()).await;
        assert!(seen.is_ok(), "SIGINT not delivered");
    }

    #[tokio::test]
    async fn test_sigint_quits_without_viewer() {
        let _serial = SIGNALS.lock().await;
        let mut interrupts = Interrupts::register();
        assert!(interrupts.armed());
        raise();
        let quit = timeout(NOTICED, interrupts.recv()).await;
        assert!(quit.is_ok(), "SIGINT with no viewer open quits");
    }

    #[tokio::test]
    async fn test_sigint_while_viewer_open_is_dropped_at_viewer_exit() {
        let _serial = SIGNALS.lock().await;
        let mut interrupts = Interrupts::register();
        let mut probe = probe();
        // Ctrl-C in the pager: delivered while the loop does not poll
        raise();
        delivered(&mut probe).await;
        interrupts.viewer_closed();
        let mut quit = task::spawn(interrupts.recv());
        assert_pending!(quit.poll(), "a SIGINT from the viewer's time quit the TUI");
        drop(quit);
        // A later one quits again
        raise();
        let quit = timeout(NOTICED, interrupts.recv()).await;
        assert!(quit.is_ok(), "SIGINT after the viewer exited quits");
    }

    #[tokio::test]
    async fn test_sigint_wakeup_after_viewer_exit_is_the_viewers() {
        // A viewer killed by Ctrl-C: its task can finish before the signal
        // driver wakes the handler for the same SIGINT
        let _serial = SIGNALS.lock().await;
        let mut interrupts = Interrupts::register();
        let mut probe = probe();
        raise();
        interrupts.viewer_closed();
        delivered(&mut probe).await;
        let mut quit = task::spawn(interrupts.recv());
        assert_pending!(quit.poll(), "the viewer's late SIGINT quit the TUI");
    }

    #[tokio::test]
    async fn test_sigint_right_after_viewer_exit_quits() {
        // `kill -INT` just after the viewer exited is not the viewer's
        let _serial = SIGNALS.lock().await;
        let mut interrupts = Interrupts::register();
        let mut probe = probe();
        interrupts.viewer_closed();
        raise();
        delivered(&mut probe).await;
        let mut quit = task::spawn(interrupts.recv());
        assert_ready!(quit.poll(), "SIGINT right after the viewer exited quits");
    }
}
