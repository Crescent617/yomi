use super::*;

use crate::storage::migrations::run_migrations;
use crate::storage::session::{SessionListScope, SessionOrigin, SessionStore};

async fn create_test_store() -> SqliteSessionStore {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    run_migrations(&pool).await.unwrap();
    SqliteSessionStore::new(pool)
}

#[tokio::test]
async fn test_create_and_get() {
    let store = create_test_store().await;

    let id = SessionId::new();
    store.create(NewSession::new(id.clone())).await.unwrap();
    let info = store.get(&id).await.unwrap().unwrap();

    assert_eq!(info.id.0, id.0);
    assert_eq!(info.message_count, 0);
}

#[tokio::test]
async fn test_create_with_working_dir() {
    let store = create_test_store().await;

    let id = SessionId::new();
    store
        .create(NewSession {
            working_dir: Some("/test/dir".into()),
            ..NewSession::new(id.clone())
        })
        .await
        .unwrap();
    let info = store.get(&id).await.unwrap().unwrap();

    assert_eq!(info.working_dir, Some("/test/dir".to_string()));
}

#[tokio::test]
async fn test_fork_copies_settings_bag() {
    let store = create_test_store().await;

    let parent = SessionId::new();
    store
        .create(NewSession {
            settings: Some(super::super::SessionOverrides {
                context_window: Some(400_000),
                ..Default::default()
            }),
            ..NewSession::new(parent.clone())
        })
        .await
        .unwrap();
    let child = store.fork(&parent).await.unwrap();

    let child_info = store.get(&child).await.unwrap().unwrap();
    assert_eq!(
        child_info.settings.and_then(|s| s.context_window),
        Some(400_000),
        "fork 复制 settings 袋"
    );
}

#[tokio::test]
async fn test_settings_bag_atomic_per_key_and_null_normalization() {
    let store = create_test_store().await;
    let id = SessionId::new();
    store.create(NewSession::new(id.clone())).await.unwrap();
    assert_eq!(
        store.get(&id).await.unwrap().unwrap().settings,
        None,
        "fresh session: no overrides"
    );

    // 按键原子写：第二个 key 不踩第一个。
    store
        .set_setting(&id, "context_window", serde_json::json!(400_000))
        .await
        .unwrap();
    store
        .set_setting(&id, "future_knob", serde_json::json!("x"))
        .await
        .unwrap();
    let info = store.get(&id).await.unwrap().unwrap();
    assert_eq!(info.settings.and_then(|s| s.context_window), Some(400_000));
    let raw: Option<String> = sqlx::query_scalar("SELECT settings FROM sessions WHERE id = ?")
        .bind(&*id.0)
        .fetch_one(&store.pool)
        .await
        .unwrap();
    let raw = raw.expect("bag present");
    assert!(raw.contains("future_knob"), "coexisting key intact: {raw}");

    // 删掉一个：另一个还在（不经读-改-写，未知 key 不被吃掉）。
    store.remove_setting(&id, "context_window").await.unwrap();
    let raw: Option<String> = sqlx::query_scalar("SELECT settings FROM sessions WHERE id = ?")
        .bind(&*id.0)
        .fetch_one(&store.pool)
        .await
        .unwrap();
    assert!(raw.unwrap().contains("future_knob"));
    assert_eq!(store.get(&id).await.unwrap().unwrap().settings, None);

    // 删空归一 NULL。
    store.remove_setting(&id, "future_knob").await.unwrap();
    let raw: Option<String> = sqlx::query_scalar("SELECT settings FROM sessions WHERE id = ?")
        .bind(&*id.0)
        .fetch_one(&store.pool)
        .await
        .unwrap();
    assert_eq!(raw, None, "empty bag normalizes to NULL");
}

#[tokio::test]
async fn test_settings_malformed_json_tolerated() {
    let store = create_test_store().await;
    let id = SessionId::new();
    store.create(NewSession::new(id.clone())).await.unwrap();
    sqlx::query("UPDATE sessions SET settings = '{oops' WHERE id = ?")
        .bind(&*id.0)
        .execute(&store.pool)
        .await
        .unwrap();
    let info = store.get(&id).await.unwrap().unwrap();
    assert_eq!(info.settings, None, "malformed JSON reads as no overrides");
}

