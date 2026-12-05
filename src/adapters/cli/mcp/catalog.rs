//! Derives MCP tools from the Clap command tree so tool inputs stay identical to CLI arguments.
//!
//! Tool calls are converted back into an argv and parsed by the same `Cli` parser, so defaults,
//! conflicts, and every value parser apply exactly as on the CLI.
//!
//! Write tools do not expose the CLI's `yes` flag. A tool call cannot prompt, and the client's
//! own approval step is the confirmation, so a write call performs the change unless it sets
//! `dry_run`.

use std::sync::Arc;

use clap::{ArgAction, CommandFactory, Parser};
use rmcp::model::{JsonObject, Tool, ToolAnnotations};
use serde_json::{Value, json};
use thiserror::Error;

use super::super::args::{Cli, Command};

/// Subcommand paths that are not exposed: authentication changes stay in the terminal, and the
/// server cannot serve itself.
const EXCLUDED_PATHS: &[&[&str]] = &[&["auth", "login"], &["auth", "logout"], &["mcp"]];

/// Global flags that do not apply to tool calls; tool results are always the JSON envelope.
const EXCLUDED_ARGUMENTS: &[&str] = &["debug", "json"];

const DRY_RUN_ARGUMENT: &str = "dry_run";

const YES_ARGUMENT: &str = "yes";

const MUTATION_GUIDANCE: &str = "Changes Venmo state: calling this tool performs the change. Set dry_run=true to validate and return the exact plan without performing it. If a call fails, read error.outcome before doing anything else and never retry unless it is not_performed. If it is unknown, check activity_list, requests_list, and the official Venmo app.";

/// CLI help sentences containing these lowercase phrases describe terminal confirmation, process
/// exit codes, or retry advice keyed to them. None applies to a tool call, and
/// `MUTATION_GUIDANCE` covers outcome handling instead.
const CLI_ONLY_PHRASES: &[&str] = &["confirmation defaults to no", "exit code", "do not retry"];

pub(super) struct Catalog {
    entries: Vec<Entry>,
}

pub(super) struct Entry {
    tool: Tool,
    path: Vec<String>,
    arguments: Vec<Argument>,
    /// The command takes the CLI's `yes` flag, which every call adds unless it sets `dry_run`.
    performs_with_yes: bool,
}

struct Argument {
    id: String,
    required: bool,
    kind: ArgumentKind,
}

enum ArgumentKind {
    Flag { long: String },
    Option { long: String },
    Positional { index: usize },
}

#[derive(Debug, Error)]
pub(super) enum ArgumentError {
    #[error("unknown argument `{0}`")]
    Unknown(String),
    #[error("missing required argument `{0}`")]
    Missing(String),
    #[error("argument `{0}` must be a boolean")]
    ExpectedBoolean(String),
    #[error("argument `{0}` must be a string or a number")]
    ExpectedScalar(String),
    #[error("{}", clap_message(.0))]
    Invalid(clap::Error),
}

impl Catalog {
    pub(super) fn from_cli() -> Self {
        let mut root = Cli::command();
        root.build();
        let mut leaves = Vec::new();
        collect(&root, &mut Vec::new(), &mut leaves);
        let tool_paths: Vec<&[String]> = leaves.iter().map(|(_, path)| path.as_slice()).collect();
        let entries = leaves
            .iter()
            .map(|(command, path)| Entry::new(command, path.clone(), &tool_paths))
            .collect();
        Self { entries }
    }

    pub(super) fn tools(&self) -> Vec<Tool> {
        self.entries
            .iter()
            .map(|entry| entry.tool.clone())
            .collect()
    }

    pub(super) fn find(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.tool.name == name)
    }
}

fn collect<'a>(
    command: &'a clap::Command,
    path: &mut Vec<String>,
    leaves: &mut Vec<(&'a clap::Command, Vec<String>)>,
) {
    for subcommand in command.get_subcommands() {
        // Clap generates a `help` subcommand at every level that has subcommands.
        if subcommand.get_name() == "help" {
            continue;
        }
        path.push(subcommand.get_name().to_owned());
        if !EXCLUDED_PATHS.iter().any(|excluded| excluded == path) {
            if subcommand.has_subcommands() {
                collect(subcommand, path, leaves);
            } else {
                leaves.push((subcommand, path.clone()));
            }
        }
        path.pop();
    }
}

