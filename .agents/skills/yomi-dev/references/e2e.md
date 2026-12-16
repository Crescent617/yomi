# 隔离真机 E2E

## 1. 隔离环境

**三件套，每条 yomi 命令都带**（漏带即打到生产 daemon；`YOMI_DATA_DIR` 在 agent shell 里被注入为生产值且优先于 config，必须显式覆盖）：

```bash
YOMI_CONFIG="$HOME/.yomi/config-test.toml"   # test bot，app_id cli_a930282a6c78dbb4
YOMI_DATA_DIR="$HOME/.yomi-test"
YOMI_SOCKET=unix:///tmp/yomi-daemon-test.sock
```

```bash
# 起（restart 幂等：没在跑 = 直接起）
cd ~/repos/yomi && cargo build
<三件套> ./target/debug/yomi daemon restart

# 验（全过才继续）
<三件套> ./target/debug/yomi daemon status          # Daemon is running
grep 'Loaded 0 active cron jobs' ~/.yomi-test/logs/daemon.$(date +%Y-%m-%d).log
# 非 0 = 测试库遗留 job：sqlite 查 id、CLI pause（直改 db 打不到运行中的 scheduler）

# 拆（自清 socket/pid）
<三件套> ./target/debug/yomi daemon stop
```

观测：db `~/.yomi-test/yomi.db`、转录 `~/.yomi-test/sessions/<sid>.jsonl`、日志 `~/.yomi-test/logs/`。取 id 用 sqlite、改状态用 CLI。approval 群 `oc_4b1f6d93…`。绝不 `daemon restart` 生产 daemon。

**红线：测试 daemon 绝不携带生产 channel 凭据**（2026-11-29 事故：fs e2e 手搓 /tmp 配置克隆生产 config.toml，key 清了但 `[[channels]]` 留着生产 app_id——测试 daemon 一连 ws 就与生产 daemon 负载均衡瓜分事件，hrli 七条消息被抢进无 key daemon 各回一张 🙀 卡，生产日志零记录）。config 只许用 `config-test.toml`（test bot）；确需自带 config（wire harness 等）必须无 `[[channels]]` 或 `enabled = false`。跑完即 stop——存活测试 daemon 每多活一分钟都在抢生产消息。

**跑 evals/harness-e2e.sh 需第四件套**：`YOMI_DB="$HOME/.yomi-test/yomi.db"`——脚本的 sqlite 断言与 `SESS_DIR` 从 `YOMI_DB` 派生，缺省指向生产 db/rules（2026-09-06 教训：rules 孤儿文件写进生产、sessions 断言全歪）。另：`session send` 后到 agent spawn 之间 `phase` 仍是 idle（mailbox 排队窗口），自写 wait 循环先 `sleep 3` 再轮询，否则过早判 idle（同日探针 cleanup 竞态惨案）。

## 2. 测飞书通道

bot 收不到自己消息的事件——**触发必须用用户身份（lark-cli）**；tenant token 只做只读验证。

### 触发

```bash
CHAT=oc_xxxxxxxx   # 目标群
BOT=ou_xxxxxxxx    # bot open_id（见下「凭据」）

lark-cli im +messages-send --chat-id $CHAT --text '内容' --jq '.data.message_id'
lark-cli im +messages-reply --message-id om_xxx --reply-in-thread --text '内容'   # reply-in-thread = 手动创建话题
```

@ bot：文本里写 `<at user_id="$BOT">名字</at>`。逃生舱：`lark-cli api GET /open-apis/...`。

### 凭据与只读 API

```bash
APP_ID=$(grep -A3 'type = "feishu"' ~/.yomi/config-test.toml | grep 'app_id' | head -1 | sed -E 's/.*"([^"]+)".*/\1/')
APP_SECRET=$(grep -A3 'type = "feishu"' ~/.yomi/config-test.toml | grep 'app_secret' | head -1 | sed -E 's/.*"([^"]+)".*/\1/')
TOKEN=$(curl -s -X POST 'https://open.feishu.cn/open-apis/auth/v3/tenant_access_token/internal' \
  -H 'Content-Type: application/json' -d "{\"app_id\":\"$APP_ID\",\"app_secret\":\"$APP_SECRET\"}" \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["tenant_access_token"])')

curl -s 'https://open.feishu.cn/open-apis/bot/v3/info' -H "Authorization: Bearer $TOKEN"          # bot open_id
curl -s -G 'https://open.feishu.cn/open-apis/im/v1/messages' -H "Authorization: Bearer $TOKEN" \
  --data-urlencode 'container_id_type=thread' --data-urlencode 'container_id=omt_xxx' \
  --data-urlencode 'sort_type=ByCreateTimeAsc'  # 话题消息列表：含根消息，忽略 start_time
```

事件字段：话题内消息带 `thread_id`；`root_id` = 话题根；`parent_id` = 直接回复；顶层引用回复无 `thread_id`，`root_id` = `parent_id` = 被引用消息。