#[tokio::test]
async fn test_fork() {
    let store = create_test_store().await;

    let parent = SessionId::new();
    store
        .create(NewSession {
            working_dir: Some("/parent/dir".into()),
            ..NewSession::new(parent.clone())
        })
        .await
        .unwrap();
    let child = store.fork(&parent).await.unwrap();

    let child_info = store.get(&child).await.unwrap().unwrap();
    assert_eq!(child_info.parent_id, None);
    assert_eq!(child_info.working_dir, Some("/parent/dir".to_string()));
}

#[tokio::test]
async fn test_create_with_parent_id() {
    let store = create_test_store().await;
    let parent = SessionId::new();
    let child = SessionId::new();
    store.create(NewSession::new(parent.clone())).await.unwrap();
    store
        .create(NewSession {
            parent_id: Some(parent.clone()),
            ..NewSession::new(child.clone())
        })
        .await
        .unwrap();

    let info = store.get(&child).await.unwrap().unwrap();
    assert_eq!(info.parent_id.unwrap().0, parent.0);
}

#[tokio::test]
async fn test_list_ordering() {
    let store = create_test_store().await;

    let id1 = SessionId::new();
    store.create(NewSession::new(id1.clone())).await.unwrap();
    let id2 = SessionId::new();
    store.create(NewSession::new(id2.clone())).await.unwrap();

    // Update id1 to make it more recent
    store.update_message_count(&id1, 1).await.unwrap();

    let (list, _) = store
        .list(None, SessionListScope::All, None, None, 100)
        .await
        .unwrap();
    assert_eq!(list[0].id.0, id1.0);
    assert_eq!(list[1].id.0, id2.0);
}

#[tokio::test]
async fn test_list_filter_by_origin() {
    let store = create_test_store().await;

    let user = SessionId::new();
    store.create(NewSession::new(user.clone())).await.unwrap();
    let cron = SessionId::new();
    store
        .create(NewSession {
            origin: SessionOrigin::Cron,
            ..NewSession::new(cron.clone())
        })
        .await
        .unwrap();

    // 不过滤：两条都在
    let (all, _) = store
        .list(None, SessionListScope::All, None, None, 100)
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(
        store.get(&cron).await.unwrap().unwrap().origin,
        SessionOrigin::Cron
    );

    // 只看人聊出来的
    let (conversations, _) = store
        .list(
            None,
            SessionListScope::All,
            Some(&[SessionOrigin::User, SessionOrigin::Channel]),
            None,
            100,
        )
        .await
        .unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].id.0, user.0);

    // 只看自动任务
    let (automation, _) = store
        .list(
            None,
            SessionListScope::All,
            Some(&[SessionOrigin::Cron, SessionOrigin::Ext]),
            None,
            100,
        )
        .await
        .unwrap();
    assert_eq!(automation.len(), 1);
    assert_eq!(automation[0].id.0, cron.0);

    // 空集合 = 什么都不要（不退化成「不过滤」）
    let (none, _) = store
        .list(None, SessionListScope::All, Some(&[]), None, 100)
        .await
        .unwrap();
    assert!(none.is_empty());
}

#[tokio::test]
async fn test_list_filter_by_project_id() {
    let store = create_test_store().await;

    let pid = crate::types::ProjectId::new();
    let id1 = SessionId::new();
    store
        .create(NewSession {
            project_id: Some(pid.clone()),
            working_dir: Some("/foo/bar".into()),
            ..NewSession::new(id1.clone())
        })
        .await
        .unwrap();
    let id2 = SessionId::new();
    store
        .create(NewSession {
            working_dir: Some("/baz/qux".into()),
            ..NewSession::new(id2.clone())
        })
        .await
        .unwrap();
    let id3 = SessionId::new();
    store
        .create(NewSession {
            project_id: Some(pid.clone()),
            working_dir: Some("/foo/bar".into()),
            ..NewSession::new(id3.clone())
        })
        .await
        .unwrap();

    let (list, _) = store
        .list(Some(&pid), SessionListScope::All, None, None, 100)
        .await
        .unwrap();
    assert_eq!(list.len(), 2);
    let ids: Vec<_> = list.iter().map(|s| &s.id.0).collect();
    assert!(ids.contains(&&id1.0));
    assert!(ids.contains(&&id3.0));
}

