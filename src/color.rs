//! Color on/off: `--color auto|always|never` / `--no-color` / `NO_COLOR`
//! (<https://no-color.org>) decision and ANSI stripping for console output
//! (`--simple`, `--fix`).
//!
//! Console modes keep their inline `\x1b[..m` escapes and print through
//! [`cprintln!`] ([`ceprint!`] on stderr, decided by whether stderr is a
//! terminal), which strips them when color is off. A process-wide switch
//! (set once in `main`) avoids threading a flag through every print site.
//! The TUI takes the flag explicitly (`App::color`) instead.
//!
//! The print macros never panic (`println!` does on a closed pipe or a full
//! disk, and the release build aborts on a panic, skipping the guards that
//! kill running commands): a failed stdout write is returned as
//! [`StdoutError`] for the caller to stop its run on, a failed stderr write
//! is ignored (nowhere left to report it).

use std::borrow::Cow;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicBool, Ordering};

/// Env var that disables color when set to a non-empty value
pub const NO_COLOR_ENV: &str = "NO_COLOR";

/// Console color switches (stdout, stderr); on by default (tests, library
/// callers)
static ENABLED: AtomicBool = AtomicBool::new(true);
static STDERR_ENABLED: AtomicBool = AtomicBool::new(true);

/// `--color` value
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum ColorChoice {
    /// On when stdout is a terminal and `NO_COLOR` is unset or empty
    #[default]
    Auto,
    /// On, even when piped or with `NO_COLOR` set
    Always,
    /// Off
    Never,
}

/// Whether to use color. `auto`: off when stdout is not a terminal
/// (`stdout_tty`) or `NO_COLOR` is set and non-empty (an empty value does
/// not disable color, per no-color.org). `always` beats `NO_COLOR`: an
/// explicit flag wins over the env var.
pub fn should_color(choice: ColorChoice, stdout_tty: bool, no_color_env: Option<&OsStr>) -> bool {
    match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => stdout_tty && no_color_env.is_none_or(OsStr::is_empty),
    }
}

/// Color decision per console stream
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsoleColor {
    /// [`cprintln!`] / [`cprint!`]
    pub stdout: bool,
    /// [`ceprint!`]
    pub stderr: bool,
}

impl ConsoleColor {
    /// [`should_color`] for each stream, by whether it is a terminal
    pub fn decide(
        choice: ColorChoice,
        stdout_tty: bool,
        stderr_tty: bool,
        no_color_env: Option<&OsStr>,
    ) -> Self {
        Self {
            stdout: should_color(choice, stdout_tty, no_color_env),
            stderr: should_color(choice, stderr_tty, no_color_env),
        }
    }
}

/// Set the console color switches read by [`cprintln!`] / [`ceprint!`]
pub fn set_enabled(colors: ConsoleColor) {
    ENABLED.store(colors.stdout, Ordering::Relaxed);
    STDERR_ENABLED.store(colors.stderr, Ordering::Relaxed);
}

/// Current stdout color switch
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Current stderr color switch
pub fn stderr_enabled() -> bool {
    STDERR_ENABLED.load(Ordering::Relaxed)
}

