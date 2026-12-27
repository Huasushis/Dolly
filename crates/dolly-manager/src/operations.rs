//! Everything the manager can be asked, in one table.
//!
//! The table decides which requests are accepted and by whom. The commands of
//! the command line, the forms of the web console and `docs/management.md` are
//! made from it, so they cannot differ from what the manager does.

use dolly_host::control::{Refusal, refuse};
use serde::Serialize;
use serde_json::{Map, Value};

/// What somebody is allowed to do. Each one includes those before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Right {
    /// See what is happening.
    Look,
    /// Change instances.
    Operate,
    /// Decide who may use the web console. Only over the manager's socket.
    Own,
}

/// Which instance an operation is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Subject {
    /// None, it is about the manager.
    None,
    /// One, or all of them.
    OneOrAll,
    /// One that exists, by name or identity.
    One,
    /// The name of a new one.
    New,
}

/// Where the command line offers an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Command {
    /// As `dolly instance NAME`.
    Instance,
    /// As `dolly web …`, written by hand.
    Web,
    /// Not at all: made for the web console.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Kind {
    Text,
    /// A module of the instance.
    Module,
    /// An action that a package declares.
    Action,
    /// Several modules.
    Modules,
    /// A directory on the machine of the manager.
    Directory,
    Number {
        min: u64,
        max: u64,
    },
    Flag,
    /// An instance template.
    Template,
    /// A deployment file.
    Deployment,
    /// Values by name.
    Values,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Field {
    pub name: &'static str,
    #[serde(flatten)]
    pub kind: Kind,
    pub required: bool,
    /// The command line takes it by its place instead of by its name.
    pub positional: bool,
    pub summary: &'static str,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub name: &'static str,
    pub summary: &'static str,
    pub subject: Subject,
    pub right: Right,
    /// It changes something. Such a request has an identifier, under which its
    /// result is stored, and may name the `seq` it is based on.
    pub is_change: bool,
    pub command: Command,
    pub fields: &'static [Field],
}

const fn required(name: &'static str, kind: Kind, summary: &'static str) -> Field {
    Field { name, kind, required: true, positional: true, summary }
}

const fn optional(name: &'static str, kind: Kind, summary: &'static str) -> Field {
    Field { name, kind, required: false, positional: false, summary }
}

const fn last(name: &'static str, kind: Kind, summary: &'static str) -> Field {
    Field { name, kind, required: false, positional: true, summary }
}

const fn look(
    name: &'static str,
    subject: Subject,
    summary: &'static str,
    fields: &'static [Field],
) -> Operation {
    let right = Right::Look;
    Operation {
        name,
        summary,
        subject,
        right,
        is_change: false,
        command: Command::Instance,
        fields,
    }
}

const fn change(
    name: &'static str,
    subject: Subject,
    summary: &'static str,
    fields: &'static [Field],
) -> Operation {
    let right = Right::Operate;
    Operation { name, summary, subject, right, is_change: true, command: Command::Instance, fields }
}

const DEPLOY: Field =
    optional("deploy", Kind::Deployment, "Deployment file: what the modules may use.");
const MODULE: Field = required("module", Kind::Module, "");
const GENERATION: Field = optional(
    "gen",
    Kind::Number { min: 1, max: u64::MAX },
    "Refuse if the module has a process with another number by now.",
);
const CONNECTIONS: Field = optional(
    "connections",
    Kind::Flag,
    "Allow the change to add or remove modules and connections.",
);

