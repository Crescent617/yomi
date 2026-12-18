use super::*;

use tempfile::TempDir;

#[test]
fn test_grep_desc_directs_model_away_from_shell_grep() {
    assert!(GrepTool::new()
        .desc()
        .contains("do not use grep in shell commands"));
}

#[test]
fn test_grep_default_limits() {
    let cfg = crate::agent::AgentConfig::default();
    assert_eq!(cfg.grep_max_files, 50_000);
    assert_eq!(cfg.grep_max_bytes, 512 * 1024 * 1024);
}

#[tokio::test]
async fn test_grep_max_files_returns_partial_with_notice() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();
    for i in 0..20 {
        tokio::fs::write(
            base_path.join(format!("file_{i:02}.txt")),
            format!("needle in file {i}\n"),
        )
        .await
        .unwrap();
    }

    let tool = GrepTool::with_limits(5, 0);
    let args = serde_json::json!({
        "pattern": "needle",
        "output_mode": "filename"
    });
    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();

    assert!(result.success());
    let text = result.text_content();
    assert!(
        text.contains("file_"),
        "partial results should be present: {text}"
    );
    assert!(
        text.contains("results above are partial"),
        "notice missing: {text}"
    );
    assert!(text.trim_end().ends_with("for complete results."));

    // Exactly max_files (5) files searched before the notice.
    let listed = text
        .lines()
        .filter(|l| l.trim_end().ends_with(".txt"))
        .count();
    assert_eq!(
        listed, 5,
        "expected exactly 5 files searched, got {listed}: {text}"
    );
}

#[tokio::test]
async fn test_grep_max_bytes_returns_partial_with_notice() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();
    let content = format!("needle {}\n", "x".repeat(400));
    for i in 0..50 {
        tokio::fs::write(base_path.join(format!("file_{i:03}.txt")), &content)
            .await
            .unwrap();
    }

    let tool = GrepTool::with_limits(0, 4 * 1024);
    let args = serde_json::json!({
        "pattern": "needle",
        "output_mode": "filename"
    });
    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();

    assert!(result.success());
    let text = result.text_content();
    assert!(
        text.contains("results above are partial"),
        "notice missing: {text}"
    );
    // 10 files * 408 B = 4080 B <= 4096; the 11th would exceed 4096 and is not searched.
    let listed = text
        .lines()
        .filter(|l| l.trim_end().ends_with(".txt"))
        .count();
    assert_eq!(
        listed, 10,
        "expected exactly 10 files searched, got {listed}: {text}"
    );
}

#[tokio::test]
async fn test_grep_limits_not_triggered_under_threshold_and_glob_applies() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();
    for i in 0..20 {
        tokio::fs::write(base_path.join(format!("file_{i:02}.txt")), "needle\n")
            .await
            .unwrap();
        tokio::fs::write(base_path.join(format!("other_{i:02}.log")), "needle\n")
            .await
            .unwrap();
    }

    // file_0*.txt matches 10 files, exactly max_files=10, must NOT trigger.
    let tool = GrepTool::with_limits(10, 0);
    let args = serde_json::json!({
        "pattern": "needle",
        "output_mode": "filename",
        "glob": "file_0*.txt"
    });
    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(!result.text_content().contains("results above are partial"));

    // Zero disables limits entirely.
    let unlimited = GrepTool::with_limits(0, 0);
    let args = serde_json::json!({
        "pattern": "needle",
        "output_mode": "filename"
    });
    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = unlimited.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(!result.text_content().contains("results above are partial"));
}

#[tokio::test]
async fn test_grep_limits_exempt_explicit_single_file() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();
    let file_path = base_path.join("big.txt");
    tokio::fs::write(
        &file_path,
        format!("{}\nneedle-at-end\n", "x".repeat(10_000)),
    )
    .await
    .unwrap();

    let tool = GrepTool::with_limits(1, 10);
    let args = serde_json::json!({
        "pattern": "needle-at-end",
        "path": file_path.to_string_lossy(),
        "output_mode": "content"
    });
    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains("needle-at-end"));
    assert!(!result.text_content().contains("results above are partial"));
}

