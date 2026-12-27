use super::*;

use std::io::Write;
use tempfile::TempDir;

#[tokio::test]
async fn test_glob_tool_basic() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    let mut file1 = std::fs::File::create(base_path.join("test1.rs")).unwrap();
    writeln!(file1, "content").unwrap();

    let mut file2 = std::fs::File::create(base_path.join("test2.rs")).unwrap();
    writeln!(file2, "content").unwrap();

    std::fs::File::create(base_path.join("test.txt")).unwrap();

    let tool = GlobTool::new();
    let args = serde_json::json!({
        "pattern": "*.rs"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains("test1.rs"));
    assert!(result.text_content().contains("test2.rs"));
    assert!(!result.text_content().contains("test.txt"));
}

#[tokio::test]
async fn test_glob_tool_recursive() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    let sub_dir = base_path.join("src");
    std::fs::create_dir(&sub_dir).unwrap();

    let mut file = std::fs::File::create(sub_dir.join("main.rs")).unwrap();
    writeln!(file, "content").unwrap();

    let tool = GlobTool::new();
    let args = serde_json::json!({
        "pattern": "**/*.rs"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    // 输出路径按平台分隔符呈现，归一化后断言。
    assert!(result
        .text_content()
        .replace('\\', "/")
        .contains("src/main.rs"));
}

#[tokio::test]
async fn test_glob_tool_respects_gitignore() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    // Initialize git repo
    std::process::Command::new("git")
        .args(["init"])
        .current_dir(base_path)
        .output()
        .expect("Failed to init git repo");

    let mut file1 = std::fs::File::create(base_path.join("tracked.rs")).unwrap();
    writeln!(file1, "content").unwrap();

    let target_dir = base_path.join("target");
    std::fs::create_dir(&target_dir).unwrap();
    let mut file2 = std::fs::File::create(target_dir.join("ignored.rs")).unwrap();
    writeln!(file2, "content").unwrap();

    let mut gitignore = std::fs::File::create(base_path.join(".gitignore")).unwrap();
    writeln!(gitignore, "target/").unwrap();

    let tool = GlobTool::new();
    let args = serde_json::json!({
        "pattern": "**/*.rs"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains("tracked.rs"));
    assert!(!result.text_content().contains("target/ignored.rs"));
}

#[tokio::test]
async fn test_glob_tool_no_matches() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    let tool = GlobTool::new();
    let args = serde_json::json!({
        "pattern": "*.nonexistent"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains("No files found"));
}

#[tokio::test]
async fn test_glob_tool_with_path() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    let sub_dir = base_path.join("src");
    std::fs::create_dir(&sub_dir).unwrap();

    let mut file = std::fs::File::create(sub_dir.join("main.rs")).unwrap();
    writeln!(file, "content").unwrap();

    let tool = GlobTool::new();
    let args = serde_json::json!({
        "pattern": "*.rs",
        "path": "src"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains("main.rs"));
}

#[tokio::test]
async fn test_glob_tool_nonexistent_dir() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    let tool = GlobTool::new();
    let args = serde_json::json!({
        "pattern": "*.rs",
        "path": "nonexistent"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.is_error);
    assert!(result.error_text().contains("does not exist"));
}

#[tokio::test]
async fn test_glob_tool_hidden_files() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    // Create hidden file
    let mut hidden = std::fs::File::create(base_path.join(".hidden.rs")).unwrap();
    writeln!(hidden, "content").unwrap();

    // Create normal file
    let mut normal = std::fs::File::create(base_path.join("normal.rs")).unwrap();
    writeln!(normal, "content").unwrap();

    let tool = GlobTool::new();

    // Without include_hidden flag (default true) - should include .hidden.rs
    let args = serde_json::json!({
        "pattern": "*.rs"
    });
    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(result.text_content().contains(".hidden.rs"));
    assert!(result.text_content().contains("normal.rs"));

    // With include_hidden: false - should not include .hidden.rs
    let args = serde_json::json!({
        "pattern": "*.rs",
        "include_hidden": false
    });
    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(!result.text_content().contains(".hidden.rs"));
    assert!(result.text_content().contains("normal.rs"));
}

#[tokio::test]
async fn test_glob_tool_brace_expansion() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    // Create files with different extensions
    let mut file1 = std::fs::File::create(base_path.join("test.rs")).unwrap();
    writeln!(file1, "content").unwrap();

    let mut file2 = std::fs::File::create(base_path.join("test.ts")).unwrap();
    writeln!(file2, "content").unwrap();

    let mut file3 = std::fs::File::create(base_path.join("test.js")).unwrap();
    writeln!(file3, "content").unwrap();

    std::fs::File::create(base_path.join("test.txt")).unwrap();

    let tool = GlobTool::new();
    // Use brace expansion to match multiple extensions
    let args = serde_json::json!({
        "pattern": "*.{rs,ts,js}"
    });

    let ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
    let result = tool.exec(args, ctx).await.unwrap();
    assert!(result.success());
    assert!(
        result.text_content().contains("test.rs"),
        "Should match .rs files"
    );
    assert!(
        result.text_content().contains("test.ts"),
        "Should match .ts files"
    );
    assert!(
        result.text_content().contains("test.js"),
        "Should match .js files"
    );
    assert!(
        !result.text_content().contains("test.txt"),
        "Should not match .txt files"
    );
}