pub const OPERATIONS: &[Operation] = &[
    look("list", Subject::None, "Show all instances: what they should do and what they do.", &[]),
    look("status", Subject::One, "Show one instance with its modules, queues and counters.", &[]),
    look(
        "graph",
        Subject::One,
        "Show the connections of a running instance, and which formats its modules understand.",
        &[],
    ),
    look("metrics", Subject::OneOrAll, "Show measurements in the text format of Prometheus.", &[]),
    look(
        "watch",
        Subject::None,
        "Wait for changes of any instance and show them.",
        &[
            optional(
                "after",
                Kind::Text,
                "Place in the changes, as `cursor` in an earlier answer.",
            ),
            optional(
                "timeout",
                Kind::Number { min: 0, max: 60 },
                "Answer after this many seconds at the latest, 25 if absent.",
            ),
        ],
    ),
    look(
        "events",
        Subject::OneOrAll,
        "Show what happened to the instances, and who asked for it.",
        &[
            optional("after", Kind::Number { min: 0, max: u64::MAX }, "Only after this number."),
            optional(
                "limit",
                Kind::Number { min: 1, max: 1000 },
                "At most this many, 200 if absent.",
            ),
        ],
    ),
    look(
        "log",
        Subject::One,
        "Show the latest diagnostic output of a module.",
        &[
            MODULE,
            optional(
                "lines",
                Kind::Number { min: 1, max: 1000 },
                "At most this many, 50 if absent.",
            ),
        ],
    ),
    look("history", Subject::One, "List the latest configurations.", &[]),
    look(
        "configuration",
        Subject::One,
        "Show the template of the current or an earlier configuration.",
        &[optional("version", Kind::Number { min: 1, max: u64::MAX }, "Version, see `history`.")],
    ),
    look(
        "actions",
        Subject::One,
        "Show what can be asked of the modules, and the latest requests.",
        &[],
    ),
    look(
        "operation",
        Subject::None,
        "Look up the result of an earlier operation.",
        &[required("id", Kind::Text, "")],
    ),
    look("packages", Subject::None, "Show the installed packages with their manifests.", &[]),
    look(
        "validate",
        Subject::None,
        "Check a template, and optionally a deployment file.",
        &[required("template", Kind::Template, ""), DEPLOY],
    ),
    Operation {
        right: Right::Operate,
        ..look(
            "plan",
            Subject::One,
            "Prepare a change and show what it means. Without a template, the current one is kept.",
            &[
                last("template", Kind::Template, ""),
                optional(
                    "version",
                    Kind::Number { min: 1, max: u64::MAX },
                    "Go back to the template of this version, see `history`.",
                ),
                DEPLOY,
            ],
        )
    },
    change(
        "apply",
        Subject::One,
        "Carry out a planned change.",
        &[
            required("plan", Kind::Text, ""),
            CONNECTIONS,
            optional(
                "within",
                Kind::Number { min: 0, max: 600 },
                "Give up if messages on connections that go away are not consumed in this many \
                 seconds, 10 if absent.",
            ),
            optional("discard", Kind::Flag, "Lose such messages instead of waiting."),
        ],
    ),
    change(
        "create",
        Subject::New,
        "Create an instance in the manager's directory.",
        &[required("template", Kind::Template, ""), DEPLOY],
    ),
    change(
        "register",
        Subject::New,
        "Let the manager take care of an existing instance directory.",
        &[required("root", Kind::Directory, ""), DEPLOY],
    ),
    change(
        "forget",
        Subject::One,
        "Remove a stopped instance from the manager. Its directory stays.",
        &[],
    ),
    change("start", Subject::One, "Start an instance and keep it running.", &[]),
    change(
        "stop",
        Subject::One,
        "Stop an instance. Unprocessed messages stay for the next start.",
        &[],
    ),
    change("restart", Subject::One, "Replace the current run by a new one.", &[]),
    change(
        "pause",
        Subject::One,
        "Stop exchanging messages. Modules keep running.",
        &[optional("modules", Kind::Modules, "Only this module. Can be repeated.")],
    ),
    change(
        "resume",
        Subject::One,
        "Exchange messages again.",
        &[optional("modules", Kind::Modules, "Only this module. Can be repeated.")],
    ),
    change(
        "refill",
        Subject::One,
        "Set the remaining publications of a loop with a fixed budget.",
        &[
            required("budget", Kind::Number { min: 1, max: 1_000_000 }, ""),
            required(
                "members",
                Kind::Modules,
                "The modules of the loop, exactly as in the template.",
            ),
        ],
    ),
    change(
        "deploy",
        Subject::One,
        "Set the deployment file for the next start. To change a running instance, use `plan`.",
        &[last("deploy", Kind::Deployment, "Leave out to remove it.")],
    ),
    change(
        "action",
        Subject::One,
        "Ask a module to do something its package offers, see `actions`.",
        &[
            MODULE,
            required("action", Kind::Action, ""),
            optional("set", Kind::Values, "A value as KEY=VALUE. Can be repeated."),
            optional(
                "within",
                Kind::Number { min: 1, max: 31_536_000 },
                "Give up if the module does not get the request in this many seconds.",
            ),
        ],
    ),
    change(
        "restart-module",
        Subject::One,
        "Replace the process of one module, also after it was quarantined.",
        &[MODULE, GENERATION],
    ),
    change(
        "quarantine-module",
        Subject::One,
        "End the process of one module and keep it ended.",
        &[MODULE, GENERATION],
    ),
    Operation {
        command: Command::None,
        ..look("operations", Subject::None, "Show this table.", &[])
    },
    Operation {
        command: Command::None,
        ..look("layout", Subject::One, "Where the web console draws the modules.", &[])
    },
    Operation {
        command: Command::None,
        ..change(
            "arrange",
            Subject::One,
            "Store where the web console draws the modules. Has no effect on the instance.",
            &[required("places", Kind::Values, "By module or hub: its place as [x, y].")],
        )
    },
    Operation {
        right: Right::Own,
        command: Command::Web,
        ..look(
            "web-open",
            Subject::None,
            "Make an address that opens the web console once.",
            &[optional(
                "read-only",
                Kind::Flag,
                "The console can show everything, but change nothing.",
            )],
        )
    },
    Operation {
        right: Right::Own,
        command: Command::Web,
        ..look("web-sessions", Subject::None, "List the open sessions of the web console.", &[])
    },
    Operation {
        right: Right::Own,
        command: Command::Web,
        ..look(
            "web-close",
            Subject::None,
            "End one or all sessions of the web console.",
            &[last("session", Kind::Text, "All if absent.")],
        )
    },
];