impl Entry {
    fn new(command: &clap::Command, path: Vec<String>, tool_paths: &[&[String]]) -> Self {
        let exposed: Vec<&clap::Arg> = command
            .get_arguments()
            .filter(|argument| is_exposed(argument))
            .collect();
        let mutates = exposed
            .iter()
            .any(|argument| argument.get_id() == DRY_RUN_ARGUMENT);
        let performs_with_yes = command
            .get_arguments()
            .any(|argument| argument.get_id() == YES_ARGUMENT);
        let help = HelpRewriter::new(&exposed, tool_paths);

        let mut properties = JsonObject::new();
        let mut required = Vec::new();
        for argument in &exposed {
            let id = argument.get_id().as_str();
            properties.insert(id.to_owned(), property_schema(argument, &help));
            if argument.is_required_set() {
                required.push(Value::from(id));
            }
        }
        let mut input_schema = JsonObject::new();
        input_schema.insert("type".to_owned(), Value::from("object"));
        input_schema.insert("properties".to_owned(), Value::Object(properties));
        if !required.is_empty() {
            input_schema.insert("required".to_owned(), Value::Array(required));
        }
        input_schema.insert("additionalProperties".to_owned(), Value::Bool(false));

        let mut tool = Tool::new(
            path.join("_"),
            tool_description(command, mutates, &help),
            Arc::new(input_schema),
        );
        let title = format!("venmo {}", path.join(" "));
        tool.title = Some(title.clone());
        let annotations = ToolAnnotations::with_title(title).open_world(true);
        tool.annotations = Some(if mutates {
            annotations
                .read_only(false)
                .destructive(true)
                .idempotent(false)
        } else {
            annotations.read_only(true)
        });

        let arguments = exposed.into_iter().map(Argument::new).collect();
        Self {
            tool,
            path,
            arguments,
            performs_with_yes,
        }
    }

    /// The dotted command identifier that the CLI's JSON envelope reports for this tool.
    pub(super) fn command_name(&self) -> String {
        self.path.join(".")
    }

    /// Parses tool-call arguments through the CLI parser into the command the CLI would run.
    pub(super) fn command(&self, arguments: Option<&JsonObject>) -> Result<Command, ArgumentError> {
        let mut argv = Vec::with_capacity(self.path.len() + self.arguments.len() + 2);
        argv.push("venmo".to_owned());
        argv.extend(self.path.iter().cloned());
        let mut positionals = Vec::new();
        let mut dry_run = false;

        for (key, value) in arguments.into_iter().flatten() {
            let argument = self
                .arguments
                .iter()
                .find(|argument| argument.id == *key)
                .ok_or_else(|| ArgumentError::Unknown(key.clone()))?;
            match (&argument.kind, value) {
                (_, Value::Null) | (ArgumentKind::Flag { .. }, Value::Bool(false)) => {}
                (ArgumentKind::Flag { long }, Value::Bool(true)) => {
                    dry_run |= argument.id == DRY_RUN_ARGUMENT;
                    argv.push(format!("--{long}"));
                }
                (ArgumentKind::Flag { .. }, _) => {
                    return Err(ArgumentError::ExpectedBoolean(key.clone()));
                }
                // `=` keeps values that begin with `-` from being read as flags.
                (ArgumentKind::Option { long }, value) => {
                    argv.push(format!("--{long}={}", scalar(key, value)?));
                }
                (ArgumentKind::Positional { index }, value) => {
                    positionals.push((*index, scalar(key, value)?));
                }
            }
        }
        if self.performs_with_yes && !dry_run {
            argv.push(format!("--{YES_ARGUMENT}"));
        }

        // Clap reports positionals by position; naming a missing one keeps later values from
        // shifting into its slot and producing a misleading parse error.
        if let Some(missing) = self.arguments.iter().find(|argument| {
            argument.required
                && arguments
                    .and_then(|arguments| arguments.get(&argument.id))
                    .is_none_or(Value::is_null)
        }) {
            return Err(ArgumentError::Missing(missing.id.clone()));
        }

        if !positionals.is_empty() {
            positionals.sort_unstable_by_key(|(index, _)| *index);
            // `--` keeps positional values that begin with `-` literal, such as a note.
            argv.push("--".to_owned());
            argv.extend(positionals.into_iter().map(|(_, value)| value));
        }

        Cli::try_parse_from(argv)
            .map(|cli| cli.command)
            .map_err(ArgumentError::Invalid)
    }
}

impl Argument {
    fn new(argument: &clap::Arg) -> Self {
        let long = || argument.get_long().unwrap_or_default().to_owned();
        let kind = if argument.is_positional() {
            ArgumentKind::Positional {
                index: argument.get_index().unwrap_or_default(),
            }
        } else if is_flag(argument) {
            ArgumentKind::Flag { long: long() }
        } else {
            ArgumentKind::Option { long: long() }
        };
        Self {
            id: argument.get_id().as_str().to_owned(),
            required: argument.is_required_set(),
            kind,
        }
    }
}

fn is_exposed(argument: &clap::Arg) -> bool {
    let id = argument.get_id().as_str();
    !argument.is_hide_set()
        && id != YES_ARGUMENT
        && !EXCLUDED_ARGUMENTS.contains(&id)
        && !matches!(
            argument.get_action(),
            ArgAction::Help | ArgAction::HelpShort | ArgAction::HelpLong | ArgAction::Version
        )
}

fn is_flag(argument: &clap::Arg) -> bool {
    matches!(argument.get_action(), ArgAction::SetTrue)
}