#[tokio::test]
async fn test_list_assigned_scope_filters_before_pagination() {
    let store = create_test_store().await;
    let pid = crate::types::ProjectId::new();
    let assigned = SessionId::new();
    store
        .create(NewSession {
            project_id: Some(pid.clone()),
            working_dir: Some("/project".into()),
            ..NewSession::new(assigned.clone())
        })
        .await
        .unwrap();
    let unassigned = SessionId::new();
    store
        .create(NewSession {
            working_dir: Some("/other".into()),
            ..NewSession::new(unassigned.clone())
        })
        .await
        .unwrap();

    sqlx::query("UPDATE sessions SET updated_at = datetime('now', '-1 minute') WHERE id = ?")
        .bind(&*assigned.0)
        .execute(&store.pool)
        .await
        .unwrap();

    let (assigned_list, assigned_cursor) = store
        .list(None, SessionListScope::Assigned, None, None, 1)
        .await
        .unwrap();
    assert_eq!(assigned_list.len(), 1);
    assert_eq!(assigned_list[0].id, assigned);
    assert!(assigned_cursor.is_none());

    let (all_list, _) = store
        .list(None, SessionListScope::All, None, None, 10)
        .await
        .unwrap();
    assert_eq!(all_list.len(), 2);
    assert!(all_list.iter().any(|session| session.id == assigned));
    assert!(all_list.iter().any(|session| session.id == unassigned));
}

#[tokio::test]
async fn test_list_limit_and_next_cursor() {
    let store = create_test_store().await;

    // Create 5 sessions with distinct updated_at timestamps to ensure pagination works
    let mut ids = Vec::new();
    for i in 0..5 {
        let id = SessionId::new();
        store.create(NewSession::new(id.clone())).await.unwrap();
        ids.push(id.clone());
        store
            .update_message_count(&ids[i], i as i64 + 1)
            .await
            .unwrap();
        // Manually stagger updated_at so each session has a distinct timestamp
        let offset = format!("-{i} seconds");
        sqlx::query("UPDATE sessions SET updated_at = datetime('now', ?) WHERE id = ?")
            .bind(&offset)
            .bind(&*ids[i].0)
            .execute(&store.pool)
            .await
            .unwrap();
    }

    // Test limit
    let (list, cursor) = store
        .list(None, SessionListScope::All, None, None, 2)
        .await
        .unwrap();
    assert_eq!(list.len(), 2);
    assert!(cursor.is_some());

    // Get next page using cursor
    let before = list.last().unwrap().updated_at;
    let (next_list, next_cursor) = store
        .list(None, SessionListScope::All, None, Some(before), 2)
        .await
        .unwrap();
    assert_eq!(next_list.len(), 2);
    assert!(next_cursor.is_some());

    // Full list for comparison
    let (full_list, full_cursor) = store
        .list(None, SessionListScope::All, None, None, 100)
        .await
        .unwrap();
    assert_eq!(full_list.len(), 5);
    assert!(full_cursor.is_none());

    // Next page results should be different from first page
    assert_ne!(next_list[0].id.0, list[0].id.0);
}

#[tokio::test]
async fn test_list_subagents_returns_only_direct_subagent_children() {
    let store = create_test_store().await;
    let parent = SessionId::new();
    store.create(NewSession::new(parent.clone())).await.unwrap();

    let direct_subagent = SessionId::new_subagent();
    store
        .create(NewSession {
            parent_id: Some(parent.clone()),
            ..NewSession::new(direct_subagent.clone())
        })
        .await
        .unwrap();

    let fork = store.fork(&parent).await.unwrap();
    let nested_subagent = SessionId::new_subagent();
    store
        .create(NewSession {
            parent_id: Some(direct_subagent.clone()),
            ..NewSession::new(nested_subagent.clone())
        })
        .await
        .unwrap();

    let other_parent = SessionId::new();
    store
        .create(NewSession::new(other_parent.clone()))
        .await
        .unwrap();
    let other_subagent = SessionId::new_subagent();
    store
        .create(NewSession {
            parent_id: Some(other_parent.clone()),
            ..NewSession::new(other_subagent.clone())
        })
        .await
        .unwrap();

    let subagents = store.list_subagents(&parent).await.unwrap();

    assert_eq!(subagents.len(), 1);
    assert_eq!(subagents[0].id, direct_subagent);
    assert_eq!(subagents[0].parent_id.as_ref(), Some(&parent));
    assert_ne!(subagents[0].id, fork);
}

