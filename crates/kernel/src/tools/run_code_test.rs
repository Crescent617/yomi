//! run_code 工具的单元测试。真跑 python3 的用例按平台与可用性门禁：
//! Windows CI 不保证有 python，缺失时跳过（本仓库其它 python 相关测试
//! 只测文件物化，不测解释器执行，这里补一条端到端管线验证）。

use super::*;

#[test]
fn name_and_schema_contract() {
    let tool = RunCodeTool::new(ShellTool::new());
    assert_eq!(crate::tools::Tool::name(&tool), RUN_CODE_TOOL_NAME);
    let schema = crate::tools::Tool::schema(&tool);
    assert_eq!(schema["required"], serde_json::json!(["source"]));
    assert!(schema["properties"]["source"].is_object());
    assert!(schema["properties"]["timeout"].is_object());
    assert!(schema["properties"]["background"].is_object());
    // interpreter 参数已随拆分移除，不属于本工具的契约。
    assert!(schema["properties"].get("interpreter").is_none());
}

#[test]
fn desc_carries_orchestration_contract() {
    let tool = RunCodeTool::new(ShellTool::new());
    let desc = crate::tools::Tool::desc(&tool);
    // 编排判据：批量/多跳才用，一两个调用不值。
    assert!(desc.contains("tools.<name>(**kwargs)"), "desc: {desc}");
    assert!(desc.contains("tools.map"), "desc: {desc}");
    assert!(desc.contains("one or two quick calls"), "desc: {desc}");
    // 返回规则与 agent 黑名单。
    assert!(desc.contains("parsed JSON"), "desc: {desc}");
    assert!(desc.contains("agent tool is blocked"), "desc: {desc}");
    // 与 shell 同信任级、指针到完整手册。
    assert!(desc.contains("same as shell"), "desc: {desc}");
    assert!(desc.contains("yomi doc code-mode"), "desc: {desc}");
    assert!(
        desc.contains(crate::tools::ASYNC_LAUNCH_GUIDE),
        "desc: {desc}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn exec_runs_python_and_cleans_snippet() {
    // python3 缺失的环境（最小 CI 容器）直接跳过：本用例验证的是
    // 「snippet 落盘 → sdk 注入 → 执行 → snippet 删除」整条管线，
    // 解释器本身不是被测对象。
    let ok = std::process::Command::new("python3")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        eprintln!("python3 unavailable; skipping exec_runs_python_and_cleans_snippet");
        return;
    }
    let dir = tempfile::TempDir::new().unwrap();
    let shell = ShellTool::new().with_ctx(super::super::ShellToolCtx::new(
        None,
        std::sync::Arc::new(crate::agent::BgTaskTracker::default()),
        dir.path().to_path_buf(),
    ));
    let tool = RunCodeTool::new(shell);
    let ctx = ToolExecCtx::new("call_1", dir.path(), "sess_test");
    // 同步路径结束后 snippet 即删：对比执行前后 OS 临时目录里的
    // yomi_snippet_ 数量（并行测试进程可能各有自己的 snippet，
    // 只断言本用例没留增量）。
    let count = || {
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("yomi_snippet_"))
            .count()
    };
    let before = count();
    let out = crate::tools::Tool::exec(
        &tool,
        serde_json::json!({"source": "print('hello-yomi')"}),
        ctx,
    )
    .await
    .unwrap();
    assert!(out.success(), "{}", out.text_content());
    assert!(
        out.text_content().contains("hello-yomi"),
        "{}",
        out.text_content()
    );
    assert_eq!(count(), before, "snippet leaked by run_code");
}
