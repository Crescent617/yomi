use super::*;

use tempfile::TempDir;

#[tokio::test]
async fn test_write_tool_create_new() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    let tool = WriteTool::new();
    let args = serde_json::json!({
        "file_path": "test.txt",
        "content": "Hello, World!"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains("File created"));
    assert!(result.text_content().contains("test.txt"));

    // Verify file was created
    let content = tokio::fs::read_to_string(base_path.join("test.txt"))
        .await
        .unwrap();
    assert_eq!(content, "Hello, World!");
}

#[tokio::test]
async fn test_write_tool_create_in_subdir() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    let tool = WriteTool::new();
    let args = serde_json::json!({
        "file_path": "src/nested/test.rs",
        "content": "fn main() {}"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());

    // Verify file was created
    let content = tokio::fs::read_to_string(base_path.join("src/nested/test.rs"))
        .await
        .unwrap();
    assert_eq!(content, "fn main() {}");
}

#[tokio::test]
async fn test_write_existing_file_is_rejected() {
    // Create-only: a non-append write never replaces an existing file —
    // no read-first gate to reason about, the file's existence alone
    // rejects the call, and the content is untouched.
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    tokio::fs::write(base_path.join("existing.txt"), "original content")
        .await
        .unwrap();

    let tool = WriteTool::new();
    let args = serde_json::json!({
        "file_path": "existing.txt",
        "content": "new content"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.is_error);
    assert!(result.error_text().contains("already exists"));
    assert!(result.error_text().contains("edit"));

    let content = tokio::fs::read_to_string(base_path.join("existing.txt"))
        .await
        .unwrap();
    assert_eq!(content, "original content");
}

#[tokio::test]
async fn test_write_tool_absolute_path() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    let tool = WriteTool::new();
    let absolute_path = base_path.join("absolute.txt");
    let args = serde_json::json!({
        "file_path": absolute_path.to_str().unwrap(),
        "content": "absolute path content"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());

    let content = tokio::fs::read_to_string(absolute_path).await.unwrap();
    assert_eq!(content, "absolute path content");
}

#[tokio::test]
async fn test_write_append_to_existing_file_works() {
    // Append mode is the only way write touches an existing file.
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path().canonicalize().unwrap();

    tokio::fs::write(base_path.join("existing.txt"), "original")
        .await
        .unwrap();

    let tool = WriteTool::new();
    let args = serde_json::json!({
        "file_path": "existing.txt",
        "content": "+more",
        "mode": "append"
    });
    let ctx = ToolExecCtx::new("test_tool_call", &base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());

    // A subsequent create-mode write still refuses.
    let args = serde_json::json!({
        "file_path": "existing.txt",
        "content": "overwrite"
    });
    let ctx = ToolExecCtx::new("test_tool_call_2", &base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.is_error);

    let content = tokio::fs::read_to_string(base_path.join("existing.txt"))
        .await
        .unwrap();
    assert_eq!(content, "original+more");
}

#[tokio::test]
async fn test_write_append_creates_missing_file_and_reports_created() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    let tool = WriteTool::new();
    let args = serde_json::json!({
        "file_path": "new.txt",
        "content": "hello",
        "mode": "append"
    });
    let ctx = ToolExecCtx::new("tc", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    // 文件此前不存在：报 created 而不是 appended。
    assert!(result.text_content().contains("File created"));

    let content = tokio::fs::read_to_string(base_path.join("new.txt"))
        .await
        .unwrap();
    assert_eq!(content, "hello");
}

#[tokio::test]
async fn test_write_invalid_mode_is_rejected() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    let tool = WriteTool::new();
    let args = serde_json::json!({
        "file_path": "x.txt",
        "content": "x",
        "mode": "overwrite"
    });
    let ctx = ToolExecCtx::new("tc", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.is_error);
    assert!(result.text_content().contains("Invalid mode"));
    assert!(!base_path.join("x.txt").exists());
}

#[tokio::test]
async fn test_write_then_edit_no_need_read() {
    let temp_dir = TempDir::new().unwrap();
    // Use non-canonicalized path to match real-world usage
    let base_path = temp_dir.path().to_path_buf();

    let write_tool = WriteTool::new();

    // Write a new file
    let args = serde_json::json!({
        "file_path": "test.txt",
        "content": "Hello, World!"
    });
    let ctx = ToolExecCtx::new("test_tool_call", &base_path, "test-session");
    let result = write_tool.exec(args, ctx).await.unwrap();
    assert!(result.success());

    let edit_tool = crate::tools::edit::EditTool::new();

    // Edit without reading first: allowed (edit has no read-first gate).
    let args = serde_json::json!({
        "path": "test.txt",
        "old_str": "Hello",
        "new_str": "Goodbye"
    });
    let ctx = ToolExecCtx::new("test_tool_call_2", &base_path, "test-session");
    let result = edit_tool.exec(args, ctx).await.unwrap();

    assert!(
        result.success(),
        "Edit after write should succeed without read first, but got: {}",
        result.error_text()
    );

    let content = tokio::fs::read_to_string(base_path.join("test.txt"))
        .await
        .unwrap();
    assert_eq!(content, "Goodbye, World!");
}
