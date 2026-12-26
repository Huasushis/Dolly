//! Writes `docs/cli.md` from the definitions of the commands, and
//! `docs/management.md` from the table of the manager's operations.
//!
//! The tests fail when a file is out of date. To update them:
//! `DOLLY_UPDATE_DOCS=1 cargo test -p dolly-cli reference`

use clap::{Arg, Command, CommandFactory};
use dolly_host::control::CODES;
use dolly_manager::operations::{Kind, OPERATIONS, Subject};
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

const MANAGEMENT: &str = "\
# Management interface

<!-- Generated from the program. To update: DOLLY_UPDATE_DOCS=1 cargo test -p dolly-cli reference -->

Everything the manager can be asked. The commands `dolly instance` and `dolly web`
and the [web console](instances.md#in-a-browser) use nothing else. For a script,
`dolly --json instance …` is the simplest way: it prints the answers described here.

A program can also ask directly, over the socket `manager/manager.sock` in the
directory of the manager. A request is a
[frame](protocol.md#frames), as in the protocol for modules:

```json
{\"id\": 1, \"op\": \"stop\", \"p\": {\"instance\": \"one\", \"op\": \"nightly-17\", \"args\": {}}}
```

The answer has the same `id`, and either `ok` with the result or `error` with `code`
and `message`. Requests on one connection are answered one after the other, and a
connection without requests is closed after 30 seconds.

The inner object always has the same parts:

| Part | Meaning |
|---|---|
| `instance` | Name or identity of the instance |
| `op` | Only for changes, and then required: an identifier you choose. The manager answers repeated requests with the saved result while it is retained. See [retention and retries](instances.md#repeating-a-command-safely) |
| `seq` | Only for changes: refuse if the instance is not in the state with this number any more |
| `args` | The fields listed below |

A change is answered with `op`, `by`, `state`, `result` and `request`. `state` is `applied`,
`rejected` or `unknown`. Starting, stopping and restarting an instance can also report
`applying`, `blocked` or `superseded` if another command followed. Restarting a module
can report `blocked` with the reason no replacement started. Look up the saved result
with `operation`. See [pausing exchanges](instances.md#pausing-exchanges) and
[module generations](instances.md#when-a-module-fails) for the receipt fields.

Three **rights** exist, each including those before: `look`, `operate` and `own`. The
socket belongs to your user and has all of them. A session of the web console has
`operate`, or `look` if it was opened with `--read-only`.

";

fn kind(kind: Kind) -> String {
    match kind {
        Kind::Text => "text".into(),
        Kind::Module => "name of a module".into(),
        Kind::Action => "name of an action".into(),
        Kind::Modules => "list of modules".into(),
        Kind::Directory => "absolute path".into(),
        Kind::Number { min, max: u64::MAX } => format!("number from {min}"),
        Kind::Number { min, max } => format!("number from {min} to {max}"),
        Kind::Flag => "`true` or `false`".into(),
        Kind::Template => "[template](files.md#instance-template)".into(),
        Kind::Deployment => "[deployment file](files.md#deployment-file)".into(),
        Kind::Values => "object".into(),
    }
}

fn management() -> String {
    let mut out = MANAGEMENT.to_string();
    for (title, is_change) in [("Looking", false), ("Changing", true)] {
        writeln!(out, "## {title}\n").unwrap();
        for o in OPERATIONS.iter().filter(|o| o.is_change == is_change) {
            let subject = match o.subject {
                Subject::None => "",
                Subject::OneOrAll => " `instance` is optional.",
                Subject::One => " About one `instance`.",
                Subject::New => " `instance` is the new name.",
            };
            let right = format!("{:?}", o.right).to_lowercase();
            writeln!(out, "### `{}`\n\n{}{subject} Right: `{right}`.\n", o.name, o.summary)
                .unwrap();
            for f in o.fields {
                let required = if f.required { ", required" } else { "" };
                let summary = if f.summary.is_empty() { "" } else { ". " };
                let line =
                    format!("- `{}`: {}{required}{summary}{}", f.name, kind(f.kind), f.summary);
                writeln!(out, "{line}").unwrap();
            }
            if !o.fields.is_empty() {
                out.push('\n');
            }
        }
    }
    out += "## Error codes\n\n| Code | Meaning |\n|---|---|\n";
    for (code, meaning) in CODES {
        writeln!(out, "| `{code}` | {meaning} |").unwrap();
    }
    out
}

fn is_current(name: &str, text: &str) {
    let text = format!("{}\n", text.trim_end());
    let file = format!("{}/../../docs/{name}", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("DOLLY_UPDATE_DOCS").is_some() {
        std::fs::write(&file, &text).unwrap();
    }
    let found = std::fs::read_to_string(&file).unwrap_or_default();
    assert!(found == text, "docs/{name} is out of date, see src/reference.rs");
}

#[test]
fn reference_of_commands_is_current() {
    let mut text = INTRODUCTION.to_string();
    write_command(&mut text, "dolly", &crate::Cli::command());
    is_current("cli.md", &text);
}

#[test]
fn reference_of_operations_is_current() {
    is_current("management.md", &management());
}
