use super::{ProjectStore, SqliteProjectStore};
use crate::storage::migrations::run_migrations;
use crate::types::ProjectId;

async fn create_test_store() -> (SqliteProjectStore, sqlx::sqlite::SqlitePool) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    (SqliteProjectStore::new(pool.clone()), pool)
}

#[tokio::test]
async fn create_and_update_roundtrip_instruction() {
    let (store, _) = create_test_store().await;
    let id = ProjectId::new();

    store
        .create(&id, "demo", "/tmp/demo", "初始指令")
        .await
        .unwrap();
    let project = store.get(&id).await.unwrap().unwrap();
    assert_eq!(project.instruction, "初始指令");

    let by_dir = store.get_by_dir("/tmp/demo").await.unwrap().unwrap();
    assert_eq!(by_dir.instruction, "初始指令");

    store
        .update(&id, "renamed", "关联路径：/tmp/shared")
        .await
        .unwrap();
    let updated = store.get(&id).await.unwrap().unwrap();
    assert_eq!(updated.name, "renamed");
    assert_eq!(updated.instruction, "关联路径：/tmp/shared");
    assert!(store.list().await.unwrap()[0]
        .instruction
        .contains("关联路径"));

    store.update(&id, "renamed", "").await.unwrap();
    assert_eq!(store.get(&id).await.unwrap().unwrap().instruction, "");
}

#[tokio::test]
async fn instruction_defaults_to_empty_for_legacy_insert() {
    let (store, pool) = create_test_store().await;
    let id = ProjectId::new();
    sqlx::query("INSERT INTO projects (id, name, dir) VALUES (?, ?, ?)")
        .bind(&*id.0)
        .bind("legacy")
        .bind("/tmp/legacy")
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(store.get(&id).await.unwrap().unwrap().instruction, "");
}
