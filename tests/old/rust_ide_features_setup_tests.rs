use serde_json::json;

use super::*;

#[test]
fn parses_work_done_progress_variants() {
    let begin = parse_work_done_progress(json!({
        "kind": "begin",
        "title": "Fetching",
        "message": "crates.io",
        "percentage": 10
    }));
    assert_eq!(
        begin,
        Some(LspProgressKind::Begin {
            title: "Fetching".to_string(),
            message: Some("crates.io".to_string()),
            percentage: Some(10),
        })
    );

    let report = parse_work_done_progress(json!({
        "kind": "report",
        "percentage": 75
    }));
    assert_eq!(
        report,
        Some(LspProgressKind::Report {
            message: None,
            percentage: Some(75),
        })
    );

    let end = parse_work_done_progress(json!({
        "kind": "end",
        "message": "finished"
    }));
    assert_eq!(
        end,
        Some(LspProgressKind::End {
            message: Some("finished".to_string()),
        })
    );

    assert_eq!(parse_work_done_progress(json!({"kind": "other"})), None);
}
