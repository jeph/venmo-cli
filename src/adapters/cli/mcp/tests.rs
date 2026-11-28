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