#[tokio::test]
async fn test_list_subagents_orders_by_most_recent() {
    let store = create_test_store().await;
    let parent = SessionId::new();
    store.create(NewSession::new(parent.clone())).await.unwrap();

    let older = SessionId::new_subagent();
    store
        .create(NewSession {
            parent_id: Some(parent.clone()),
            ..NewSession::new(older.clone())
        })
        .await
        .unwrap();
    let newer = SessionId::new_subagent();
    store
        .create(NewSession {
            parent_id: Some(parent.clone()),
            ..NewSession::new(newer.clone())
        })
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET updated_at = datetime('now', '-1 minute') WHERE id = ?")
        .bind(&*older.0)
        .execute(&store.pool)
        .await
        .unwrap();

    let subagents = store.list_subagents(&parent).await.unwrap();

    assert_eq!(subagents.len(), 2);
    assert_eq!(subagents[0].id, newer);
    assert_eq!(subagents[1].id, older);
}

#[tokio::test]
async fn test_list_expired_and_delete_batch() {
    let store = create_test_store().await;

    // Create a session and manually set its updated_at to 10 days ago
    let old_id = SessionId::new();
    store
        .create(NewSession {
            working_dir: Some("/test".into()),
            ..NewSession::new(old_id.clone())
        })
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET updated_at = datetime('now', '-10 days') WHERE id = ?")
        .bind(&*old_id.0)
        .execute(&store.pool)
        .await
        .unwrap();

    // Create a recent session
    let recent_id = SessionId::new();
    store
        .create(NewSession {
            working_dir: Some("/test".into()),
            ..NewSession::new(recent_id.clone())
        })
        .await
        .unwrap();

    // Expired: sessions older than 7 days
    let cutoff = chrono::Utc::now() - chrono::Duration::days(7);
    let expired = store.list_expired(cutoff, true).await.unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].0, old_id.0);

    let deleted = store.delete_batch(&expired).await.unwrap();
    assert_eq!(deleted, 1);

    // Verify old session is gone
    let old_session = store.get(&old_id).await.unwrap();
    assert!(old_session.is_none());

    // Verify recent session still exists
    let recent_session = store.get(&recent_id).await.unwrap();
    assert!(recent_session.is_some());
}

#[tokio::test]
async fn test_list_expired_empty_when_no_old_sessions() {
    let store = create_test_store().await;

    // Create only recent sessions
    let id1 = SessionId::new();
    store.create(NewSession::new(id1.clone())).await.unwrap();
    let id2 = SessionId::new();
    store.create(NewSession::new(id2.clone())).await.unwrap();

    let cutoff = chrono::Utc::now() - chrono::Duration::days(30);
    let expired = store.list_expired(cutoff, true).await.unwrap();
    assert!(expired.is_empty());

    // Verify all sessions still exist
    let (all, _) = store
        .list(None, SessionListScope::All, None, None, 100)
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
}

#[tokio::test]
async fn test_list_expired_cascades_to_subagent_sessions() {
    let store = create_test_store().await;

    // Create a parent session with an old updated_at
    let parent_id = SessionId::new();
    store
        .create(NewSession {
            working_dir: Some("/test".into()),
            ..NewSession::new(parent_id.clone())
        })
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET updated_at = datetime('now', '-10 days') WHERE id = ?")
        .bind(&*parent_id.0)
        .execute(&store.pool)
        .await
        .unwrap();

    // Create a child subagent session (recent - should still cascade with parent)
    let child_id = SessionId::new_subagent();
    store
        .create(NewSession {
            parent_id: Some(parent_id.clone()),
            ..NewSession::new(child_id.clone())
        })
        .await
        .unwrap();

    // Create a recent sibling session
    let recent_id = SessionId::new();
    store
        .create(NewSession {
            working_dir: Some("/test".into()),
            ..NewSession::new(recent_id.clone())
        })
        .await
        .unwrap();

    let cutoff = chrono::Utc::now() - chrono::Duration::days(7);
    let expired = store.list_expired(cutoff, true).await.unwrap();
    assert_eq!(expired.len(), 2);
    let expired_ids: Vec<String> = expired.iter().map(|s| s.0.to_string()).collect();
    assert!(expired_ids.contains(&parent_id.0.to_string()));
    assert!(expired_ids.contains(&child_id.0.to_string()));

    let deleted = store.delete_batch(&expired).await.unwrap();
    assert_eq!(deleted, 2);

    // Verify both are gone
    assert!(store.get(&parent_id).await.unwrap().is_none());
    assert!(store.get(&child_id).await.unwrap().is_none());

    // Verify recent session still exists
    assert!(store.get(&recent_id).await.unwrap().is_some());
}