pub fn find(name: &str) -> Option<&'static Operation> {
    OPERATIONS.iter().find(|o| o.name == name)
}

fn wrong<T>(text: String) -> Result<T, Refusal> {
    refuse("BAD_FIELDS", text)
}

/// Who asks for something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operator {
    /// For the list of events.
    pub name: String,
    pub right: Right,
}

/// A request that agrees with the table.
#[derive(Debug, Clone)]
pub struct Request {
    pub operation: &'static Operation,
    /// Empty if it is about none, or all.
    pub instance: String,
    pub args: Map<String, Value>,
    /// Identifier of a change.
    pub id: String,
    pub seq: Option<u64>,
}

impl Request {
    /// Checks the rights first, then the shape. Whether the values make sense
    /// is up to whoever carries out the operation.
    pub fn check(operator: &Operator, name: &str, p: Value) -> Result<Request, Refusal> {
        let Some(operation) = find(name) else {
            return refuse("UNSUPPORTED", format!("unknown operation {name:?}"));
        };
        if operator.right < operation.right {
            return refuse("FORBIDDEN", format!("{} may not use {name:?}", operator.name));
        }
        let Value::Object(mut p) = p else { return wrong("parameters must be an object".into()) };
        let mut text = |field: &str| match p.remove(field) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(_) => wrong(format!("{field:?} must be a text")),
        };
        let (instance, id) = (text("instance")?, text("op")?);
        match (operation.subject, &instance) {
            (Subject::One | Subject::New, None) => return wrong("\"instance\" is absent".into()),
            (Subject::None, Some(_)) => return wrong(format!("{name:?} has no \"instance\"")),
            _ => {}
        }
        if operation.is_change != id.is_some() {
            let text = if operation.is_change { "needs" } else { "does not have" };
            return wrong(format!("{name:?} {text} an identifier \"op\""));
        }
        if id.as_ref().is_some_and(|id| id.is_empty() || id.len() > 100) {
            return wrong("\"op\" must have 1 to 100 characters".into());
        }
        let seq = match p.remove("seq") {
            None => None,
            Some(seq) if operation.is_change && seq.is_u64() => seq.as_u64(),
            Some(_) => return wrong("\"seq\" must be a number, and only for changes".into()),
        };
        let args = match p.remove("args") {
            None => Map::new(),
            Some(Value::Object(args)) => args,
            Some(_) => return wrong("\"args\" must be an object".into()),
        };
        if let Some(unknown) = p.keys().next() {
            return wrong(format!("unknown field {unknown:?}"));
        }
        operation.check_arguments(&args).or_else(wrong)?;
        let instance = instance.unwrap_or_default();
        Ok(Request { operation, instance, args, id: id.unwrap_or_default(), seq })
    }

    fn value(&self, field: &str) -> &Value {
        debug_assert!(self.operation.fields.iter().any(|f| f.name == field), "{field}");
        self.args.get(field).unwrap_or(&Value::Null)
    }

    pub fn has(&self, field: &str) -> bool {
        !self.value(field).is_null()
    }

    /// Empty if absent.
    pub fn text(&self, field: &str) -> &str {
        self.value(field).as_str().unwrap_or_default()
    }

    pub fn number(&self, field: &str) -> Option<u64> {
        self.value(field).as_u64()
    }

    pub fn flag(&self, field: &str) -> bool {
        self.value(field) == true
    }

    pub fn json(&self, field: &str) -> Value {
        self.value(field).clone()
    }
}

