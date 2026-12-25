use super::*;
use crate::storage::message::MessageStore;
use crate::types::{ContentBlock, ToolCall};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Cursor;
use std::rc::Rc;

fn line_bytes(messages: &[Message]) -> Vec<u8> {
    let mut out = Vec::new();
    for m in messages {
        out.extend_from_slice(serde_json::to_string(m).unwrap().as_bytes());
        out.push(b'\n');
    }
    out
}

fn normalize(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .map(|m| serde_json::from_str(&serde_json::to_string(m).unwrap()).unwrap())
        .collect()
}

fn next_rand(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn user_with_id(id: &str, text: impl Into<String>) -> Message {
    let mut m = Message::user(text);
    m.id = id.to_string().into();
    m
}

fn assistant_text_with_id(id: &str, text: impl Into<String>) -> Message {
    let mut m = Message::assistant(text);
    m.id = id.to_string().into();
    m
}

fn assistant_tool_calls(id: &str, call_ids: &[String]) -> Message {
    let mut m = Message::assistant("");
    m.id = id.to_string().into();
    m.tool_calls = Some(
        call_ids
            .iter()
            .map(|cid| ToolCall {
                id: cid.clone(),
                name: "read_file".to_string(),
                arguments: serde_json::json!({ "path": format!("/tmp/{cid}.txt") }),
                signature: None,
            })
            .collect(),
    );
    m
}

fn tool_result_with_id(id: &str, call_id: &str, text: impl Into<String>) -> Message {
    Message {
        id: id.to_string().into(),
        role: Role::Tool,
        tool_call_id: Some(call_id.to_string()),
        content: vec![ContentBlock::Text { text: text.into() }],
        ..Default::default()
    }
}

fn internal_meta_with_id(id: &str, call_id: &str) -> Message {
    Message {
        id: id.to_string().into(),
        role: Role::Internal,
        tool_call_id: Some(call_id.to_string()),
        metadata: Some(HashMap::from([(
            "subagent_session_id".to_string(),
            format!("sub_of_{call_id}"),
        )])),
        ..Default::default()
    }
}

struct CountingReader<R: Read + Seek> {
    inner: R,
    read_bytes: Rc<RefCell<usize>>,
}

impl<R: Read + Seek> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        *self.read_bytes.borrow_mut() += n;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for CountingReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

#[test]
fn reverse_reader_handles_utf8_split_across_tiny_chunks() {
    let text = "第一行\n\nshort\n🚀中文多字节内容\nlong-line-abcdefghij\n最后一行";
    let raw = text.as_bytes().to_vec();
    for chunk in [1u64, 3, 7, 64, 4096] {
        let mut r = ReverseLineReader::new(Cursor::new(raw.clone()), raw.len() as u64, chunk);
        let mut got = Vec::new();
        while let Some((offset, bytes)) = r.next_raw_line().unwrap() {
            assert_eq!(
                &raw[offset as usize..offset as usize + bytes.len()],
                &bytes[..]
            );
            got.push(String::from_utf8(bytes).unwrap());
        }
        let expected: Vec<String> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .rev()
            .map(str::to_string)
            .collect();
        assert_eq!(got, expected, "chunk size {chunk}");
    }
}

#[test]
fn random_pages_each_page_from_storage_partition_equals_full_from_storage() {
    for seed in 1..=80u64 {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut msgs: Vec<Message> = Vec::new();
        let mut sys = Message::system("system prompt");
        sys.id = "sys".to_string().into();
        msgs.push(sys);
        let turns = 30 + (next_rand(&mut rng) % 120) as usize;
        for t in 0..turns {
            match next_rand(&mut rng) % 14 {
                0 => {
                    let mut s = Message::system(format!("mid system {t}"));
                    s.id = format!("s{t}").to_string().into();
                    msgs.push(s);
                }
                1 => {
                    let mut st = Message::user(format!("steer {t}"));
                    st.id = format!("st{t}").to_string().into();
                    st.metadata = Some(HashMap::from([(
                        crate::types::IS_STEER_META_KEY.to_string(),
                        "true".to_string(),
                    )]));
                    msgs.push(st);
                }
                2 => {
                    let mut it = Message::user(format!("[interrupted] {t}"));
                    it.id = format!("it{t}").to_string().into();
                    it.metadata = Some(HashMap::from([(
                        crate::types::INTERRUPTED_META_KEY.to_string(),
                        "true".to_string(),
                    )]));
                    msgs.push(it);
                }
                _ => {}
            }
            msgs.push(user_with_id(
                &format!("u{t}"),
                format!("用户问题 turn {t} 🚀🚀 中文"),
            ));

            match next_rand(&mut rng) % 5 {
                0 | 1 => {
                    // 并行工具批（1~6 个调用），随机混三种落盘顺序：
                    // meta 在 Tool 前、meta 在 Tool 后、以及批中插 `interrupted` marker 使部分 Tool 落在 user marker 之后。
                    let batch = 1 + (next_rand(&mut rng) % 6) as usize;
                    let call_ids: Vec<String> =
                        (0..batch).map(|k| format!("call_{t}_{k}")).collect();
                    msgs.push(assistant_tool_calls(&format!("ta{t}"), &call_ids));
                    let pattern = next_rand(&mut rng) % 3;
                    let marker_at: Option<usize> = if pattern == 2 {
                        Some((next_rand(&mut rng) % batch as u64) as usize)
                    } else {
                        None
                    };
                    for (k, tc_id) in call_ids.iter().enumerate() {
                        if marker_at == Some(k) {
                            let mut marker = Message::user("[interrupted: cancelled]");
                            marker.id = format!("marker_{t}").to_string().into();
                            msgs.push(marker);
                        }
                        let want_meta = next_rand(&mut rng) % 3 != 0;
                        if want_meta && pattern != 1 {
                            msgs.push(internal_meta_with_id(&format!("intb_{t}_{k}"), tc_id));
                        }
                        msgs.push(tool_result_with_id(
                            &format!("tool_{t}_{k}"),
                            tc_id,
                            format!("result {t}-{k} 结果"),
                        ));
                        if want_meta && pattern == 1 {
                            msgs.push(internal_meta_with_id(&format!("inta_{t}_{k}"), tc_id));
                        }
                    }
                }
                2 => {
                    // 无并行批但紧跟一个 steer
                    msgs.push(user_with_id(
                        &format!("u_a{t}"),
                        format!("steer follow {t}"),
                    ));
                    let mut a = assistant_text_with_id(&format!("a{t}"), format!("reply {t}"));
                    a.content = vec![ContentBlock::Text {
                        text: format!("回答 {t}，带一些正文 🚀。"),
                    }];
                    msgs.push(a);
                }
                _ => {
                    msgs.push(assistant_text_with_id(
                        &format!("a{t}"),
                        format!("回答 {t}，带一些正文。"),
                    ));
                }
            }
        }
        // 文件末尾追加 respawn 关账合成的 cancelled Tool（引用文件中段某个 Assistant 的 tool_call_id，
        // 经 respawn 在关账时 Append 到文件末尾）。
        let mut closed_tool = tool_result_with_id(
            "closed_tail_tool",
            "closed_ref_call",
            "cancelled: closed on respawn",
        );
        // 保证这个 call_id 有一个前置 Assistant 定义（往前中段插一个带 tool_calls 的 Assistant 行）。
        // 放在靠后的位置即可——在倒数若干消息附近插入，再把它放到更末尾测试长距离上下文。
        let insert_pos = msgs.len().saturating_sub(20);
        let mut parent_a =
            assistant_tool_calls("closed_parent_a", &["closed_ref_call".to_string()]);
        parent_a.content = vec![ContentBlock::Text {
            text: "closed parent assistant".to_string(),
        }];
        msgs.insert(insert_pos, parent_a);
        // closed_tool 在 insert 后索引位置需避开 parent_a 自身位置不重叠——追加到末尾（可跨多个 turn）。
        closed_tool.id = "closed_tail_tool".to_string().into();
        // 额外插几条普通对话在 closed parent 与 closed Tool 之间（上面 insert_pos 后本来就有 20 条左右消息）。
        msgs.push(closed_tool);

        let norm = normalize(&msgs);
        let raw = line_bytes(&norm);
        let expected = SessionMessage::from_storage(norm.clone());

        for _ in 0..6 {
            let limit = [1usize, 2, 3, 5, 17, 40][(next_rand(&mut rng) % 6) as usize];
            let chunk_size = [1u64, 7, 37, 4096][(next_rand(&mut rng) % 4) as usize];
            let budget = [500u64, 4_000, 200_000][(next_rand(&mut rng) % 3) as usize];
            let mut before: Option<u64> = None;
            // pages_newest_first 里每一页已经是后端 `list_messages_window` 对外返回的 `Vec<SessionMessage>`。
            let mut pages_newest_first: Vec<Vec<SessionMessage>> = Vec::new();
            loop {
                let upper = before.unwrap_or(raw.len() as u64);
                let (page_sm, next) =
                    read_jsonl_window(Cursor::new(raw.clone()), before, limit, chunk_size, budget)
                        .unwrap();
                assert!(!page_sm.is_empty(), "each fetched page must emit messages");
                assert!(
                    page_sm.len() <= limit,
                    "page SessionMessage count {} exceeds limit {limit}",
                    page_sm.len()
                );
                pages_newest_first.push(page_sm);
                match next {
                    Some(off) => {
                        assert!(off < upper, "cursor must strictly decrease");
                        before = Some(off);
                    }
                    None => break,
                }
                assert!(
                    pages_newest_first.len() < 50_000,
                    "pagination must terminate"
                );
            }
            let assembled: Vec<SessionMessage> =
                pages_newest_first.into_iter().rev().flatten().collect();
            assert_eq!(
                assembled, expected,
                "per-page converted concat mismatch seed={seed} limit={limit} chunk={chunk_size} budget={budget}"
            );
        }
    }
}

#[test]
fn out_of_order_marker_and_eof_closed_layouts_preserved_at_tiny_limits() {
    // 明确针对 message_buffer_test.rs:541-575 / conductor respawn 布局：
    // 1) Assistant 与 Tool 之间夹普通 user marker，真实 Tool 迟到在 marker 之后；
    // 2) 合成 cancelled Tool 在 respawn 时通过 Append 追加到 EOF，与父 Assistant 隔了若干条 user/assistant；
    // 3) Tool 行后还跟了 Internal subagent meta（跨在页切点两侧时也要带上 meta）。
    let mut msgs = Vec::new();
    for turn in 0..40u32 {
        msgs.push(user_with_id(
            &format!("u{turn}"),
            format!("question {turn}"),
        ));
        let call_a = format!("call_a_{turn}");
        let call_b = format!("call_b_{turn}");
        if turn % 4 == 0 {
            msgs.push(assistant_tool_calls(
                &format!("ta{turn}"),
                &[call_a.clone(), call_b.clone()],
            ));
            msgs.push(internal_meta_with_id(&format!("m{turn}"), &call_a));
            msgs.push(tool_result_with_id(
                &format!("t{turn}a"),
                &call_a,
                "real result A",
            ));
            let mut marker = Message::user("[interrupted: cancelled]");
            marker.id = format!("marker{turn}").to_string().into();
            msgs.push(marker);
            msgs.push(tool_result_with_id(
                &format!("t{turn}b"),
                &call_b,
                "late real result B after marker",
            ));
            // 还有一条在 Tool 之后的 Internal meta，用于检验后置上下文
            msgs.push(internal_meta_with_id(&format!("mb{turn}"), &call_b));
        } else {
            msgs.push(assistant_text_with_id(
                &format!("a{turn}"),
                format!("answer {turn}"),
            ));
        }
    }
    // 一个父 Assistant 在很早处，EOF 处才通过 Append 落盘关账合成 Tool（中间隔很多轮）。
    let ref_call = "call_early_dangling";
    msgs.push(user_with_id("u_far", "far user"));
    msgs.push(assistant_tool_calls("a_far", &[ref_call.to_string()]));
    for k in 0..35u32 {
        msgs.push(user_with_id(
            &format!("mid_u{k}"),
            format!("mid question {k}"),
        ));
        msgs.push(assistant_text_with_id(
            &format!("mid_a{k}"),
            format!("mid reply {k}"),
        ));
    }
    msgs.push(tool_result_with_id(
        "closed_at_eof",
        ref_call,
        "synthesized cancelled after long gap",
    ));
    msgs.push(user_with_id("u_last", "last user after closed"));
    // 再补一种病态磁盘布局：Tool 行紧邻写在父 Assistant 行之前（message_buffer_test.rs:569 对应形态）。
    msgs.push(tool_result_with_id(
        "tool_before_parent",
        "call_tb",
        "tool before its assistant",
    ));
    msgs.push(assistant_tool_calls(
        "asst_after_tool",
        &["call_tb".to_string()],
    ));

    let norm = normalize(&msgs);
    let expected = SessionMessage::from_storage(norm.clone());
    // 确认预期里没丢任何一个这题的 Tool（防止测试自己预期就漏）：
    // 10 轮含工具批（turn % 4 == 0，turn 0..40 共 10 轮）× 2 个调用 = 20 个 Tool + 1 个 EOF 合成关账 Tool。
    let mut expected_tool_count = 0;
    let mut has_far = false;
    for m in &expected {
        if let SessionMessage::Tool(_) = m {
            expected_tool_count += 1;
            if m.text_content()
                .contains("synthesized cancelled after long gap")
            {
                has_far = true;
            }
        }
    }
    assert_eq!(expected_tool_count, 22, "expected tool count must be 22");
    assert!(has_far, "full conversion keeps EOF closed tool");

    let raw = line_bytes(&norm);
    for &(limit, chunk, budget) in &[
        (1usize, 7u64, 1_000_000u64),
        (2, 1, 5_000),
        (3, 13, 1_200),
        (5, 37, 800),
        (17, 4096, 4_000),
    ] {
        let mut before = None;
        let mut pages_newest_first: Vec<Vec<SessionMessage>> = Vec::new();
        let mut rounds = 0usize;
        loop {
            rounds += 1;
            assert!(rounds < 20_000, "pagination did not terminate");
            let (page_sm, next) =
                read_jsonl_window(Cursor::new(raw.clone()), before, limit, chunk, budget).unwrap();
            assert!(
                page_sm.len() <= limit,
                "page size {} > limit {limit}",
                page_sm.len()
            );
            pages_newest_first.push(page_sm);
            match next {
                Some(off) => {
                    if let Some(prev) = before {
                        assert!(off < prev, "cursor must decrease: {off} >= {prev}");
                    }
                    before = Some(off);
                }
                None => break,
            }
        }
        let assembled: Vec<SessionMessage> =
            pages_newest_first.into_iter().rev().flatten().collect();
        assert_eq!(
            assembled, expected,
            "layout mismatch limit={limit} chunk={chunk} budget={budget}"
        );
    }
}

#[test]
fn single_assistant_with_hundreds_parallel_tools_obeys_limit_and_budget() {
    // 1 条 Assistant 带 300 个并行 tool_calls，后面 300 条 Tool（每条输出 ~5KB）：
    // 单页无论 limit 还是软字节预算都不许被数百个连续 Tool/Internal 撑爆，也不能因此丢 Tool。
    let mut msgs = vec![user_with_id("u0", "start huge parallel turn")];
    let call_ids: Vec<String> = (0..300).map(|k| format!("pcall_{k}")).collect();
    msgs.push(assistant_tool_calls("big_parallel_a", &call_ids));
    for (k, tc_id) in call_ids.iter().enumerate() {
        msgs.push(internal_meta_with_id(&format!("pint_{k}"), tc_id));
        msgs.push(tool_result_with_id(
            &format!("ptool_{k}"),
            tc_id,
            format!("out {k} {}", "x".repeat(5_000)),
        ));
    }
    msgs.push(user_with_id("u_end", "tail user after parallel batch"));

    let norm = normalize(&msgs);
    let raw = line_bytes(&norm);
    let expected = SessionMessage::from_storage(norm.clone());

    // limit 很小 + 预算很小：每页条数严格 <= limit。
    for limit in [1usize, 3, 10] {
        let mut before = None;
        let mut pages_newest_first = Vec::new();
        let mut rounds = 0usize;
        loop {
            rounds += 1;
            assert!(rounds < 20_000, "pagination did not terminate");
            let (page, next) = read_jsonl_window(
                Cursor::new(raw.clone()),
                before,
                limit,
                4096,
                2 * 1024 * 1024,
            )
            .unwrap();
            assert!(
                page.len() <= limit,
                "limit={limit} got page len {}",
                page.len()
            );
            pages_newest_first.push(page);
            match next {
                Some(off) => {
                    if let Some(prev) = before {
                        assert!(off < prev, "cursor must decrease: {off} >= {prev}");
                    }
                    before = Some(off);
                }
                None => break,
            }
        }
        let assembled: Vec<SessionMessage> =
            pages_newest_first.into_iter().rev().flatten().collect();
        assert_eq!(assembled, expected, "parallel batch lost/misordered tools");
    }

    // 靠字节预算停（limit=50）：预算 24KB 时每页约 3~5 个可见行，绝不能把 300 条全拽下来。
    let (page, cursor) =
        read_jsonl_window(Cursor::new(raw.clone()), None, 50, 8192, 24 * 1024).unwrap();
    assert!(cursor.is_some());
    assert!(
        page.len() < 15,
        "byte budget should cut page early, got {}",
        page.len()
    );
}

#[test]
fn steer_only_history_reads_linear_bytes_not_quadratic() {
    let mut msgs = Vec::new();
    for t in 0..600 {
        let mut st = Message::user(format!(
            "steer message number {t} with enough text to matter"
        ));
        st.id = format!("st{t}").to_string().into();
        st.metadata = Some(HashMap::from([(
            crate::types::IS_STEER_META_KEY.to_string(),
            "true".to_string(),
        )]));
        msgs.push(st);
        msgs.push(assistant_text_with_id(
            &format!("a{t}"),
            format!("reply {t}"),
        ));
    }
    let norm = normalize(&msgs);
    let raw = line_bytes(&norm);
    let file_len = raw.len() as u64;
    let read_total = Rc::new(RefCell::new(0usize));
    let mut before: Option<u64> = None;
    let mut total_read = 0usize;
    let mut pages_newest_first: Vec<Vec<SessionMessage>> = Vec::new();
    loop {
        let r = CountingReader {
            inner: Cursor::new(raw.clone()),
            read_bytes: Rc::clone(&read_total),
        };
        let before_read = *read_total.borrow();
        let (page_sm, next) = read_jsonl_window(r, before, 10, 1024, 2 * 1024 * 1024).unwrap();
        total_read += *read_total.borrow() - before_read;
        assert!(!page_sm.is_empty());
        pages_newest_first.push(page_sm);
        match next {
            Some(o) => before = Some(o),
            None => break,
        }
    }
    let assembled: Vec<SessionMessage> = pages_newest_first.into_iter().rev().flatten().collect();
    assert_eq!(assembled, SessionMessage::from_storage(norm));
    // O(N) 总读取（每页只读自己那一段加常量级的探测开销），而不是 O(N²) 每页扫全文。
    assert!(
        (total_read as u64) <= file_len * 4,
        "total bytes read {total_read} way over file length {file_len}"
    );
}

#[test]
fn corrupt_lines_and_missing_or_invalid_cursor_paths_are_safe() {
    let u = user_with_id("u1", "hello");
    let a = assistant_text_with_id("a1", "world");
    let msgs = normalize(&[u, a]);
    let mut raw = line_bytes(&msgs);
    raw.splice(0..0, b"\nnot-json-at-all\n{broken\n".iter().copied());
    // 去掉最后的换行，验证文件末行无 `\n` 也正常分页。
    assert_eq!(raw.pop(), Some(b'\n'));

    let (page, cursor) = read_jsonl_window(Cursor::new(raw.clone()), None, 1, 16, 100).unwrap();
    assert_eq!(page, SessionMessage::from_storage(vec![msgs[1].clone()]));
    assert!(cursor.is_some());

    // 空文件
    let (p0, c0) = read_jsonl_window(Cursor::new(Vec::new()), None, 10, 64, 1000).unwrap();
    assert!(p0.is_empty() && c0.is_none());

    // 读最新一页传 before=None；游标超出文件长度说明历史已被截断改写，按失效游标返回空与 null（不拉最新尾部前插）。
    let (p_latest, _) = read_jsonl_window(Cursor::new(raw.clone()), None, 5, 64, 10_000).unwrap();
    assert_eq!(p_latest.len(), 2);
    let (p_over, c_over) =
        read_jsonl_window(Cursor::new(raw.clone()), Some(999_999), 5, 64, 10_000).unwrap();
    assert!(p_over.is_empty() && c_over.is_none());

    // 真实文件：不存在返回空、非法游标报错、正常游标字符串往返一致
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("yomi-window-test-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s1.jsonl");
    let (missing, mcur) = read_session_window_file(&path, None, 5).unwrap();
    assert!(missing.is_empty() && mcur.is_none());
    assert!(read_session_window_file(&path, Some("abc".into()), 5).is_err());

    std::fs::write(&path, &raw).unwrap();
    let mut joined: Vec<SessionMessage> = Vec::new();
    let mut b: Option<String> = None;
    loop {
        let (mut page_sm, next) = read_session_window_file(&path, b.clone(), 1).unwrap();
        page_sm.append(&mut joined);
        joined = page_sm;
        b = next;
        if b.is_none() {
            break;
        }
    }
    assert_eq!(joined, SessionMessage::from_storage(msgs));
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn default_store_get_window_counts_visible_items_and_rejects_bad_cursor() {
    struct MemStore(Vec<Message>);
    #[async_trait::async_trait]
    impl MessageStore for MemStore {
        async fn append(&self, _: &str, _: &[Message]) -> Result<()> {
            Ok(())
        }
        async fn get(&self, _: &str) -> Result<Vec<Message>> {
            Ok(self.0.clone())
        }
        async fn get_inlined(&self, _: &str) -> Result<Vec<Message>> {
            self.get("").await
        }
        async fn replace(&self, _: &str, _: &[Message]) -> Result<()> {
            Ok(())
        }
    }
    let mut store_items = vec![
        Message::system("sys"),
        user_with_id("u1", "1"),
        assistant_tool_calls("a1", &["c1".to_string()]),
        internal_meta_with_id("int1", "c1"),
        tool_result_with_id("t1", "c1", "res"),
        user_with_id("u2", "2"),
        assistant_text_with_id("a2", "3"),
    ];
    let expected = SessionMessage::from_storage(store_items.clone());
    let store = MemStore(std::mem::take(&mut store_items));
    assert_eq!(expected.len(), 5); // u1, assistant a1, tool t1, u2, assistant a2

    // limit=2 应返回 2 条可见 SessionMessage，而不是按原始下标切把 System/Tool 算进去后数量忽多忽少。
    let (p1, c1) = store.get_window("s", None, 2).await.unwrap();
    assert_eq!(p1.len(), 2);
    assert_eq!(p1, expected[3..5].to_vec());
    let (p2, c2) = store.get_window("s", c1, 2).await.unwrap();
    assert_eq!(p2.len(), 2);
    assert_eq!(p2, expected[1..3].to_vec());
    let (p3, c3) = store.get_window("s", c2, 2).await.unwrap();
    assert_eq!(p3, expected[0..1].to_vec());
    assert!(c3.is_none());

    assert!(store.get_window("s", Some("abc".into()), 2).await.is_err());
}

#[test]
fn closed_tool_far_beyond_2048_lines_keeps_matching_full_from_storage() {
    // 父 Assistant 在文件靠前处，中间隔了 3000 条可见消息，最后 respawn 合成的关账 Tool 追加到 EOF：
    // 即便超过早期 2048 行的上下文行数上限，只要总上下文仍在字节上限内就必须完整还原。
    let far_call = "call_far_closed";
    let mut msgs = vec![
        user_with_id("u_start", "start"),
        assistant_tool_calls("a_start", &[far_call.to_string()]),
    ];
    for k in 0..1500u32 {
        msgs.push(user_with_id(&format!("fu{k}"), format!("mid question {k}")));
        msgs.push(assistant_text_with_id(
            &format!("fa{k}"),
            format!("mid reply {k}"),
        ));
    }
    msgs.push(tool_result_with_id(
        "t_far_closed",
        far_call,
        "synthesized closed after 3000 messages",
    ));
    let norm = normalize(&msgs);
    let raw = line_bytes(&norm);
    let expected = SessionMessage::from_storage(norm);
    assert!(expected
        .iter()
        .any(|m| matches!(m, SessionMessage::Tool(_))
            && m.text_content().contains("synthesized closed")));

    for limit in [1usize, 3, 40] {
        let mut before = None;
        let mut pages_newest_first = Vec::new();
        let mut rounds = 0usize;
        loop {
            rounds += 1;
            assert!(rounds < 20_000, "pagination did not terminate");
            let (page, next) = read_jsonl_window(
                Cursor::new(raw.clone()),
                before,
                limit,
                1024,
                2 * 1024 * 1024,
            )
            .unwrap();
            assert!(page.len() <= limit);
            pages_newest_first.push(page);
            match next {
                Some(off) => {
                    if let Some(prev) = before {
                        assert!(off < prev, "cursor must decrease: {off} >= {prev}");
                    }
                    before = Some(off);
                }
                None => break,
            }
        }
        let assembled: Vec<SessionMessage> =
            pages_newest_first.into_iter().rev().flatten().collect();
        assert_eq!(
            assembled, expected,
            "long-gap closed tool mismatch limit={limit}"
        );
    }
}

#[test]
fn tool_before_parent_beyond_after_context_limit_matches_full() {
    // 布局：Tool 落盘在父 Assistant 之前，且两者间隔远超后向上下文 64 项 / 256KiB 上限。
    let mut msgs = vec![user_with_id("u_start", "start")];
    let mut tool = tool_result_with_id("t_before", "c_late", "late result");
    tool.created_at = chrono::Utc::now();
    msgs.push(tool);
    for i in 0..120 {
        msgs.push(user_with_id(&format!("u_gap_{i}"), format!("gap {i}")));
    }
    msgs.push(assistant_tool_calls(
        "a_late_parent",
        &["c_late".to_string()],
    ));
    for i in 0..30 {
        msgs.push(assistant_text_with_id(
            &format!("a_tail_{i}"),
            format!("tail {i}"),
        ));
    }
    let norm = normalize(&msgs);
    let expected = SessionMessage::from_storage(norm.clone());
    assert!(
        expected
            .iter()
            .any(|m| matches!(m, SessionMessage::Tool(t) if t.id.to_string() == "t_before")),
        "full conversion must retain the tool with its later parent"
    );
    let raw = line_bytes(&norm);

    for limit in [1usize, 5, 13, 40] {
        let mut before = None;
        let mut newest_first = Vec::new();
        let mut rounds = 0usize;
        loop {
            rounds += 1;
            assert!(rounds < 10_000);
            let (page, next) = read_jsonl_window(
                Cursor::new(raw.clone()),
                before,
                limit,
                4096,
                2 * 1024 * 1024,
            )
            .unwrap();
            assert!(page.len() <= limit);
            if next.is_some() {
                assert!(!page.is_empty(), "non-final page must be non-empty");
            }
            newest_first.push(page);
            match next {
                Some(off) => {
                    if let Some(prev) = before {
                        assert!(off < prev);
                    }
                    before = Some(off);
                }
                None => break,
            }
        }
        let assembled: Vec<SessionMessage> = newest_first.into_iter().rev().flatten().collect();
        assert_eq!(assembled, expected, "mismatch at limit={limit}");
    }
}

#[test]
fn orphan_tools_only_pages_are_skipped_and_match_full() {
    // 大量缺 tool_call_id 或父不在文件中的孤儿 Tool 会占满原始可见名额但被 from_storage 滤掉。
    let mut msgs = vec![user_with_id("u1", "first user")];
    for i in 0..50 {
        let mut broken = Message {
            id: format!("broken_{i}").into(),
            role: Role::Tool,
            tool_call_id: None,
            content: vec![ContentBlock::Text {
                text: "broken".into(),
            }],
            ..Default::default()
        };
        broken.created_at = chrono::Utc::now();
        msgs.push(broken);
        msgs.push(tool_result_with_id(
            &format!("orphan_{i}"),
            &format!("never_parent_{i}"),
            "orphan",
        ));
        if i % 10 == 9 {
            msgs.push(user_with_id(&format!("u_real_{i}"), format!("real {i}")));
        }
    }
    for i in 0..60 {
        msgs.push(tool_result_with_id(
            &format!("tail_orphan_{i}"),
            &format!("tail_missing_{i}"),
            "orphan tail",
        ));
    }
    let norm = normalize(&msgs);
    let expected = SessionMessage::from_storage(norm.clone());
    let raw = line_bytes(&norm);

    let mut before = None;
    let mut newest_first = Vec::new();
    let mut rounds = 0usize;
    loop {
        rounds += 1;
        assert!(rounds < 1000, "orphan pages must be skipped to EOF");
        let (page, next) =
            read_jsonl_window(Cursor::new(raw.clone()), before, 5, 1024, 2 * 1024 * 1024).unwrap();
        assert!(page.len() <= 5);
        if next.is_some() {
            assert!(!page.is_empty(), "non-final page must carry visible output");
        }
        newest_first.push(page);
        match next {
            Some(off) => before = Some(off),
            None => break,
        }
    }
    let assembled: Vec<SessionMessage> = newest_first.into_iter().rev().flatten().collect();
    assert_eq!(assembled, expected);
}

#[test]
fn parent_farther_than_16mib_context_still_matches_full() {
    // 一条结果 Tool 的父 Assistant 在 >16MiB 之前，常规上下文预算扫不到；兜底应补回。
    let big_text = "a".repeat(5 * 1024 * 1024);
    let mut msgs = vec![assistant_tool_calls(
        "a_far_parent",
        &["c_far_tool".to_string()],
    )];
    for i in 0..4 {
        msgs.push(assistant_text_with_id(
            &format!("big_{i}"),
            big_text.clone(),
        ));
    }
    msgs.push(tool_result_with_id(
        "t_far_result",
        "c_far_tool",
        "far result",
    ));
    msgs.push(user_with_id("u_end", "tail user"));
    let norm = normalize(&msgs);
    let expected = SessionMessage::from_storage(norm.clone());
    let raw = line_bytes(&norm);

    let mut before = None;
    let mut newest_first = Vec::new();
    let mut rounds = 0usize;
    loop {
        rounds += 1;
        assert!(rounds < 100);
        let (page, next) = read_jsonl_window(
            Cursor::new(raw.clone()),
            before,
            1,
            64 * 1024,
            2 * 1024 * 1024,
        )
        .unwrap();
        assert!(page.len() <= 1);
        if next.is_some() {
            assert_eq!(page.len(), 1);
        }
        newest_first.push(page);
        match next {
            Some(off) => before = Some(off),
            None => break,
        }
    }
    let assembled: Vec<SessionMessage> = newest_first.into_iter().rev().flatten().collect();
    assert_eq!(assembled, expected);
}

#[test]
fn cursor_beyond_file_length_is_treated_as_stale_not_eof() {
    let norm = normalize(&[
        user_with_id("u1", "hello"),
        assistant_text_with_id("a1", "hi there"),
    ]);
    let raw = line_bytes(&norm);
    let file_len = raw.len() as u64;
    let (page, next) =
        read_jsonl_window(Cursor::new(raw), Some(file_len + 500), 40, 1024, 1024).unwrap();
    assert!(page.is_empty());
    assert_eq!(next, None);
}