#[tokio::test]
async fn test_list_expired_includes_orphan_subagents() {
    let store = create_test_store().await;

    // Orphan subagent: no parent, old
    let orphan_id = SessionId::new_subagent();
    store
        .create(NewSession::new(orphan_id.clone()))
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET updated_at = datetime('now', '-10 days') WHERE id = ?")
        .bind(&*orphan_id.0)
        .execute(&store.pool)
        .await
        .unwrap();

    // Subagent with a *live* parent: must NOT be collected even if old
    let live_parent = SessionId::new();
    store
        .create(NewSession::new(live_parent.clone()))
        .await
        .unwrap();
    let protected_child = SessionId::new_subagent();
    store
        .create(NewSession {
            parent_id: Some(live_parent.clone()),
            ..NewSession::new(protected_child.clone())
        })
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET updated_at = datetime('now', '-10 days') WHERE id = ?")
        .bind(&*protected_child.0)
        .execute(&store.pool)
        .await
        .unwrap();

    let cutoff = chrono::Utc::now() - chrono::Duration::days(7);
    let expired = store.list_expired(cutoff, true).await.unwrap();
    let expired_ids: Vec<String> = expired.iter().map(|s| s.0.to_string()).collect();
    assert!(expired_ids.contains(&orphan_id.0.to_string()));
    assert!(!expired_ids.contains(&protected_child.0.to_string()));
}

#[tokio::test]
async fn test_list_ids_by_project() {
    let store = create_test_store().await;
    let pid = crate::types::ProjectId::from("proj-1".to_string());
    let other_pid = crate::types::ProjectId::from("proj-2".to_string());

    // Two sessions in project 1
    let s1 = SessionId::new();
    store
        .create(NewSession {
            project_id: Some(pid.clone()),
            working_dir: Some("/p1".into()),
            ..NewSession::new(s1.clone())
        })
        .await
        .unwrap();
    let s2 = SessionId::new();
    store
        .create(NewSession {
            project_id: Some(pid.clone()),
            working_dir: Some("/p1".into()),
            ..NewSession::new(s2.clone())
        })
        .await
        .unwrap();
    // Subagent child of s1 (inherits project via parent linkage)
    let sub = SessionId::new_subagent();
    store
        .create(NewSession {
            parent_id: Some(s1.clone()),
            ..NewSession::new(sub.clone())
        })
        .await
        .unwrap();
    // Session in another project
    let other = SessionId::new();
    store
        .create(NewSession {
            project_id: Some(other_pid.clone()),
            working_dir: Some("/p2".into()),
            ..NewSession::new(other.clone())
        })
        .await
        .unwrap();

    let ids = store.list_ids_by_project(&pid).await.unwrap();
    let id_strs: Vec<String> = ids.iter().map(|s| s.0.to_string()).collect();
    assert!(id_strs.contains(&s1.0.to_string()));
    assert!(id_strs.contains(&s2.0.to_string()));
    assert!(
        id_strs.contains(&sub.0.to_string()),
        "subagent child included"
    );
    assert!(!id_strs.contains(&other.0.to_string()));
    assert_eq!(ids.len(), 3);
}

#[tokio::test]
async fn test_list_expired_respects_pinned() {
    let store = create_test_store().await;

    let pinned_id = SessionId::new();
    store
        .create(NewSession::new(pinned_id.clone()))
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET updated_at = datetime('now', '-10 days') WHERE id = ?")
        .bind(&*pinned_id.0)
        .execute(&store.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO pinned_sessions (session_id) VALUES (?)")
        .bind(&*pinned_id.0)
        .execute(&store.pool)
        .await
        .unwrap();

    let cutoff = chrono::Utc::now() - chrono::Duration::days(7);

    // keep_pinned = true: pinned session survives
    let expired = store.list_expired(cutoff, true).await.unwrap();
    assert!(expired.is_empty());

    // keep_pinned = false: pinned session is collected
    let expired = store.list_expired(cutoff, false).await.unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].0, pinned_id.0);
}

