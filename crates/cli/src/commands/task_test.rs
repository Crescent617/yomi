use super::*;
use kernel::storage::TaskLog;
use kernel::tasks::TaskSummary;

fn summary_with_last(last: TaskLog) -> TaskSummary {
    TaskSummary {
        task: kernel::storage::Task::new("t", ""),
        last: Some(last),
        last_turn: None,
        running: false,
        running_since: None,
    }
}

#[test]
fn last_cell_falls_back_to_reason_when_status_note_empty() {
    let bare = TaskLog::status(kernel::types::TaskId(1), LogAuthor::Agent, "review", "");
    assert_eq!(last_cell(&summary_with_last(bare)), "review");

    let with_note = TaskLog::status(
        kernel::types::TaskId(1),
        LogAuthor::Agent,
        "review",
        "交付说明",
    );
    assert_eq!(last_cell(&summary_with_last(with_note)), "交付说明");

    let comment = TaskLog::comment(kernel::types::TaskId(1), LogAuthor::Human, "  一句  评论 ");
    assert_eq!(last_cell(&summary_with_last(comment)), "一句 评论");
}

#[test]
fn log_line_appends_short_session_suffix_without_changing_inner_format() {
    let sid = kernel::types::SessionId::from("sess_01MA4RBF84QDVFTEJ11Y5MJ8S5");
    let mut status = TaskLog::status(
        kernel::types::TaskId(1),
        LogAuthor::Agent,
        "review",
        "已自测",
    );
    status.session_id = Some(sid.clone());
    let line = log_line(&status);
    assert!(line.contains("status → review  已自测"), "{line}");
    assert!(line.ends_with("  (…5MJ8S5)"), "{line}");

    let turn = TaskLog::turn_started(kernel::types::TaskId(1), sid);
    let tline = log_line(&turn);
    assert!(tline.contains("turn started"), "{tline}");
    assert!(tline.ends_with("  (…5MJ8S5)"), "{tline}");

    // assign 行只保留原有的目标会话展示，不追加重复后缀；无 session_id 的系统行不追加。
    let assign = TaskLog::assign(
        kernel::types::TaskId(1),
        LogAuthor::Human,
        kernel::types::SessionId::from("sess_01MA4RBF8B884659BNRAWQ1EXW"),
        "换到已有会话",
    );
    let aline = log_line(&assign);
    assert!(
        aline.contains("assigned → sess_01MA4RBF8B884659BNRAWQ1EXW"),
        "{aline}"
    );
    assert!(!aline.contains("(…"), "{aline}");

    let sys = TaskLog::status(kernel::types::TaskId(1), LogAuthor::System, "open", "");
    assert!(!log_line(&sys).contains("(…"), "{}", log_line(&sys));
}
