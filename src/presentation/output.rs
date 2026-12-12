//! One-line, colored status messages for Nawa commands.
//!
//! Status messages use one compact format. Informational and successful
//! messages go to stdout; warnings and errors go to stderr. ANSI styles are
//! adapted to the destination terminal and removed from ordinary pipes.

use anstream::{AutoStream, ColorChoice};
use anstyle::{AnsiColor, Style};
use std::fmt;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// How much output the process prints: `--quiet` (errors and summaries
/// only), the default, or `--verbose` (timings, cache decisions, full
/// paths/hashes, subprocess output).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verbosity {
    Quiet,
    Normal,
    Verbose,
}

/// Process-wide verbosity, set once from `main` (or left at Normal by
/// tests and library-style entry points). The output macros are global
/// functions without access to a `Ctx`, so — like the `NO_COLOR` /
/// `NAWA_COLOR` policy in `color.rs` — verbosity lives here, not in a
/// context object.
static VERBOSITY: AtomicU8 = AtomicU8::new(1);

/// Set the process-wide verbosity (call once at startup).
pub(crate) fn set_verbosity(v: Verbosity) {
    VERBOSITY.store(v as u8, Ordering::SeqCst);
}

/// The current verbosity.
pub(crate) fn verbosity() -> Verbosity {
    match VERBOSITY.load(Ordering::SeqCst) {
        0 => Verbosity::Quiet,
        2 => Verbosity::Verbose,
        _ => Verbosity::Normal,
    }
}

/// True when `--verbose` (or its `NAWA_VERBOSE` alias) was requested.
pub(crate) fn is_verbose() -> bool {
    verbosity() == Verbosity::Verbose
}

/// True when `--quiet` was requested.
pub(crate) fn is_quiet() -> bool {
    verbosity() == Verbosity::Quiet
}

/// Machine-readable mode (`--json`): stdout carries exactly one JSON
/// document, so every human status line — including the informational and
/// success lines that normally go to stdout — is redirected to stderr.
/// Set once from `main`, like verbosity.
static JSON_MODE: AtomicBool = AtomicBool::new(false);

/// Set machine-readable mode (call once at startup).
pub(crate) fn set_json_mode(on: bool) {
    JSON_MODE.store(on, Ordering::SeqCst);
}

/// True when `--json` was requested for this invocation.
pub(crate) fn json_mode() -> bool {
    JSON_MODE.load(Ordering::SeqCst)
}

/// Whether a message of `level` is shown at `verbosity`: quiet keeps
/// errors, warnings and success summaries, and drops plain informational
/// and note lines. Pure function so the policy is unit-testable without
/// mutating the process-wide setting.
fn visible(level: Level, verbosity: Verbosity) -> bool {
    match verbosity {
        Verbosity::Quiet => matches!(level, Level::Success | Level::Warning | Level::Error),
        _ => true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    Info,
    Success,
    Note,
    Warning,
    Error,
}

impl Level {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Info => "",
            Self::Success => "ok:",
            Self::Note => "note:",
            Self::Warning => "warning:",
            Self::Error => "error:",
        }
    }

    pub(crate) fn style(self) -> Style {
        match self {
            Self::Info => Style::new(),
            Self::Success => Style::new().fg_color(Some(AnsiColor::Green.into())).bold(),
            Self::Note => Style::new().fg_color(Some(AnsiColor::Cyan.into())),
            Self::Warning => Style::new().fg_color(Some(AnsiColor::Yellow.into())).bold(),
            Self::Error => Style::new().fg_color(Some(AnsiColor::Red.into())).bold(),
        }
    }

    fn stderr(self) -> bool {
        matches!(self, Self::Warning | Self::Error)
    }
}

fn color_choice<S: anstream::stream::RawStream>(raw: &S) -> ColorChoice {
    if crate::presentation::color::colors_enabled(raw.is_terminal()) {
        ColorChoice::Always
    } else {
        ColorChoice::Never
    }
}

fn write_line<W: Write>(stream: &mut W, level: Level, args: fmt::Arguments<'_>, stderr: bool) {
    let brand = crate::presentation::color::Palette::auto(if stderr {
        crate::presentation::color::Stream::Stderr
    } else {
        crate::presentation::color::Stream::Stdout
    })
    .brand("nawa:");
    let label = level.label();
    if label.is_empty() {
        let _ = writeln!(stream, "{brand} {args}");
    } else {
        let style = level.style();
        let _ = writeln!(stream, "{brand} {style}{label}{style:#} {args}");
    }
}

/// Emit a message using the default stream for its level.
pub(crate) fn emit(level: Level, args: fmt::Arguments<'_>) {
    emit_to(level, args, level.stderr());
}

/// Emit a message to stderr while retaining its semantic level.
pub(crate) fn emit_stderr(level: Level, args: fmt::Arguments<'_>) {
    emit_to(level, args, true);
}

fn emit_to(level: Level, args: fmt::Arguments<'_>, stderr: bool) {
    if !visible(level, verbosity()) {
        return;
    }
    // In --json mode stdout is reserved for the one JSON document.
    let stderr = stderr || json_mode();
    if stderr {
        let raw = io::stderr();
        let choice = color_choice(&raw);
        let mut stream = AutoStream::new(raw, choice);
        write_line(&mut stream, level, args, true);
    } else {
        let raw = io::stdout();
        let choice = color_choice(&raw);
        let mut stream = AutoStream::new(raw, choice);
        write_line(&mut stream, level, args, false);
    }
}