#[tokio::test]
async fn test_glob_tool_cancelled() {
    let temp_dir = TempDir::new().unwrap();
    std::fs::File::create(temp_dir.path().join("a.rs")).unwrap();
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let ctx = ToolExecCtx::new("test_tool_call", temp_dir.path(), "test-session")
        .with_cancel_token(Some(token));

    let err = GlobTool::new()
        .exec(serde_json::json!({"pattern": "*.rs"}), ctx)
        .await
        .expect_err("cancelled glob must error");
    assert!(err.is_cancelled(), "unexpected error: {err}");
}

#[tokio::test]
async fn test_glob_script_path_returns_structured_json() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    for name in ["a.rs", "b.rs"] {
        let mut f = std::fs::File::create(base_path.join(name)).unwrap();
        writeln!(f, "content").unwrap();
    }

    let ctx = {
        let mut ctx = ToolExecCtx::new("test_tool_call", base_path, "test-session");
        ctx.for_script = true;
        ctx
    };
    let result = GlobTool::new()
        .exec(serde_json::json!({"pattern": "*.rs"}), ctx)
        .await
        .unwrap();
    assert!(result.success());
    let payload: Value = serde_json::from_str(&result.text_content()).unwrap();
    assert_eq!(payload["total"], 2);
    assert_eq!(payload["truncated"], false);
    // 脚本路径给绝对路径，且不带展示层的 "Found N files" 头
    let files = payload["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    for f in files {
        let p = std::path::Path::new(f.as_str().unwrap());
        assert!(p.is_absolute(), "script path must be absolute: {p:?}");
    }
    assert!(!result.text_content().contains("Found "));
}

#[tokio::test]
async fn test_glob_script_path_limit_and_truncated_flag() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    // 3 个匹配文件，limit=2 → truncated=true 且恰好返回 2 个
    for name in ["a.rs", "b.rs", "c.rs"] {
        std::fs::File::create(base_path.join(name)).unwrap();
    }

    let run = |extra: Value| {
        let base = base_path.to_path_buf();
        async move {
            let mut ctx = ToolExecCtx::new("test_tool_call", base, "test-session");
            ctx.for_script = true;
            let mut args = serde_json::json!({"pattern": "*.rs"});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            GlobTool::new().exec(args, ctx).await.unwrap()
        }
    };

    let result = run(serde_json::json!({"limit": 2})).await;
    let payload: Value = serde_json::from_str(&result.text_content()).unwrap();
    assert_eq!(payload["total"], 2);
    assert_eq!(payload["truncated"], true);

    // limit=0 = 不限：全部返回且不谎报截断
    let result = run(serde_json::json!({"limit": 0})).await;
    let payload: Value = serde_json::from_str(&result.text_content()).unwrap();
    assert_eq!(payload["total"], 3);
    assert_eq!(payload["truncated"], false);

    // limit 恰好等于匹配数：不得误报截断（+1 探针的用途）
    let result = run(serde_json::json!({"limit": 3})).await;
    let payload: Value = serde_json::from_str(&result.text_content()).unwrap();
    assert_eq!(payload["total"], 3);
    assert_eq!(payload["truncated"], false);
}

#[tokio::test]
async fn test_glob_display_limit_zero_is_unlimited() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    // 默认展示上限 100；造 105 个文件验证 limit=0 突破默认且 truncated 准确
    for i in 0..105 {
        std::fs::File::create(base_path.join(format!("f{i:03}.rs"))).unwrap();
    }

    let run = |extra: Value| {
        let base = base_path.to_path_buf();
        async move {
            let mut args = serde_json::json!({"pattern": "*.rs"});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            GlobTool::new()
                .exec(
                    args,
                    ToolExecCtx::new("test_tool_call", base, "test-session"),
                )
                .await
                .unwrap()
        }
    };

    // 默认：截到 100，截断注记出现
    let result = run(serde_json::json!({})).await;
    let text = result.text_content();
    assert!(text.contains("Results are truncated"), "{text}");

    // limit=0：全量 105 个，无截断注记
    let result = run(serde_json::json!({"limit": 0})).await;
    let text = result.text_content();
    assert!(!text.contains("truncated"), "{text}");
    assert!(text.contains("f104.rs"), "{text}");
}

#[tokio::test]
async fn test_glob_display_explicit_limit() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    for i in 0..3 {
        std::fs::File::create(base_path.join(format!("f{i}.rs"))).unwrap();
    }

    let run = |extra: Value| {
        let base = base_path.to_path_buf();
        async move {
            let mut args = serde_json::json!({"pattern": "*.rs"});
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            GlobTool::new()
                .exec(
                    args,
                    ToolExecCtx::new("test_tool_call", base, "test-session"),
                )
                .await
                .unwrap()
        }
    };

    // 展示路径显式 limit：生效且少于匹配数时带截断注记。
    // 排序是 mtime 降序、同刻按路径升序（见 glob.rs），三个文件同刻创建的
    // 情况下被截掉的是 f2；但 mtime 粒度内创建完成度不确定，断谁不稳定——
    // 只断「列出 2 个 + 有截断注记」，不对具体文件名下注。
    let result = run(serde_json::json!({"limit": 2})).await;
    let text = result.text_content();
    assert!(text.contains("Results are truncated"), "{text}");
    assert!(text.contains("Found 2 files"), "{text}");
    let listed = ["f0.rs", "f1.rs", "f2.rs"]
        .iter()
        .filter(|name| text.contains(**name))
        .count();
    assert_eq!(listed, 2, "{text}");

    // 展示路径 limit 恰好等于匹配数：不误报截断
    let result = run(serde_json::json!({"limit": 3})).await;
    let text = result.text_content();
    assert!(!text.contains("truncated"), "{text}");
    assert!(text.contains("f2.rs"), "{text}");
}