fn property_schema(argument: &clap::Arg, help: &HelpRewriter) -> Value {
    let description = argument
        .get_long_help()
        .or_else(|| argument.get_help())
        .map(|text| help.rewrite(&text.to_string()))
        .unwrap_or_default();
    if is_flag(argument) {
        return json!({ "type": "boolean", "default": false, "description": description });
    }
    let mut schema = JsonObject::new();
    schema.insert("type".to_owned(), Value::from("string"));
    schema.insert("description".to_owned(), Value::from(description));
    let choices: Vec<Value> = argument
        .get_possible_values()
        .iter()
        .filter(|value| !value.is_hide_set())
        .map(|value| Value::from(value.get_name()))
        .collect();
    if !choices.is_empty() {
        schema.insert("enum".to_owned(), Value::Array(choices));
    }
    if let [default] = argument.get_default_values() {
        schema.insert(
            "default".to_owned(),
            Value::from(default.to_string_lossy().into_owned()),
        );
    }
    Value::Object(schema)
}

fn tool_description(command: &clap::Command, mutates: bool, help: &HelpRewriter) -> String {
    let mut description = command
        .get_about()
        .map(|text| help.rewrite(&text.to_string()))
        .unwrap_or_default();
    if let Some(details) = command.get_after_long_help() {
        let details = help.rewrite(&details.to_string());
        if !details.is_empty() {
            description.push_str("\n\n");
            description.push_str(&details);
        }
    }
    if mutates {
        description.push_str("\n\n");
        description.push_str(MUTATION_GUIDANCE);
    }
    description
}

/// Rewrites one command's CLI help for tool descriptions. CLI syntax becomes MCP names, so
/// `` `--source` `` reads `` `source` ``, a positional placeholder such as `REACTION` reads
/// `` `reaction` ``, and `` `activity list` `` or `` `venmo pay options` `` read as tool names.
/// Sentences containing `CLI_ONLY_PHRASES` are dropped.
struct HelpRewriter {
    /// Literal CLI spellings and their tool-call replacements.
    literals: Vec<(String, String)>,
    /// Positional placeholders, replaced only as whole words.
    placeholders: Vec<(String, String)>,
}

impl HelpRewriter {
    fn new(arguments: &[&clap::Arg], tool_paths: &[&[String]]) -> Self {
        let mut literals = Vec::new();
        let mut placeholders = Vec::new();
        for argument in arguments {
            let id = argument.get_id().as_str();
            if let Some(long) = argument.get_long() {
                literals.push((format!("`--{long}`"), format!("`{id}`")));
            }
            if argument.is_positional() {
                for name in argument.get_value_names().into_iter().flatten() {
                    placeholders.push((name.to_string(), format!("`{id}`")));
                }
            }
        }
        for path in tool_paths {
            let command = path.join(" ");
            let tool = format!("`{}`", path.join("_"));
            literals.push((format!("`venmo {command}`"), tool.clone()));
            literals.push((format!("`{command}`"), tool));
        }
        literals.push(("This subcommand".to_owned(), "This tool".to_owned()));
        Self {
            literals,
            placeholders,
        }
    }

    fn rewrite(&self, text: &str) -> String {
        let mut rewritten: String = text
            .split_inclusive(". ")
            .filter(|sentence| {
                let sentence = sentence.to_lowercase();
                !CLI_ONLY_PHRASES
                    .iter()
                    .any(|phrase| sentence.contains(phrase))
            })
            .collect();
        rewritten.truncate(rewritten.trim_end().len());
        for (from, to) in &self.literals {
            rewritten = rewritten.replace(from.as_str(), to);
        }
        for (from, to) in &self.placeholders {
            rewritten = replace_word(&rewritten, from, to);
        }
        rewritten
    }
}

fn replace_word(text: &str, word: &str, replacement: &str) -> String {
    let is_boundary = |character: Option<char>| {
        character.is_none_or(|character| !character.is_alphanumeric() && character != '_')
    };
    let mut replaced = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(word) {
        replaced.push_str(&rest[..start]);
        rest = &rest[start + word.len()..];
        let whole_word =
            is_boundary(replaced.chars().next_back()) && is_boundary(rest.chars().next());
        replaced.push_str(if whole_word { replacement } else { word });
    }
    replaced.push_str(rest);
    replaced
}

/// Accepts JSON numbers for numeric options such as `limit`; the CLI parser validates the text.
fn scalar(key: &str, value: &Value) -> Result<String, ArgumentError> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => Ok(number.to_string()),
        _ => Err(ArgumentError::ExpectedScalar(key.to_owned())),
    }
}

/// Keeps only the description from clap's terminal report, which prefixes `error: ` and follows
/// the description with usage, tips, and a pointer to `--help` in later paragraphs.
fn clap_message(error: &clap::Error) -> String {
    let rendered = error.to_string();
    let description = rendered.split("\n\n").next().unwrap_or_default().trim_end();
    description
        .strip_prefix("error: ")
        .unwrap_or(description)
        .to_owned()
}

#[cfg(test)]
mod tests;