/// A failed console write to stdout: closed pipe (`| head`), full disk
#[derive(Debug, thiserror::Error)]
#[error("Failed to write to stdout")]
pub struct StdoutError(#[source] pub std::io::Error);

/// Outcome of a console stdout write ([`cprintln!`] / [`cprint!`])
pub type Printed = Result<(), StdoutError>;

/// `printed`, with a closed pipe (`BrokenPipe`: the reader went away, e.g.
/// `| head`) as Ok: the run stops, but what is left of the output has no
/// reader, which is no error
pub fn closed_pipe_ok(printed: Printed) -> Printed {
    match printed {
        Err(StdoutError(e)) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        printed => printed,
    }
}

/// Write `s` to stdout as is and flush, so a write error surfaces here
/// instead of at exit
pub fn write_stdout(s: &str) -> Printed {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    out.write_all(s.as_bytes())
        .and_then(|()| out.flush())
        .map_err(StdoutError)
}

/// Write `s` to stderr; an error is ignored ([`ceprint!`])
pub fn write_stderr(s: &str) {
    use std::io::Write;
    let _ = std::io::stderr().lock().write_all(s.as_bytes());
}

/// color-eyre hook for panic reports, which go to stderr: the dark theme
/// with stderr color on, the blank one (no ANSI escapes) with it off
pub fn panic_hook(colors: ConsoleColor) -> color_eyre::config::HookBuilder {
    let hook = color_eyre::config::HookBuilder::default();
    match colors.stderr {
        true => hook,
        false => hook.theme(color_eyre::config::Theme::new()),
    }
}

/// `s` as is with color on; with color off, without ANSI CSI sequences
/// (`ESC [`, param/intermediate bytes `0x20..=0x3F`, final byte
/// `0x40..=0x7E`) and OSC sequences (`ESC ]` up to BEL or `ESC \`, e.g.
/// hyperlinks, window titles), incl. escapes in check output. A truncated
/// CSI ends at the first other char, an unterminated OSC at a newline; both
/// are kept as text.
pub fn paint(s: &str, color: bool) -> Cow<'_, str> {
    if color || !s.contains('\x1b') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
        } else if chars.next_if_eq(&'[').is_some() {
            skip_csi(&mut chars);
        } else if chars.next_if_eq(&']').is_some() {
            skip_osc(&mut chars);
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// Skip a CSI body after `ESC [`: params / intermediates, then the final byte
fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while chars.next_if(|c| (' '..='?').contains(c)).is_some() {}
    let _ = chars.next_if(|c| ('@'..='~').contains(c));
}

/// Skip an OSC body after `ESC ]`: through BEL or `ESC \`, or up to (not
/// incl.) a newline when unterminated
fn skip_osc(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next_if(|&c| c != '\n') {
        if c == '\x07' || c == '\x1b' && chars.next_if_eq(&'\\').is_some() {
            return;
        }
    }
}

/// `println!` honoring the console color switch ([`enabled`]); a
/// [`Printed`] instead of a panic on a write error
macro_rules! cprintln {
    () => {
        $crate::color::write_stdout("\n")
    };
    ($($arg:tt)*) => {
        $crate::color::write_stdout(&$crate::color::paint(
            &format!("{}\n", format_args!($($arg)*)),
            $crate::color::enabled(),
        ))
    };
}
pub(crate) use cprintln;

/// `print!` honoring the console color switch ([`enabled`]); a [`Printed`]
/// instead of a panic on a write error
macro_rules! cprint {
    ($($arg:tt)*) => {
        $crate::color::write_stdout(&$crate::color::paint(
            &format!($($arg)*),
            $crate::color::enabled(),
        ))
    };
}
pub(crate) use cprint;

/// `eprint!` honoring the stderr color switch ([`stderr_enabled`]); a write
/// error is ignored instead of a panic
macro_rules! ceprint {
    ($($arg:tt)*) => {
        $crate::color::write_stderr(&$crate::color::paint(
            &format!($($arg)*),
            $crate::color::stderr_enabled(),
        ))
    };
}
pub(crate) use ceprint;

#[cfg(test)]
mod tests {
    use super::*;

    use ColorChoice::{Always, Auto, Never};

    #[rstest::rstest]
    #[case::auto_tty(Auto, true, None, true)]
    #[case::auto_piped(Auto, false, None, false)]
    #[case::auto_tty_env_set(Auto, true, Some("1"), false)]
    #[case::auto_tty_env_any_value(Auto, true, Some("false"), false)]
    #[case::auto_tty_env_empty(Auto, true, Some(""), true)]
    #[case::auto_piped_env_empty(Auto, false, Some(""), false)]
    #[case::auto_piped_env_set(Auto, false, Some("1"), false)]
    #[case::always_tty(Always, true, None, true)]
    #[case::always_piped(Always, false, None, true)]
    #[case::always_beats_env(Always, false, Some("1"), true)]
    #[case::always_tty_env_set(Always, true, Some("1"), true)]
    #[case::never_tty(Never, true, None, false)]
    #[case::never_piped(Never, false, None, false)]
    #[case::never_env_empty(Never, true, Some(""), false)]
    fn test_should_color(
        #[case] choice: ColorChoice,
        #[case] tty: bool,
        #[case] env: Option<&str>,
        #[case] expected: bool,
    ) {
        assert_eq!(should_color(choice, tty, env.map(OsStr::new)), expected);
    }