#[tokio::test]
async fn test_list_excludes_subagent_sessions() {
    let store = create_test_store().await;

    let parent_id = SessionId::new();
    store
        .create(NewSession::new(parent_id.clone()))
        .await
        .unwrap();

    let child_id = SessionId::new_subagent();
    store
        .create(NewSession {
            parent_id: Some(parent_id.clone()),
            ..NewSession::new(child_id.clone())
        })
        .await
        .unwrap();

    let (list, _) = store
        .list(None, SessionListScope::All, None, None, 100)
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id.0, parent_id.0);
}

#[tokio::test]
async fn test_touch_refreshes_updated_at() {
    let store = create_test_store().await;

    let id = SessionId::new();
    store.create(NewSession::new(id.clone())).await.unwrap();
    // Backdate, then touch: updated_at must be refreshed to ~now.
    sqlx::query("UPDATE sessions SET updated_at = datetime('now', '-1 day') WHERE id = ?")
        .bind(&*id.0)
        .execute(&store.pool)
        .await
        .unwrap();

    store.touch(&id).await.unwrap();

    let info = store.get(&id).await.unwrap().unwrap();
    let age = chrono::Utc::now().signed_duration_since(info.updated_at);
    assert!(age.num_minutes() < 1, "updated_at not refreshed: {age}");
}