### yomi 侧观测

```bash
grep 'Feishu message' ~/.yomi-test/logs/daemon.$(date +%Y-%m-%d).log      # 事件到达与映射
sqlite3 ~/.yomi-test/yomi.db "SELECT external_chat_id, session_id, reply_msg_id FROM channel_session_mappings WHERE external_chat_id='<root_id>';"
python3 -c "
import json,sys
for l in open(sys.argv[1]):
    d=json.loads(l); s=json.dumps(d.get('content'),ensure_ascii=False)
    print(d.get('role'),'<quoted_message>' in s,'<recent_chat_history>' in s,s[:160])
" ~/.yomi-test/sessions/<sid>.jsonl      # 每条注入是否含 quoted / history 块
```

### 场景菜谱（每步间隔约 10 秒等 run 完成）

**A. 手动话题根必达**：发 M0（不 @bot，藏暗号）→ 话题回复 `@bot 暗号是什么`。预期：新 session 首条 user 消息含 `<quoted_message>`（M0 全文），bot 答出；话题内追问**无** quoted 块。
**B. 命令先行不认领话题**：M0 → 话题回复 `@bot /models` → mapping 行数 = 0 → 话题内再提问。预期：仍答出暗号；块顺序 history 前 quoted 后。
**C. bot 自建话题不重复注入**：顶层 `@bot 记住数字 N`（bot 回复开话题）→ 话题内追问。预期：无 quoted 块，凭 session 答出 N。
**D. 仓库集成测试**（真实 API、免发消息）：

```bash
YOMI_E2E_FEISHU_APP_ID="$APP_ID" YOMI_E2E_FEISHU_APP_SECRET="$APP_SECRET" \
YOMI_E2E_THREAD=omt_… YOMI_E2E_ROOT=om_… YOMI_E2E_TRIGGER=om_… \
cargo test -p kernel e2e_feishu -- --ignored --nocapture
```

**E. 非通道类（cron 等）**：CLI 驱动 + sqlite/jsonl 断言。以 cron per-run 为例：① create 省略 `--session` → get `session_id:null` + `session_template`；② 同 job trigger×2 → 两个不同新 session，各收各的消息；③ 排下一分钟 + max_runs 1 → 新 session、`run_count=1`、自动 completed；④ `--session` 绑定 → 消息追加进该 session、不新建；⑤ update 带 `--session` 绑定 / 不带解绑；⑥ 收尾删测试 job。

**F. `/thread` 开消息带身份头**（0.11.3 修复回归）：群里发 `@bot /thread 记住暗号 N，等下问你` → 新 session（mapping key = 命令消息 id）首条消息必须含 `[from: 名字 (ou_…)][chat_id][msg_id][platform]` 头 + 剥掉 `/thread` 命令词后的任务文本（不含 `/thread` 前缀）；话题内 `@bot 暗号是什么` 追问 → 并入同一 session（消息带 `[thread:][root:]` 头）且答出 N。断言同「yomi 侧观测」的转录检查。
**G. `channel new-thread` 合成头**：`<三件套> yomi channel new-thread --chat <群> --text "记住数字 M"` → 新 session 首条 user 消息含 `[from: yomi-cli][chat_id][msg_id: <root_id>][platform: feishu]`（时间戳为本地时区），返回的 `root_id` 与 mapping key 一致，bot 在话题内回话确认 M。

**收尾**：场景全部跑完 → `<三件套> ./target/debug/yomi daemon stop` 拆环境——别留测试 daemon 过夜（与生产并行占 socket 和 test bot 长连接）。

## 3. 排错对照

| 症状 | 先看 |
|---|---|
| bot 没反应 | 日志无 `Feishu message` → 事件没到（@ 错人 / 不在群 / 长连接没开） |
| 答非所问 | session 首条 user 消息根/引用在不在（不在 → 注入逻辑；在 → 模型） |
| 上下文重复 | 同一内容是否同现 quoted + history 两块（去重失效） |
| 新代码「不生效」（新功能/新日志串全无） | `target/debug/yomi` 的 mtime——cargo 显示 Compiling ≠ 二进制被替换；陈旧就 rm 后重链。build 只花几秒且无 Compiling 行就是嗅觉信号（2026-10-21 同日两遇） |
| 测试 daemon 没有 debug 级日志 | `daemon restart` 的替代进程由旧 daemon 拉起、不继承当前 shell 的 RUST_LOG——先 stop，再带变量 start |
| 加 reaction 触发了 bot 回声过滤/测不到事件 | lark-cli 加 reaction 默认 **bot 身份**（operator_type=app，按设计被过滤）；`--as user` 才是用户身份，且用户令牌需 scope `im:message.reactions:write_only`（device flow 授权） |
| 用户收到「API key not configured」卡但生产日志零记录 | `pgrep -lf 'target/debug/yomi'` 找第二个连同一 feishu app 的 daemon——飞书 ws 多连接负载均衡瓜分事件（2026-11-29 事故） |
