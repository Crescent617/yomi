use super::{SetCwdTool, SET_CWD_TOOL_NAME};
use crate::cwd::SessionCwds;
use crate::tools::Tool;
use std::path::Path;
use std::sync::Arc;

fn ctx<'a>(session: &'a str, anchor: &'a std::path::Path) -> crate::tools::ToolExecCtx<'a> {
    crate::tools::ToolExecCtx::new("call_1", anchor.to_path_buf(), session)
}

/// 独立内存库：SSOT 在 DB，测试必须真库（`Default`/无 store 只用于
/// 走不到写入的用例）。
async fn store() -> Arc<dyn crate::storage::SessionStore> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::storage::migrations::run_migrations(&pool)
        .await
        .unwrap();
    Arc::new(crate::storage::SqliteSessionStore::new(pool))
}

fn tool(store: Option<Arc<dyn crate::storage::SessionStore>>) -> SetCwdTool {
    SetCwdTool::new(SessionCwds::new(store))
}

#[test]
fn schema_is_minimal() {
    let schema = tool(None).schema();
    let props = schema["properties"].as_object().unwrap();
    assert_eq!(props.len(), 1, "schema must have exactly one parameter");
    assert!(props.contains_key("path"));
    assert_eq!(
        schema["required"],
        serde_json::json!(["path"]),
        "path is required"
    );
}

#[test]
fn name_and_safe_level() {
    let t = tool(None);
    assert_eq!(t.name(), SET_CWD_TOOL_NAME);
    assert_eq!(t.level(), Some(crate::permission::Level::Safe));
}

#[tokio::test]
async fn absolute_path_switches_dir() {
    let dir = tempfile::tempdir().unwrap();
    let store = store().await;
    store
        .create(crate::storage::NewSession::new(
            crate::types::SessionId::from("sess_a".to_string()),
        ))
        .await
        .unwrap();
    let t = tool(Some(store));
    let out = Tool::exec(
        &t,
        serde_json::json!({"path": dir.path().to_string_lossy()}),
        ctx("sess_a", Path::new("/tmp")),
    )
    .await
    .unwrap();
    assert!(
        out.text_content().contains("Working directory set"),
        "{}",
        out.text_content()
    );
    // 同一会话再查：现查设置袋，存的是物理路径。
    assert_eq!(
        t.cwds.current("sess_a", Path::new("/tmp")).await,
        dir.path().canonicalize().unwrap()
    );
}

#[tokio::test]
async fn relative_path_resolves_against_current_working_dir() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let t = {
        let store = store().await;
        store
            .create(crate::storage::NewSession::new(
                crate::types::SessionId::from("sess_rel".to_string()),
            ))
            .await
            .unwrap();
        tool(Some(store))
    };
    let base = dir.path();
    Tool::exec(
        &t,
        serde_json::json!({"path": base.to_string_lossy()}),
        ctx("sess_rel", Path::new("/tmp")),
    )
    .await
    .unwrap();
    // 链式相对切换：执行器每批注入当前 cwd（此处用 anchor 模拟），
    // sub → ..（存储收敛为物理路径，无 .. 残留）。
    Tool::exec(
        &t,
        serde_json::json!({"path": "sub"}),
        ctx("sess_rel", base),
    )
    .await
    .unwrap();
    assert_eq!(
        t.cwds.current("sess_rel", Path::new("/tmp")).await,
        sub.canonicalize().unwrap()
    );
    Tool::exec(&t, serde_json::json!({"path": ".."}), ctx("sess_rel", &sub))
        .await
        .unwrap();
    assert_eq!(
        t.cwds.current("sess_rel", Path::new("/tmp")).await,
        base.canonicalize().unwrap()
    );
}

#[tokio::test]
async fn missing_dir_and_empty_path_are_tool_errors() {
    let t = tool(None);
    let missing = Tool::exec(
        &t,
        serde_json::json!({"path": "/definitely/not/here"}),
        ctx("sess_e", Path::new("/tmp")),
    )
    .await
    .unwrap();
    assert!(
        missing.text_content().contains("Not a directory"),
        "{}",
        missing.text_content()
    );
    let empty = Tool::exec(
        &t,
        serde_json::json!({"path": "  "}),
        ctx("sess_e", Path::new("/tmp")),
    )
    .await
    .unwrap();
    assert!(
        empty.text_content().contains("non-empty"),
        "{}",
        empty.text_content()
    );
}

/// 无会话存储的环境：写入如实报错（而不是假装成功）。
#[tokio::test]
async fn store_without_session_store_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let t = tool(None);
    let err = Tool::exec(
        &t,
        serde_json::json!({"path": dir.path().to_string_lossy()}),
        ctx("sess_nostore", Path::new("/tmp")),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("requires a session store"),
        "{err}"
    );
}

#[tokio::test]
async fn sessions_are_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let store = store().await;
    store
        .create(crate::storage::NewSession::new(
            crate::types::SessionId::from("sess_1".to_string()),
        ))
        .await
        .unwrap();
    let t = tool(Some(store));
    Tool::exec(
        &t,
        serde_json::json!({"path": dir.path().to_string_lossy()}),
        ctx("sess_1", Path::new("/tmp")),
    )
    .await
    .unwrap();
    // sess_2 不受 sess_1 影响，回落自己的 seed。
    assert_eq!(
        t.cwds.current("sess_2", Path::new("/tmp")).await,
        Path::new("/tmp")
    );
}

/// 写读往返：写入设置袋后，换一个全新的读实例（同一 DB——SSOT，
/// 任何时刻读到的都是库内值）能读到。
#[tokio::test]
async fn cwd_roundtrips_through_settings_bag() {
    let store: Arc<dyn crate::storage::SessionStore> = store().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let sid = crate::types::SessionId::new();
    store
        .create(crate::storage::NewSession::new(sid.clone()))
        .await
        .unwrap();

    let writer = tool(Some(Arc::clone(&store)));
    Tool::exec(
        &writer,
        serde_json::json!({"path": dir.path().join("sub").to_string_lossy()}),
        ctx(sid.as_str(), Path::new("/tmp")),
    )
    .await
    .unwrap();

    // 全新读实例：无内存态可共享，纯查库。
    let reader = SessionCwds::new(Some(Arc::clone(&store)));
    let restored = reader.current(sid.as_str(), Path::new("/tmp")).await;
    assert_eq!(restored, dir.path().join("sub").canonicalize().unwrap());
}