impl Operation {
    fn check_arguments(&self, args: &Map<String, Value>) -> Result<(), String> {
        for (name, value) in args {
            let Some(field) = self.fields.iter().find(|f| f.name == name) else {
                return Err(format!("{} has no field {name:?}", self.name));
            };
            field.kind.check(value).map_err(|e| format!("{name:?} must be {e}"))?;
        }
        let absent = |f: &&Field| f.required && !args.contains_key(f.name);
        match self.fields.iter().find(absent) {
            Some(field) => Err(format!("{} needs the field {:?}", self.name, field.name)),
            None => Ok(()),
        }
    }
}

impl Kind {
    fn check(self, value: &Value) -> Result<(), String> {
        let ok = match self {
            Kind::Text | Kind::Module | Kind::Action | Kind::Directory => {
                value.as_str().is_some_and(|t| !t.is_empty() && t.len() <= 4096)
            }
            Kind::Modules => value
                .as_array()
                .is_some_and(|a| !a.is_empty() && a.len() <= 64 && a.iter().all(Value::is_string)),
            Kind::Number { min, max } => value.as_u64().is_some_and(|n| (min..=max).contains(&n)),
            Kind::Flag => value.is_boolean(),
            Kind::Template | Kind::Values => value.is_object(),
            Kind::Deployment => value.is_object() || value.is_null(),
        };
        if ok { Ok(()) } else { Err(self.describe()) }
    }

