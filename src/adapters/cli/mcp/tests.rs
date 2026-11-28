use serde_json::json;

use super::*;

#[test]
fn tool_results_carry_the_cli_envelope_and_failure_flag() {
    let success = json!({ "command": "balance", "ok": true, "data": { "balance": {} } });
    let result = tool_result(ToolRun {
        succeeded: true,
        envelope: format!("{success}\n").into_bytes(),
    });
    assert_eq!(result.is_error, Some(false));
    assert_eq!(result.structured_content, Some(success));

    let failure = json!({
        "command": "pay.user",
        "ok": false,
        "error": { "code": "write_outcome_unknown", "outcome": "unknown" },
    });
    let result = tool_result(ToolRun {
        succeeded: false,
        envelope: format!("{failure}\n").into_bytes(),
    });
    assert_eq!(result.is_error, Some(true));
    assert_eq!(result.structured_content, Some(failure));
}

#[test]
fn an_unreadable_envelope_is_a_failure_that_warns_against_retrying() {
    let result = tool_result(ToolRun {
        succeeded: true,
        envelope: Vec::new(),
    });
    assert_eq!(result.is_error, Some(true));
    assert_eq!(result.structured_content, None);
    assert_eq!(
        serde_json::to_value(&result.content).ok(),
        Some(json!([{ "type": "text", "text": UNREADABLE_RESULT }]))
    );
}

#[test]
fn refused_tool_arguments_report_the_cli_usage_envelope() -> Result<(), Box<dyn std::error::Error>>
{
    let catalog = Catalog::from_cli();
    let entry = catalog
        .find("activity_comments_list")
        .ok_or("missing activity_comments_list tool")?;
    let arguments = json!({ "activity_id": "story-1", "limit": 51 });
    let error = entry
        .command(arguments.as_object())
        .err()
        .ok_or("expected limit 51 to be refused")?;

    let result = tool_result(argument_failure(entry, &error));

    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        result.structured_content,
        Some(json!({
            "command": "activity.comments.list",
            "ok": false,
            "error": {
                "code": "usage_error",
                "category": "usage",
                "message": "invalid value '51' for '--limit <N>': limit must not exceed 50",
                "exit_code": 2,
                "outcome": "not_performed",
            },
            "context": null,
            "partial_result": null,
        }))
    );
    Ok(())
}
