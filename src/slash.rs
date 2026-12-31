use serde_json::{json, Value};

pub struct Command {
    pub name: &'static str,
    pub scope: &'static str,
    pub description: &'static str,

    pub argument: Option<&'static str>,
}

pub const COMMANDS: &[Command] = &[
    Command {
        name: "/status",
        scope: "Session",
        description: "Show current session status",
        argument: None,
    },
    Command {
        name: "/compact",
        scope: "Session",
        description: "Compact conversation context",
        argument: None,
    },
    Command {
        name: "/clear",
        scope: "Session",
        description: "Start a fresh context on the next message",
        argument: None,
    },
    Command {
        name: "/usage",
        scope: "Session",
        description: "Toggle usage display",
        argument: Some("on|off"),
    },
    Command {
        name: "/stop",
        scope: "Session",
        description: "Stop the current response",
        argument: None,
    },
    Command {
        name: "/latest",
        scope: "Session",
        description: "Jump back to the latest transcript view",
        argument: None,
    },
    Command {
        name: "/activity",
        scope: "View",
        description: "Open the Activity panel",
        argument: None,
    },
];

pub fn list_text() -> String {
    let width = COMMANDS
        .iter()
        .map(|c| match c.argument {
            Some(arg) => c.name.len() + 1 + arg.len(),
            None => c.name.len(),
        })
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for command in COMMANDS {
        let form = match command.argument {
            Some(arg) => format!("{} {}", command.name, arg),
            None => command.name.to_string(),
        };
        lines.push(format!(
            "{:<width$}  {:<8} {}",
            form,
            command.scope,
            command.description,
            width = width
        ));
    }
    lines.join("\n")
}

pub fn list_json() -> Value {
    json!({
        "commands": COMMANDS
            .iter()
            .map(|command| json!({
                "name": command.name,
                "scope": command.scope,
                "description": command.description,
                "argument": command.argument,
            }))
            .collect::<Vec<_>>(),
    })
}

pub fn find(name: &str) -> Option<&'static Command> {
    let normalised = if name.starts_with('/') {
        name.to_string()
    } else {
        format!("/{name}")
    };
    COMMANDS.iter().find(|command| command.name == normalised)
}

pub fn build(name: &str, args: &[String]) -> anyhow::Result<String> {
    let name = name.trim();
    if name.is_empty() {
        anyhow::bail!("a slash command needs a name, e.g. `muse slash /status`");
    }
    let body = name.trim_start_matches('/');
    if body.is_empty() {
        anyhow::bail!("`/` alone is not a command");
    }
    if body.chars().any(char::is_whitespace) {
        anyhow::bail!(
            "the command name must be one word; put its argument after it \
             (e.g. `muse slash /usage on`)"
        );
    }

    if let Some(command) = COMMANDS.iter().find(|c| c.name == format!("/{body}")) {
        if let Some(argument) = command.argument {
            if args.is_empty() {
                anyhow::bail!("`{}` needs an argument: {}", command.name, argument);
            }
        }
    }
    let line = if args.is_empty() {
        format!("/{body}")
    } else {
        format!("/{body} {}", args.join(" "))
    };
    if line.contains('\n') || line.contains('\r') {
        anyhow::bail!("a slash command must be a single line");
    }
    Ok(line)
}
