use super::*;

use crate::storage::NewSession;
use crate::types::SessionId;
use tempfile::TempDir;

#[tokio::test]
async fn test_storage_set_open() {
    let temp_dir = TempDir::new().unwrap();
    let storage = StorageSet::open(temp_dir.path()).await.unwrap();

    // Verify all stores are functional
    let session_id = SessionId::new();
    storage
        .session_store()
        .create(NewSession::new(session_id.clone()))
        .await
        .unwrap();
    storage
        .message_store()
        .append(&session_id.0, &[])
        .await
        .unwrap();
    storage
        .todo_store()
        .save(&session_id.0, "{}")
        .await
        .unwrap();

    // Verify data directory structure
    assert!(temp_dir.path().join("yomi.db").exists());
    assert!(temp_dir.path().join("sessions").exists());
    assert!(temp_dir.path().join("sessions/todos").exists());
}

#[tokio::test]
async fn test_open_read_only_session_store_no_side_effects() {
    // missing db: errors without creating yomi.db or directories
    let empty_dir = TempDir::new().unwrap();
    let before_entries: Vec<_> = std::fs::read_dir(empty_dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(open_read_only_session_store(empty_dir.path())
        .await
        .is_err());
    assert!(!empty_dir.path().join("yomi.db").exists());
    let after_entries: Vec<_> = std::fs::read_dir(empty_dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(before_entries, after_entries);

    // existing db: query works and yomi.db mtime stays unchanged
    let temp_dir = TempDir::new().unwrap();
    let storage = StorageSet::open(temp_dir.path()).await.unwrap();
    let sid = SessionId::new();
    storage
        .session_store()
        .create(NewSession {
            working_dir: Some("/ro/dir".into()),
            ..NewSession::new(sid.clone())
        })
        .await
        .unwrap();
    // drop storage handles? pool still alive in storage; close storage pool to flush WAL
    storage.pool().close().await;
    drop(storage);

    let db_path = temp_dir.path().join("yomi.db");
    let mtime_before = std::fs::metadata(&db_path).unwrap().modified().unwrap();
    let ro = open_read_only_session_store(temp_dir.path()).await.unwrap();
    let rows = ro
        .query(&crate::storage::SessionQuery {
            working_dir: Some(vec!["/ro/dir".into()]),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, sid);
    assert!(ro.get(&sid).await.unwrap().is_some());
    // attempt to write through returned store must fail on read-only connection
    assert!(ro.update_title(&sid, "nope").await.is_err());
    let mtime_after = std::fs::metadata(&db_path).unwrap().modified().unwrap();
    assert_eq!(mtime_before, mtime_after);
}

#[tokio::test]
async fn test_read_only_store_reads_uncheckpointed_wal_with_live_writer() {
    let temp_dir = TempDir::new().unwrap();
    let storage = StorageSet::open(temp_dir.path()).await.unwrap();
    let sid = SessionId::new();
    storage
        .session_store()
        .create(NewSession::new(sid.clone()))
        .await
        .unwrap();
    storage
        .session_store()
        .update_title(&sid, "live wal row")
        .await
        .unwrap();

    let db_path = temp_dir.path().join("yomi.db");
    let mtime_before = std::fs::metadata(&db_path).unwrap().modified().unwrap();
    let content_before = std::fs::read(&db_path).unwrap();

    // Keep writer pool OPEN (live WAL frames, not checkpointed on close).
    let ro = open_read_only_session_store(temp_dir.path()).await.unwrap();
    let info = ro
        .get(&sid)
        .await
        .unwrap()
        .expect("RO store must see live WAL row");
    assert_eq!(info.title.as_deref(), Some("live wal row"));

    assert_eq!(
        std::fs::metadata(&db_path).unwrap().modified().unwrap(),
        mtime_before,
        "yomi.db mtime unchanged"
    );
    assert_eq!(
        std::fs::read(&db_path).unwrap(),
        content_before,
        "yomi.db main file bytes unchanged"
    );
    assert!(
        ro.update_title(&sid, "nope").await.is_err(),
        "writes still rejected"
    );
}