    /// For people, after "must be".
    pub fn describe(self) -> String {
        match self {
            Kind::Text => "a text".into(),
            Kind::Module => "the name of a module".into(),
            Kind::Action => "the name of an action".into(),
            Kind::Directory => "the path of a directory".into(),
            Kind::Modules => "a list of 1 to 64 names of modules".into(),
            Kind::Number { min, max: u64::MAX } => format!("a number of at least {min}"),
            Kind::Number { min, max } => format!("a number from {min} to {max}"),
            Kind::Flag => "true or false".into(),
            Kind::Template => "an instance template".into(),
            Kind::Deployment => "the contents of a deployment file, or null".into(),
            Kind::Values => "an object with values by name".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(right: Right, name: &str, p: Value) -> Result<Request, &'static str> {
        let operator = Operator { name: "test".into(), right };
        Request::check(&operator, name, p).map_err(|r| r.code)
    }

    #[test]
    fn the_table_is_consistent() {
        for (i, o) in OPERATIONS.iter().enumerate() {
            assert!(OPERATIONS[..i].iter().all(|p| p.name != o.name), "{} twice", o.name);
            assert!(o.summary.ends_with('.'), "{}", o.name);
            assert!(!o.is_change || o.right >= Right::Operate, "{} changes something", o.name);
            assert!(o.subject != Subject::New || o.is_change);
            let reserved = ["instance", "op", "seq", "args"];
            assert!(o.fields.iter().all(|f| !reserved.contains(&f.name)));
            assert!(o.fields.iter().all(|f| f.required <= f.positional), "{}", o.name);
        }
    }

    #[test]
    fn rights_come_before_everything_else() {
        assert_eq!(check(Right::Look, "stop", json!({"nonsense": 1})).unwrap_err(), "FORBIDDEN");
        let deploy = json!({"instance": "a", "args": {"deploy": {}}});
        assert_eq!(check(Right::Look, "plan", deploy).unwrap_err(), "FORBIDDEN");
        assert_eq!(check(Right::Operate, "web-open", json!({})).unwrap_err(), "FORBIDDEN");
        assert!(check(Right::Own, "web-open", json!({})).is_ok());
        assert!(check(Right::Look, "list", json!({})).is_ok());
        // What only looks never needs more, except the two exceptions.
        let more: Vec<&str> = OPERATIONS
            .iter()
            .filter(|o| !o.is_change && o.right == Right::Operate)
            .map(|o| o.name)
            .collect();
        assert_eq!(more, ["plan"]);
    }

    #[test]
    fn requests_have_exactly_the_fields_of_the_table() {
        let ok = json!({"instance": "a", "op": "o", "seq": 3, "args": {"plan": "p", "within": 5}});
        let request = check(Right::Operate, "apply", ok).unwrap();
        assert_eq!((request.text("plan"), request.number("within")), ("p", Some(5)));
        assert!(!request.flag("discard") && !request.has("discard"));
        assert_eq!((request.id.as_str(), request.seq), ("o", Some(3)));
        let wrong = [
            json!({"op": "o", "args": {"plan": "p"}}),
            json!({"instance": "a", "args": {"plan": "p"}}),
            json!({"instance": "a", "op": "", "args": {"plan": "p"}}),
            json!({"instance": "a", "op": "o"}),
            json!({"instance": "a", "op": "o", "args": {"plan": ""}}),
            json!({"instance": "a", "op": "o", "args": {"plan": "p", "within": 601}}),
            json!({"instance": "a", "op": "o", "args": {"plan": "p", "within": "5"}}),
            json!({"instance": "a", "op": "o", "args": {"plan": "p", "discard": 1}}),
            json!({"instance": "a", "op": "o", "args": {"plan": "p", "force": true}}),
            json!({"instance": "a", "op": "o", "args": {"plan": "p"}, "right": "own"}),
            json!([]),
        ];
        for p in wrong {
            assert_eq!(check(Right::Own, "apply", p.clone()).unwrap_err(), "BAD_FIELDS", "{p}");
        }
        let named = json!({"instance": "a"});
        assert_eq!(check(Right::Look, "list", named).unwrap_err(), "BAD_FIELDS");
        assert_eq!(check(Right::Look, "status", json!({})).unwrap_err(), "BAD_FIELDS");
        assert_eq!(check(Right::Look, "metrics", json!({})).unwrap().instance, "");
        let marked = json!({"instance": "a", "op": "o"});
        assert_eq!(check(Right::Look, "status", marked).unwrap_err(), "BAD_FIELDS");
        assert_eq!(check(Right::Own, "destroy", json!({})).unwrap_err(), "UNSUPPORTED");
    }
}
