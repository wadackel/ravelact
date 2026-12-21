mod shell_completion;

use anyhow::Result;
use clap::{CommandFactory, Parser};
use clap_complete::env::{CompleteEnv, Shells};
use ravelact::cli::Cli;

use shell_completion::{FilteredBash, FilteredFish, FilteredZsh};

fn main() -> Result<()> {
    CompleteEnv::with_factory(Cli::command)
        .shells(Shells(&[&FilteredBash, &FilteredZsh, &FilteredFish]))
        .complete();

    let cli = Cli::parse();
    restore_default_sigpipe(&cli);
    let code = cli.run()?;
    std::process::exit(code);
}

/// Rust starts every process with SIGPIPE ignored, so `println!` on a closed
/// stdout (`ravelact dump | head`) panics instead of ending quietly. Restoring
/// the default disposition once here gives the usual CLI behavior without
/// touching each print site. `browse` keeps the ignore: its HTTP server must
/// see EPIPE as an error on a dropped client rather than die from the signal.
#[cfg(unix)]
fn restore_default_sigpipe(cli: &Cli) {
    if matches!(cli.command, ravelact::cli::Command::Browse { .. }) {
        return;
    }
    // SAFETY: `signal` with SIG_DFL runs before any thread is spawned and
    // installs no handler code.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn restore_default_sigpipe(_cli: &Cli) {}