    #[rstest::rstest]
    #[case::stdout_tty_stderr_piped(Auto, true, false, (true, false))]
    #[case::stdout_piped_stderr_tty(Auto, false, true, (false, true))]
    #[case::always_both_piped(Always, false, false, (true, true))]
    #[case::never_both_tty(Never, true, true, (false, false))]
    fn test_console_color_decides_per_stream(
        #[case] choice: ColorChoice,
        #[case] stdout_tty: bool,
        #[case] stderr_tty: bool,
        #[case] expected: (bool, bool),
    ) {
        let colors = ConsoleColor::decide(choice, stdout_tty, stderr_tty, None);
        assert_eq!((colors.stdout, colors.stderr), expected);
    }

    #[test]
    fn test_paint_strips_csi_when_off() {
        let s = "\x1b[1;31mred\x1b[0m plain \x1b[2Kx";
        assert_eq!(paint(s, false), "red plain x");
        assert_eq!(paint(s, true), s);
    }

    #[test]
    fn test_paint_strips_osc_when_off() {
        let link = "\x1b]8;;https://x\x1b\\file.rs\x1b]8;;\x1b\\:1";
        assert_eq!(paint(link, false), "file.rs:1");
        assert_eq!(paint("\x1b]0;title\x07ok", false), "ok");
        // Unterminated: ends at the newline, which is kept
        assert_eq!(paint("a\x1b]0;title\nb", false), "a\nb");
        assert_eq!(paint(link, true), link);
    }

    #[test]
    fn test_paint_malformed_csi_keeps_following_text() {
        // Truncated CSI: `\n` is not a param/intermediate byte, so it ends it
        assert_eq!(paint("\x1b[31\nerror", false), "\nerror");
        assert_eq!(paint("a\x1b[", false), "a");
    }

    #[test]
    fn test_paint_keeps_non_escape_text() {
        assert_eq!(paint("✓ ok [1] ~", false), "✓ ok [1] ~");
    }

    fn stdout_error(kind: std::io::ErrorKind) -> StdoutError {
        StdoutError(std::io::Error::from(kind))
    }

    #[test]
    fn test_closed_pipe_is_no_error() {
        let closed = closed_pipe_ok(Err(stdout_error(std::io::ErrorKind::BrokenPipe)));
        assert!(closed.is_ok());
        assert!(closed_pipe_ok(Ok(())).is_ok());
    }

    #[test]
    fn test_other_stdout_write_error_stays_an_error() {
        let full = closed_pipe_ok(Err(stdout_error(std::io::ErrorKind::StorageFull)));
        let err = anyhow::Error::from(full.unwrap_err());
        let text = format!("{err:#}");
        assert!(text.starts_with("Failed to write to stdout: "), "{text}");
    }

    /// Stderr color off (stdout on): the rendered panic report (of a caught
    /// `panic!("boom")`) has no ANSI escape. One test only: building the
    /// hooks sets color-spantrace's theme, once per process.
    #[test]
    fn test_panic_report_follows_stderr_color() {
        use std::sync::{Arc, Mutex};
        let colors = ConsoleColor {
            stdout: true,
            stderr: false,
        };
        let (hook, _) = panic_hook(colors).into_hooks();
        let report = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&report);
        let previous = std::panic::take_hook();
        // Only our panic: one of another test thread (plain `cargo test`)
        // must not overwrite the report
        std::panic::set_hook(Box::new(move |info| {
            if info.payload().downcast_ref::<&str>() == Some(&"boom") {
                *sink.lock().unwrap() = hook.panic_report(info).to_string();
            }
        }));
        let _ = std::panic::catch_unwind(|| panic!("boom"));
        // Drops our hook, and with it `sink`
        std::panic::set_hook(previous);
        let plain = Arc::into_inner(report).unwrap().into_inner().unwrap();
        assert!(plain.contains("Message:  boom"), "{plain:?}");
        assert!(!plain.contains('\x1b'), "{plain:?}");
    }
}
