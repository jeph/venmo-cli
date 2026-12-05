use clap::Parser;
use serde_json::{Value, json};

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn parse_tool(name: &str, arguments: Value) -> Result<Result<Command, ArgumentError>, String> {
    let catalog = Catalog::from_cli();
    let entry = catalog
        .find(name)
        .ok_or_else(|| format!("missing tool `{name}`"))?;
    let Value::Object(arguments) = arguments else {
        return Err("tool arguments must be a JSON object".to_owned());
    };
    Ok(entry.command(Some(&arguments)))
}

fn parse_cli(arguments: &[&str]) -> Result<Command, clap::Error> {
    Cli::try_parse_from(std::iter::once("venmo").chain(arguments.iter().copied()))
        .map(|cli| cli.command)
}

#[test]
fn tool_catalog_matches_snapshot() -> TestResult {
    let tools = Catalog::from_cli().tools();
    insta::assert_snapshot!("mcp_tools", serde_json::to_string_pretty(&tools)?);
    Ok(())
}

#[test]
fn authentication_changes_and_the_server_itself_are_not_tools() {
    let catalog = Catalog::from_cli();
    for name in ["auth_login", "auth_logout", "mcp", "help"] {
        assert!(catalog.find(name).is_none(), "{name} must not be a tool");
    }
    assert!(catalog.find("auth_status").is_some());
}

#[test]
fn tool_arguments_parse_to_the_same_command_as_the_cli() -> TestResult {
    let cases: [(&str, Value, &[&str]); 8] = [
        (
            "pay_user",
            json!({ "recipient": "@alice", "amount": "12.50", "note": "Dinner" }),
            &["pay", "user", "@alice", "12.50", "Dinner", "--yes"],
        ),
        (
            "pay_user",
            json!({
                "recipient": "alice",
                "amount": 12.5,
                "note": "-5 for the cab",
                "source": "balance-1",
                "protect": true,
                "visibility": "friends",
                "dry_run": true,
            }),
            &[
                "pay",
                "user",
                "--source",
                "balance-1",
                "--protect",
                "--visibility",
                "friends",
                "--dry-run",
                "--",
                "alice",
                "12.5",
                "-5 for the cab",
            ],
        ),
        (
            "requests_list",
            json!({ "direction": "incoming", "limit": 25, "before": null }),
            &[
                "requests",
                "list",
                "--direction",
                "incoming",
                "--limit",
                "25",
            ],
        ),
        (
            "transfer_out",
            json!({ "amount": "all", "dry_run": false }),
            &["transfer", "out", "all", "--yes"],
        ),
        (
            "activity_reactions_add",
            json!({ "activity_id": "story-1", "reaction": "❤️", "dry_run": true }),
            &["activity", "reactions", "add", "story-1", "❤️", "--dry-run"],
        ),
        (
            "friends_remove",
            json!({ "username": "bob", "dry_run": null }),
            &["friends", "remove", "bob", "--yes"],
        ),
        (
            "activity_list",
            json!({ "user": "@bob", "before_id": "-token" }),
            &["activity", "list", "--user", "@bob", "--before-id=-token"],
        ),
        ("balance", json!({}), &["balance"]),
    ];
    for (tool, arguments, cli) in cases {
        assert_eq!(parse_tool(tool, arguments)??, parse_cli(cli)?, "{tool}");
    }
    let balance = Catalog::from_cli();
    let balance = balance.find("balance").ok_or("missing balance tool")?;
    assert_eq!(balance.command(None)?, Command::Balance);
    Ok(())
}

#[test]
fn write_tools_do_not_expose_yes() {
    for tool in Catalog::from_cli().tools() {
        let properties = tool.input_schema.get("properties");
        assert!(
            properties
                .and_then(|properties| properties.get("yes"))
                .is_none(),
            "{}",
            tool.name
        );
    }
}

#[test]
fn cli_value_parsers_reject_invalid_tool_values() -> TestResult {
    let cases = [
        (
            "pay_user",
            json!({ "recipient": "alice", "amount": "1.005", "note": "x" }),
        ),
        (
            "pay_user",
            json!({ "recipient": "alice", "amount": "1", "note": "x", "visibility": "secret" }),
        ),
        ("users_search", json!({ "query": "alice", "limit": 0 })),
        ("transfer_out", json!({ "amount": "ALL" })),
    ];
    for (tool, arguments) in cases {
        assert!(
            matches!(parse_tool(tool, arguments)?, Err(ArgumentError::Invalid(_))),
            "{tool} must reject invalid values"
        );
    }
    Ok(())
}

#[test]
fn malformed_tool_arguments_name_the_offending_argument() -> TestResult {
    let cases = [
        (
            json!({ "recipient": "a", "amount": "1", "note": "x", "force": true }),
            "unknown argument `force`",
        ),
        (
            json!({ "recipient": "a", "note": "x" }),
            "missing required argument `amount`",
        ),
        (
            json!({ "recipient": "a", "amount": null, "note": "x" }),
            "missing required argument `amount`",
        ),
        (
            json!({ "recipient": "a", "amount": "1", "note": "x", "yes": true }),
            "unknown argument `yes`",
        ),
        (
            json!({ "recipient": "a", "amount": "1", "note": "x", "dry_run": "true" }),
            "argument `dry_run` must be a boolean",
        ),
        (
            json!({ "recipient": "a", "amount": ["1"], "note": "x" }),
            "argument `amount` must be a string or a number",
        ),
    ];
    for (arguments, message) in cases {
        let error = parse_tool("pay_user", arguments)?
            .err()
            .ok_or("expected an argument error")?;
        assert_eq!(error.to_string(), message);
    }
    let catalog = Catalog::from_cli();
    let users_info = catalog
        .find("users_info")
        .ok_or("missing users_info tool")?;
    let missing = users_info.command(None).err().ok_or("expected an error")?;
    assert_eq!(missing.to_string(), "missing required argument `username`");
    Ok(())
}

#[test]
fn tool_descriptions_use_tool_names_instead_of_cli_syntax() -> TestResult {
    let tools = Catalog::from_cli().tools();
    let cli_commands: Vec<String> = tools
        .iter()
        .filter_map(|tool| {
            tool.title
                .as_deref()?
                .strip_prefix("venmo ")
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(cli_commands.len(), tools.len());
    for tool in &tools {
        let mut texts = vec![tool.description.as_deref().unwrap_or_default().to_owned()];
        if let Some(Value::Object(properties)) = tool.input_schema.get("properties") {
            texts.extend(
                properties
                    .values()
                    .filter_map(|property| property["description"].as_str().map(str::to_owned)),
            );
        }
        for text in texts {
            let lowercase = text.to_lowercase();
            for cli_only in [
                "--",
                "exit code",
                "terminal",
                "stdin",
                "confirmation defaults",
                "subcommand",
            ] {
                assert!(!lowercase.contains(cli_only), "{}: {text}", tool.name);
            }
            for command in &cli_commands {
                assert!(
                    !text.contains(&format!("`{command}`")),
                    "{}: {text}",
                    tool.name
                );
            }
            let placeholder = text
                .split(|character: char| !character.is_alphanumeric() && character != '_')
                .find(|word| {
                    word.len() >= 4 && word.chars().all(|c| c.is_ascii_uppercase() || c == '_')
                });
            assert_eq!(placeholder, None, "{}: {text}", tool.name);
        }
    }
    Ok(())
}
