//! The `dolly` command.

mod commands;
mod managed;
#[cfg(test)]
mod reference;
mod scaffold;

use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

/// Runs independent programs as modules that exchange messages reliably.
///
/// Exit status: 0 on success, 1 if the command failed, 2 if it was used
/// wrongly, 3 if an instance ran but a module did not work.
#[derive(Parser)]
#[command(name = "dolly", version, max_term_width = 100)]
struct Cli {
    /// Directory for installed packages and the manager.
    #[arg(long, global = true, env = "DOLLY_HOME", value_name = "DIR")]
    home: Option<PathBuf>,
    /// Print results as JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write, test and check module packages.
    #[command(subcommand)]
    Module(ModuleCommand),
    /// Install and list packages.
    #[command(subcommand)]
    Package(PackageCommand),
    /// Check a template, and optionally a deployment file, without running anything.
    Plan {
        template: PathBuf,
        #[arg(long, value_name = "FILE")]
        deploy: Option<PathBuf>,
    },
    /// Show how the connections of two templates differ.
    Diff { old: PathBuf, new: PathBuf },
    /// Create an instance in a new directory.
    Init { root: PathBuf, template: PathBuf },
    /// Run an instance in the foreground until Ctrl+C.
    Run(RunArguments),
    /// Show the identity, configuration and stored data of a stopped instance.
    Inspect { root: PathBuf },
    /// Create a new instance with the same template, without any data.
    Clone {
        source: PathBuf,
        target: PathBuf,
        /// Label of the new instance.
        #[arg(long)]
        label: String,
    },
    /// Change a stopped instance to a new template.
    Apply {
        root: PathBuf,
        template: PathBuf,
        /// Configuration version the change is based on, see `inspect`.
        #[arg(long, value_name = "CFG")]
        base: u64,
        /// Allow the change to add or remove modules and connections.
        #[arg(long)]
        connections: bool,
        /// Lose messages that have no place in the new connections, instead of
        /// refusing the change.
        #[arg(long)]
        discard: bool,
        /// Only show what would change.
        #[arg(long)]
        dry_run: bool,
    },
    /// Accept an instance directory that was moved. Its original must be gone.
    Adopt { root: PathBuf },
    /// Run the manager in the foreground. Ending it does not end any instance.
    Manager {
        #[command(flatten)]
        confinement: Confinement,
    },
    /// Work with instances through the running manager.
    #[command(subcommand)]
    Instance(managed::InstanceCommand),
    /// Let a browser on this machine use the web console of the manager.
    #[command(subcommand)]
    Web(managed::WebCommand),
}

#[derive(Subcommand)]
enum ModuleCommand {
    /// Create a new package that already works.
    New {
        directory: PathBuf,
        #[arg(long, value_enum, default_value = "python")]
        language: Language,
        /// Package name. The name of the directory if absent.
        #[arg(long)]
        name: Option<String>,
    },
    /// Check the manifest and files of a package.
    Check { directory: PathBuf },
    /// Run the test cases in the package's `tests` directory.
    Test {
        directory: PathBuf,
        /// Run only cases whose file name contains this text.
        #[arg(long)]
        only: Option<String>,
        /// Show the module's diagnostic output for passed cases too.
        #[arg(long, short)]
        verbose: bool,
        #[command(flatten)]
        confinement: Confinement,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Language {
    Python,
    Node,
    Rust,
}

#[derive(Subcommand)]
enum PackageCommand {
    /// Copy packages into the package directory and show what they ask for.
    Install {
        #[arg(required = true)]
        directories: Vec<PathBuf>,
    },
    /// List installed packages.
    List,
    /// Delete an installed release. Check every instance first. An instance
    /// that still uses this release will fail to start again without it.
    Remove { name: String, release: String },
}

#[derive(clap::Args)]
struct Confinement {
    /// Run the modules with all your rights instead of confining them. Only
    /// for packages you trust like your own programs.
    #[arg(long, env = "DOLLY_UNCONFINED", value_parser = clap::builder::FalseyValueParser::new())]
    unconfined: bool,
}

#[derive(clap::Args)]
struct RunArguments {
    root: PathBuf,
    /// Where the needed services are.
    #[arg(long, value_name = "FILE")]
    deploy: Option<PathBuf>,
    /// Stop when all modules are waiting and no message can move.
    #[arg(long)]
    until_idle: bool,
    /// Give up and stop after this time.
    #[arg(long, value_name = "SECONDS", value_parser = deadline)]
    deadline: Option<Duration>,
    /// Do not copy the modules' diagnostic output to standard error.
    #[arg(long, short)]
    quiet: bool,
    #[command(flatten)]
    confinement: Confinement,
    /// Identity of this run, set by the manager.
    #[arg(long, hide = true)]
    epoch: Option<String>,
    /// Socket of the manager that has to confirm this run.
    #[arg(long, hide = true, requires = "epoch")]
    manager: Option<PathBuf>,
    /// Systemd lets this process divide its control group.
    #[arg(long, hide = true)]
    delegated: bool,
}

fn deadline(text: &str) -> Result<Duration, &'static str> {
    let invalid = "give a finite number of seconds between 0 and 1000000000";
    let seconds = text.parse::<f64>().map_err(|_| invalid)?;
    if !(0.0..=1e9).contains(&seconds) {
        return Err(invalid);
    }
    Ok(Duration::from_secs_f64(seconds))
}

#[test]
fn a_deadline_must_be_a_finite_duration() {
    for text in ["NaN", "inf", "-inf", "-1", "1e30"] {
        assert!(Cli::try_parse_from(["dolly", "run", "demo", "--deadline", text]).is_err());
    }
    assert_eq!(deadline("0.5"), Ok(Duration::from_millis(500)));
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match commands::execute(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("dolly: {e}");
            ExitCode::FAILURE
        }
    }
}