/// Write already-rendered diagnostics through an adaptive stream.
pub(crate) fn write_stderr(text: &str) {
    let raw = io::stderr();
    let choice = color_choice(&raw);
    let mut stream = AutoStream::new(raw, choice);
    let _ = stream.write_all(text.as_bytes());
}

/// Render an error with its full cause chain (and hint) to stderr, in the
/// same multi-line shape as the top-level exit path. Use for mid-command
/// failures instead of collapsing the chain with `{e:#}`.
pub(crate) fn emit_error_chain(e: &anyhow::Error) {
    let p = crate::presentation::color::Palette::auto(crate::presentation::color::Stream::Stderr);
    let rendered =
        crate::presentation::diag::render_error(e, &p, &crate::presentation::diag::Env::current());
    write_stderr(&rendered);
}

/// Same shape as [`emit_error_chain`], but as a warning (the command
/// continues after it).
pub(crate) fn emit_warning_chain(e: &anyhow::Error) {
    let p = crate::presentation::color::Palette::auto(crate::presentation::color::Stream::Stderr);
    let rendered = crate::presentation::diag::render_warning(
        e,
        &p,
        &crate::presentation::diag::Env::current(),
    );
    write_stderr(&rendered);
}

#[macro_export]
macro_rules! nawa_info {
    ($($arg:tt)*) => {
        $crate::presentation::output::emit($crate::presentation::output::Level::Info, format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! nawa_info_stderr {
    ($($arg:tt)*) => {
        $crate::presentation::output::emit_stderr($crate::presentation::output::Level::Info, format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! nawa_success {
    ($($arg:tt)*) => {
        $crate::presentation::output::emit($crate::presentation::output::Level::Success, format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! nawa_note {
    ($($arg:tt)*) => {
        $crate::presentation::output::emit($crate::presentation::output::Level::Note, format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! nawa_note_stderr {
    ($($arg:tt)*) => {
        $crate::presentation::output::emit_stderr($crate::presentation::output::Level::Note, format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! nawa_warn {
    ($($arg:tt)*) => {
        $crate::presentation::output::emit($crate::presentation::output::Level::Warning, format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! nawa_error {
    ($($arg:tt)*) => {
        $crate::presentation::output::emit($crate::presentation::output::Level::Error, format_args!($($arg)*))
    };
}

/// Informational output shown only at `--verbose` (timings, cache
/// decisions, full paths/hashes, subprocess output). Dropped in quiet
/// mode like any other `Info` line.
#[macro_export]
macro_rules! nawa_verbose {
    ($($arg:tt)*) => {
        if $crate::presentation::output::is_verbose() {
            $crate::presentation::output::emit($crate::presentation::output::Level::Info, format_args!($($arg)*))
        }
    };
}

/// A mid-command failure rendered with its full cause chain (and hint),
/// in the same multi-line shape as the top-level exit path.
#[macro_export]
macro_rules! nawa_error_chain {
    ($err:expr) => {
        $crate::presentation::output::emit_error_chain(&$err)
    };
}

/// The `--verbose` flag as a boolean expression, for layers below
/// presentation that need to gate work (not just a line) on verbosity
/// without importing the presentation layer.
#[macro_export]
macro_rules! nawa_is_verbose {
    () => {
        $crate::presentation::output::is_verbose()
    };
}

/// The `--quiet` flag as a boolean expression, same shape as
/// [`nawa_is_verbose!`].
#[macro_export]
macro_rules! nawa_is_quiet {
    () => {
        $crate::presentation::output::is_quiet()
    };
}

/// A mid-command warning rendered with its full cause chain (and hint).
#[macro_export]
macro_rules! nawa_warn_chain {
    ($err:expr) => {
        $crate::presentation::output::emit_warning_chain(&$err)
    };
}

// `Notice::emit` lives in `commands` (presentation): keeping it here would
// create presentation -> application -> presentation through the application
// use cases that import this module, and the layering gate forbids cycles.
// The application layer *returns* notices; the shell prints them.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_short_and_stable() {
        assert_eq!(Level::Info.label(), "");
        assert_eq!(Level::Success.label(), "ok:");
        assert_eq!(Level::Note.label(), "note:");
        assert_eq!(Level::Warning.label(), "warning:");
        assert_eq!(Level::Error.label(), "error:");
    }

    #[test]
    fn only_warnings_and_errors_default_to_stderr() {
        assert!(!Level::Info.stderr());
        assert!(!Level::Success.stderr());
        assert!(!Level::Note.stderr());
        assert!(Level::Warning.stderr());
        assert!(Level::Error.stderr());
    }

    #[test]
    fn status_styles_are_defined() {
        assert!(Level::Info.style().is_plain());
        assert!(!Level::Success.style().is_plain());
        assert!(!Level::Warning.style().is_plain());
        assert!(!Level::Error.style().is_plain());
    }

    #[test]
    fn quiet_keeps_summaries_and_drops_chatter() {
        for level in [Level::Success, Level::Warning, Level::Error] {
            assert!(
                visible(level, Verbosity::Quiet),
                "{level:?} shown when quiet"
            );
        }
        for level in [Level::Info, Level::Note] {
            assert!(
                !visible(level, Verbosity::Quiet),
                "{level:?} hidden when quiet"
            );
        }
        for level in [
            Level::Info,
            Level::Success,
            Level::Note,
            Level::Warning,
            Level::Error,
        ] {
            assert!(visible(level, Verbosity::Normal));
            assert!(visible(level, Verbosity::Verbose));
        }
    }
}
