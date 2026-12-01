//! Standard output that tolerates a reader closing the pipe early.
//!
//! Rust ignores `SIGPIPE`, so `println!` panics when the reader of `hsync-cli … | head` closes
//! the pipe. The commands write through [`out!`] and [`outln!`] instead: a closed pipe ends the
//! process quietly with exit code 0, as a shell pipeline expects.

use std::fmt;
use std::io::{self, Write};

/// Writes `args` to stdout. When the reader has closed the pipe, the process exits with code 0;
/// on any other write failure it reports the failure on stderr and exits with code 1.
pub fn write_stdout(args: fmt::Arguments<'_>) {
    let result = io::stdout().lock().write_fmt(args);
    if let Err(err) = result {
        if err.kind() == io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        eprintln!("error [error.file.io]: failed to write to stdout: {err}");
        std::process::exit(1);
    }
}

/// `print!` that ends the process quietly once stdout is closed (see [`write_stdout`]).
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::output::write_stdout(format_args!($($arg)*))
    };
}

/// `println!` that ends the process quietly once stdout is closed (see [`write_stdout`]).
macro_rules! outln {
    () => {
        $crate::output::write_stdout(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::output::write_stdout(format_args!("{}\n", format_args!($($arg)*)))
    };
}