#[tokio::test]
async fn test_grep_tool_filename() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    tokio::fs::write(
        base_path.join("test1.rs"),
        "fn main() {\n    println!(\"hello\");\n}",
    )
    .await
    .unwrap();
    tokio::fs::write(
        base_path.join("test2.rs"),
        "fn foo() {\n    println!(\"world\");\n}",
    )
    .await
    .unwrap();
    tokio::fs::write(base_path.join("test.txt"), "just text")
        .await
        .unwrap();

    let tool = GrepTool::new();
    let args = serde_json::json!({
        "pattern": "println!",
        "output_mode": "filename"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains("test1.rs"));
    assert!(result.text_content().contains("test2.rs"));
    assert!(!result.text_content().contains("test.txt"));
}

#[tokio::test]
async fn test_grep_tool_content_mode() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    tokio::fs::write(
        base_path.join("test.rs"),
        "fn main() {\n    println!(\"hello\");\n}",
    )
    .await
    .unwrap();

    let tool = GrepTool::new();
    let args = serde_json::json!({
        "pattern": "println!",
        "output_mode": "content"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains("println"));
}

#[tokio::test]
async fn test_grep_tool_case_insensitive() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    tokio::fs::write(base_path.join("test.rs"), "fn MAIN() {}")
        .await
        .unwrap();

    let tool = GrepTool::new();
    let args = serde_json::json!({
        "pattern": "main",
        "output_mode": "content",
        "-i": true
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains("MAIN"));
}

#[tokio::test]
async fn test_grep_tool_glob_filter() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    tokio::fs::write(base_path.join("test.rs"), "fn main() {}")
        .await
        .unwrap();
    tokio::fs::write(base_path.join("test.js"), "function main() {}")
        .await
        .unwrap();

    let tool = GrepTool::new();
    let args = serde_json::json!({
        "pattern": "main",
        "glob": "*.rs"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains("test.rs"));
    assert!(!result.text_content().contains("test.js"));
}

#[tokio::test]
async fn test_grep_tool_no_matches() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    tokio::fs::write(base_path.join("test.rs"), "fn main() {}")
        .await
        .unwrap();

    let tool = GrepTool::new();
    let args = serde_json::json!({
        "pattern": "nonexistent",
        "output_mode": "filename"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains("No files found"));
}

#[tokio::test]
async fn test_grep_tool_context_lines() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    tokio::fs::write(
        base_path.join("test.rs"),
        "line 1\nline 2\nfn main() {\nline 4\nline 5\n}",
    )
    .await
    .unwrap();

    let tool = GrepTool::new();
    let args = serde_json::json!({
        "pattern": "fn main",
        "output_mode": "content",
        "-B": 2,
        "-A": 2
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    let content = result.text_content();
    println!("Content output:\n{content}");
    assert!(
        content.contains("line 1"),
        "Expected 'line 1' in:\n{content}"
    );
    assert!(
        content.contains("line 2"),
        "Expected 'line 2' in:\n{content}"
    );
    assert!(
        content.contains("fn main"),
        "Expected 'fn main' in:\n{content}"
    );
    assert!(
        content.contains("line 4"),
        "Expected 'line 4' in:\n{content}"
    );
    assert!(
        content.contains("line 5"),
        "Expected 'line 5' in:\n{content}"
    );
}

#[tokio::test]
async fn test_grep_tool_hidden_files() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    tokio::fs::write(base_path.join(".hidden.rs"), "fn secret() {}")
        .await
        .unwrap();
    tokio::fs::write(base_path.join("normal.rs"), "fn main() {}")
        .await
        .unwrap();

    let tool = GrepTool::new();

    // Always searches hidden files (claude-code behavior)
    let args = serde_json::json!({
        "pattern": "fn secret"
    });
    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains(".hidden.rs"));
}

#[tokio::test]
async fn test_grep_tool_cancelled() {
    let temp_dir = TempDir::new().unwrap();
    tokio::fs::write(temp_dir.path().join("a.rs"), "fn main() {}\n")
        .await
        .unwrap();
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let ctx = ToolExecCtx::new("test_tool_call", temp_dir.path(), "test-session")
        .with_cancel_token(Some(token));

    let err = GrepTool::new()
        .exec(serde_json::json!({"pattern": "fn"}), ctx)
        .await
        .expect_err("cancelled grep must error");
    assert!(err.is_cancelled(), "unexpected error: {err}");
}
