//! Writes `docs/cli.md` from the definitions of the commands.
//!
//! The test fails when the file is out of date. To update it:
//! `DOLLY_UPDATE_DOCS=1 cargo test -p dolly-cli reference`

use clap::{Arg, Command, CommandFactory};
use std::fmt::Write;

const INTRODUCTION: &str = "\
# Commands

<!-- Generated from the program. To update: DOLLY_UPDATE_DOCS=1 cargo test -p dolly-cli reference -->

";

fn help(text: Option<&clap::builder::StyledStr>) -> String {
    let text = text.map(ToString::to_string).unwrap_or_default();
    // Single sentences lose their full stop on the way here.
    if text.is_empty() || text.ends_with('.') { text } else { text + "." }
}

fn option(argument: &Arg) -> String {
    let mut names = Vec::new();
    names.extend(argument.get_short().map(|s| format!("-{s}")));
    names.extend(argument.get_long().map(|l| format!("--{l}")));
    let mut text = names.join(", ");
    if argument.get_action().takes_values() {
        let value = argument.get_value_names().map(|v| v[0].to_string());
        let value = value.unwrap_or_else(|| argument.get_id().as_str().to_uppercase());
        text += &if names.is_empty() { format!("<{value}>") } else { format!(" <{value}>") };
    }
    text
}

fn write_command(out: &mut String, path: &str, command: &Command) {
    let about = help(command.get_long_about().or(command.get_about()));
    let global = path == "dolly";
    let arguments: Vec<&Arg> = command
        .get_arguments()
        .filter(|a| !a.is_hide_set() && !["help", "version"].contains(&a.get_id().as_str()))
        .collect();
    let runs = !command.has_subcommands();
    if runs || global {
        writeln!(out, "## `{path}`\n\n{about}\n").unwrap();
    }
    if runs {
        let usage = command.clone().bin_name(path).render_usage().to_string();
        writeln!(out, "```text\n{}\n```\n", usage.trim_start_matches("Usage: ")).unwrap();
    }
    for argument in &arguments {
        let mut text = help(argument.get_long_help().or(argument.get_help()));
        let defaults: Vec<_> =
            argument.get_default_values().iter().map(|v| v.to_string_lossy()).collect();
        if argument.get_action().takes_values() && !defaults.is_empty() {
            write!(text, " Default: `{}`.", defaults.join(" ")).unwrap();
        }
        let choices: Vec<_> =
            argument.get_possible_values().iter().map(|v| format!("`{}`", v.get_name())).collect();
        if argument.get_action().takes_values() && !choices.is_empty() {
            write!(text, " One of {}.", choices.join(", ")).unwrap();
        }
        if let Some(variable) = argument.get_env() {
            write!(text, " Environment variable: `{}`.", variable.to_string_lossy()).unwrap();
        }
        let text = text.trim();
        let separator = if text.is_empty() { "" } else { ": " };
        writeln!(out, "- `{}`{separator}{text}", option(argument)).unwrap();
    }
    if !arguments.is_empty() {
        out.push('\n');
    }
    for child in command.get_subcommands().filter(|c| c.get_name() != "help") {
        write_command(out, &format!("{path} {}", child.get_name()), child);
    }
}

#[test]
fn reference_is_current() {
    let mut text = INTRODUCTION.to_string();
    write_command(&mut text, "dolly", &crate::Cli::command());
    let text = format!("{}\n", text.trim_end());
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/cli.md");
    if std::env::var_os("DOLLY_UPDATE_DOCS").is_some() {
        std::fs::write(file, &text).unwrap();
    }
    let found = std::fs::read_to_string(file).unwrap_or_default();
    assert!(found == text, "docs/cli.md is out of date, see src/reference.rs");
}
