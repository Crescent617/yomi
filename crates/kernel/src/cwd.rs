//! 会话工作目录的单一存储：每会话一个当前工作目录，`set_cwd` 显式
//! 写入会话设置袋（`sessions.settings` 的 `cwd` 键，窄写），读取每次
//! 现查——无内存缓存，DB 是唯一真源（single source of truth）。
//!
//! 按 `session_id` 分桶：subagent 有自己的会话号，天然隔离；fork 与
//! 频道 thread 的会话延续走设置袋继承。无会话存储的环境（嵌入式、
//! 部分测试）：写入报错，读取回落 seed（会话工作目录）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::types::{Result, SessionId};

/// `sessions.settings` 袋里工作目录的键名（与 `SessionOverrides::cwd`
/// 字段同名，serde/JSON path 一致）。
pub(crate) const CWD_SETTING_KEY: &str = "cwd";

#[derive(Clone, Default)]
pub struct SessionCwds {
    store: Option<Arc<dyn crate::storage::SessionStore>>,
}

impl SessionCwds {
    /// 生产构造：注入会话存储；测试可传 `None`（该环境下写入报错）。
    pub fn new(store: Option<Arc<dyn crate::storage::SessionStore>>) -> Self {
        Self { store }
    }

    /// 当前工作目录：现查设置袋；库里无值或目录已不存在则回落 `seed`
    /// （目录被删是运行时失效，不回写库——目录重建后原值自动复活）。
    pub async fn current(&self, session_id: &str, seed: &Path) -> PathBuf {
        let Some(store) = &self.store else {
            return seed.to_path_buf();
        };
        let mut dir = seed.to_path_buf();
        match store.get(&SessionId::from(session_id.to_string())).await {
            Ok(Some(info)) => {
                if let Some(cwd) = info.settings.and_then(|s| s.cwd).map(PathBuf::from) {
                    if cwd.is_dir() {
                        dir = cwd;
                    }
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(session = %session_id, "cwd read failed: {error}"),
        }
        dir
    }

    /// `set_cwd` 写入：窄写设置袋（唯一真源，读侧无缓存、写完即生效）。
    /// 行不存在（会话未落库）如实报错，不静默丢。
    pub async fn store(&self, session_id: &str, dir: PathBuf) -> Result<()> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| crate::types::KernelError::tool("set_cwd requires a session store"))?;
        let n = store
            .set_setting(
                &SessionId::from(session_id.to_string()),
                CWD_SETTING_KEY,
                serde_json::Value::String(dir.to_string_lossy().into_owned()),
            )
            .await?;
        if n == 0 {
            return Err(crate::types::KernelError::tool(format!(
                "session {session_id} not found"
            )));
        }
        Ok(())
    }
}
