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