#[tokio::test]
async fn test_query_filters_title_dir_origin_parent() {
    let store = create_test_store().await;

    let s1 = SessionId::from("sess_q1".to_string());
    store
        .create(NewSession {
            working_dir: Some("/d1".into()),
            ..NewSession::new(s1.clone())
        })
        .await
        .unwrap();
    store.update_title(&s1, "发版 AbC 计划").await.unwrap();

    let s2 = SessionId::from("sess_q2".to_string());
    store
        .create(NewSession {
            working_dir: Some("/d1".into()),
            origin: SessionOrigin::Cron,
            ..NewSession::new(s2.clone())
        })
        .await
        .unwrap();
    store.update_title(&s2, "100% 进度_check").await.unwrap();

    let s3 = SessionId::from("sess_q3".to_string());
    store
        .create(NewSession {
            working_dir: Some("/d2".into()),
            ..NewSession::new(s3.clone())
        })
        .await
        .unwrap();
    store.update_title(&s3, "1000x 进度xcheck").await.unwrap();

    let sub = SessionId::from("sub_qchild".to_string());
    store
        .create(NewSession {
            parent_id: Some(s1.clone()),
            origin: SessionOrigin::Subagent,
            ..NewSession::new(sub.clone())
        })
        .await
        .unwrap();

    // default query returns all origins including subagents
    let all = store.query(&SessionQuery::default()).await.unwrap();
    assert_eq!(all.len(), 4);

    // empty origins returns empty
    let none = store
        .query(&SessionQuery {
            origins: Some(vec![]),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert!(none.is_empty());

    // title LIKE escapes % and _ literally, ASCII case-insensitive
    let pct = store
        .query(&SessionQuery {
            title_like: Some("100%".into()),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(pct.len(), 1);
    assert_eq!(pct[0].id, s2);

    let us = store
        .query(&SessionQuery {
            title_like: Some("进度_check".into()),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(us.len(), 1);
    assert_eq!(us[0].id, s2);

    let ci = store
        .query(&SessionQuery {
            title_like: Some("abc".into()),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(ci.len(), 1);
    assert_eq!(ci[0].id, s1);

    // working_dir exact pushdown
    let d1 = store
        .query(&SessionQuery {
            working_dir: Some(vec!["/d1".into()]),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(d1.len(), 2);
    assert!(d1.iter().all(|s| s.working_dir.as_deref() == Some("/d1")));

    // default non-subagent origin list
    let non_sub = store
        .query(&SessionQuery {
            origins: Some(vec![
                SessionOrigin::User,
                SessionOrigin::Channel,
                SessionOrigin::Cron,
                SessionOrigin::Ext,
            ]),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(non_sub.len(), 3);
    assert!(non_sub.iter().all(|s| s.origin != SessionOrigin::Subagent));

    // explicit subagent origin works
    let subs = store
        .query(&SessionQuery {
            origins: Some(vec![SessionOrigin::Subagent]),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].id, sub);

    // parent_id filter
    let children = store
        .query(&SessionQuery {
            parent_id: Some(s1.0.to_string()),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].id, sub);
}

#[tokio::test]
async fn test_query_non_ascii_title_and_multi_dir_and_glob_sub_prefix() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::storage::migrations::run_migrations(&pool)
        .await
        .unwrap();
    let store = SqliteSessionStore::new(pool);

    let s1 = SessionId::new();
    let s2 = SessionId::new();
    store
        .create(NewSession {
            working_dir: Some("/raw/link".into()),
            ..NewSession::new(s1.clone())
        })
        .await
        .unwrap();
    store
        .create(NewSession {
            working_dir: Some("/canon/dir".into()),
            ..NewSession::new(s2.clone())
        })
        .await
        .unwrap();
    store.update_title(&s1, "Äpfel 派").await.unwrap();
    store.update_title(&s2, "普通标题").await.unwrap();

    // S3: exact non-ASCII substring must match itself; ASCII case still folds.
    let r1 = store
        .query(&SessionQuery {
            title_like: Some("Äpfel".into()),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(r1.len(), 1, "Äpfel exact substring must match");
    let r2 = store
        .query(&SessionQuery {
            title_like: Some("PFEL".into()),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(r2.len(), 1, "ASCII letters in title still fold case");

    // S4: multiple equivalent working_dir forms matched via IN.
    let r3 = store
        .query(&SessionQuery {
            working_dir: Some(vec!["/raw/link".into(), "/canon/dir".into()]),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(r3.len(), 2);
    let r4 = store
        .query(&SessionQuery {
            working_dir: Some(vec![]),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert!(r4.is_empty());

    // N1: literal sub_ prefix via GLOB (subX123 must not be excluded by sub_ prefix rule when origin in list).
    let subx = SessionId::from("subX123_not_sub_prefix".to_string());
    store
        .create(NewSession {
            id: subx.clone(),
            origin: SessionOrigin::User,
            ..NewSession::new(subx.clone())
        })
        .await
        .unwrap();
    let non_sub = store
        .query(&SessionQuery {
            origins: Some(vec![SessionOrigin::User]),
            ..SessionQuery::default()
        })
        .await
        .unwrap();
    assert!(
        non_sub.iter().any(|s| s.id == subx),
        "GLOB 'sub_*' only excludes literal sub_ prefix"
    );
}

async fn query_ids(store: &SqliteSessionStore, q: &SessionQuery) -> Vec<String> {
    let mut ids: Vec<String> = store
        .query(q)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.id.0.to_string())
        .collect();
    ids.sort();
    ids
}

fn sorted_ids(ids: &[&str]) -> Vec<String> {
    let mut ids: Vec<String> = ids.iter().map(|s| (*s).to_string()).collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn test_query_origins_legacy_sub_prefix_and_glob_boundary() {
    let store = create_test_store().await;
    let fixtures = [
        ("sess_origin_user", SessionOrigin::User, Some("/keep"), None),
        (
            "subX_no_underscore",
            SessionOrigin::User,
            Some("/keep"),
            None,
        ),
        ("sess_origin_cron", SessionOrigin::Cron, Some("/keep"), None),
        (
            "sub_legacy_u",
            SessionOrigin::User,
            Some("/other"),
            Some("sess_origin_user"),
        ),
        ("sub_legacy_c", SessionOrigin::Cron, Some("/other"), None),
        ("sub_explicit", SessionOrigin::Subagent, Some("/keep"), None),
    ];
    for (id, origin, dir, parent) in fixtures {
        store
            .create(NewSession {
                origin,
                working_dir: dir.map(str::to_string),
                parent_id: parent.map(|p| SessionId::from(p.to_string())),
                ..NewSession::new(SessionId::from(id.to_string()))
            })
            .await
            .unwrap();
    }

    let only_sub = query_ids(
        &store,
        &SessionQuery {
            origins: Some(vec![SessionOrigin::Subagent]),
            ..SessionQuery::default()
        },
    )
    .await;
    assert_eq!(
        only_sub,
        sorted_ids(&["sub_explicit", "sub_legacy_u", "sub_legacy_c"])
    );

    let user_and_sub = query_ids(
        &store,
        &SessionQuery {
            origins: Some(vec![SessionOrigin::User, SessionOrigin::Subagent]),
            ..SessionQuery::default()
        },
    )
    .await;
    assert_eq!(
        user_and_sub,
        sorted_ids(&[
            "sess_origin_user",
            "subX_no_underscore",
            "sub_legacy_u",
            "sub_legacy_c",
            "sub_explicit",
        ])
    );

    let non_sub = query_ids(
        &store,
        &SessionQuery {
            origins: Some(vec![
                SessionOrigin::User,
                SessionOrigin::Channel,
                SessionOrigin::Cron,
                SessionOrigin::Ext,
            ]),
            ..SessionQuery::default()
        },
    )
    .await;
    assert_eq!(
        non_sub,
        sorted_ids(&["sess_origin_user", "subX_no_underscore", "sess_origin_cron"])
    );

    // OR 必须带括号：不能越过 working_dir 过滤泄漏其它目录的 sub_ 行。
    let sub_in_keep = query_ids(
        &store,
        &SessionQuery {
            origins: Some(vec![SessionOrigin::Subagent]),
            working_dir: Some(vec!["/keep".into()]),
            ..SessionQuery::default()
        },
    )
    .await;
    assert_eq!(sub_in_keep, sorted_ids(&["sub_explicit"]));

    let mixed_in_keep = query_ids(
        &store,
        &SessionQuery {
            origins: Some(vec![SessionOrigin::User, SessionOrigin::Subagent]),
            working_dir: Some(vec!["/keep".into()]),
            ..SessionQuery::default()
        },
    )
    .await;
    assert_eq!(
        mixed_in_keep,
        sorted_ids(&["sess_origin_user", "subX_no_underscore", "sub_explicit"])
    );

    let unfiltered = query_ids(&store, &SessionQuery::default()).await;
    assert_eq!(
        unfiltered,
        sorted_ids(&[
            "sess_origin_user",
            "subX_no_underscore",
            "sess_origin_cron",
            "sub_legacy_u",
            "sub_legacy_c",
            "sub_explicit",
        ])
    );

    let children = query_ids(
        &store,
        &SessionQuery {
            parent_id: Some("sess_origin_user".into()),
            ..SessionQuery::default()
        },
    )
    .await;
    assert_eq!(children, sorted_ids(&["sub_legacy_u"]));
}

#[tokio::test]
async fn test_query_title_literal_spaces_and_like_escapes() {
    let store = create_test_store().await;
    let rows = [
        ("sess_space_padded", " foo "),
        ("sess_plain_foo", "foo"),
        ("sess_three_sp", "a   b"),
        ("sess_single_sp", "a b"),
        ("sess_bs_inner", r"dir\file"),
        ("sess_bs_decoy", "dirfile"),
        ("sess_bs_double", r"a\\b"),
        ("sess_bs_single", r"a\b"),
        ("sess_bs_trailing", "end\\"),
        ("sess_bs_trailing_decoy", "xxend%"),
        ("sess_pct", "100%"),
        ("sess_pct_decoy", "1000"),
        ("sess_under", "进度_check"),
        ("sess_under_decoy", "进度xcheck"),
    ];
    for (id, title) in rows {
        let sid = SessionId::from(id.to_string());
        store.create(NewSession::new(sid.clone())).await.unwrap();
        store.update_title(&sid, title).await.unwrap();
    }

    for (needle, expected) in [
        (" foo ", vec!["sess_space_padded"]),
        (" FOO ", vec!["sess_space_padded"]),
        ("foo", vec!["sess_plain_foo", "sess_space_padded"]),
        ("   ", vec!["sess_three_sp"]),
        (r"dir\file", vec!["sess_bs_inner"]),
        (r"a\\b", vec!["sess_bs_double"]),
        ("end\\", vec!["sess_bs_trailing"]),
        ("100%", vec!["sess_pct"]),
        ("进度_check", vec!["sess_under"]),
    ] {
        let got = query_ids(
            &store,
            &SessionQuery {
                title_like: Some(needle.to_string()),
                ..SessionQuery::default()
            },
        )
        .await;
        assert_eq!(got, sorted_ids(&expected), "title_like={needle:?}");
    }

    let all_ids = sorted_ids(&rows.map(|(id, _)| id));
    assert_eq!(
        query_ids(
            &store,
            &SessionQuery {
                title_like: Some(String::new()),
                ..SessionQuery::default()
            },
        )
        .await,
        all_ids
    );
}
