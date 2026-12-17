//! 会话 JSONL 的倒序分页读取与单页转换（只给展示窗口用；模型上下文仍走全量 `get`/`get_inlined`）。
//!
//! 游标 = 本页最老一条解析成功原始行的行首字节偏移（十进制字符串）。
//! - 行首偏移严格小于 `upper`（`before` 或首次的文件末尾）的行才参与本页，区间左闭右开按字节切；
//!   各页原始行互不重叠、拼起来恰好是按行号区间划分的一份原始行序列。
//! - 新消息只往文件尾 append，已发出的旧游标不漂移。
//! - 切点不要求落在 `user` 或工具批边界上：切点行不会直接单页过 `from_storage`（那样跨页孤儿 `Tool`
//!   会因找不到父 `Assistant` 被丢掉），而是用「本页原始行 + 紧邻前面的连续上下文原始行 + 页尾之后
//!   少量原始行」一起过 `SessionMessage::from_storage` 建索引（`Assistant.tool_calls` 与 `Internal` meta
//!   都能查到），最后只保留 id 属于本页可见原始行的项——既不因切缝丢 `Tool`，也不把上下文行塞进窗口。
//! - `next_cursor` 仅当 `[0, page_oldest_offset)` 里还存在可见角色行（`!System && !Internal`）时才返回
//!   （避免纯 System/Internal 尾巴造出空页游标）。转换后一页仍为空（如全是无父孤儿 `Tool`）而游标非空时，
//!   自动沿游标继续往前取到首个非空页，保证非末尾页的 `messages` 非空且各页拼接仍等于全量 `from_storage`。
//! - `before` 超出当前文件长度（历史被 compact/undo 截断改写后旧游标失效）时返回空列表与 `None` 游标，
//!   不钳到 EOF 误拉最新尾部。

use crate::types::{KernelError, Message, MessageId, Result, Role, SessionMessage};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};

/// 单页软字节预算：达到后不再往前攒页内容（保底至少先读到一条可见消息）。
pub(super) const DEFAULT_PAGE_BYTE_BUDGET: u64 = 2 * 1024 * 1024;
const DEFAULT_CHUNK_SIZE: u64 = 64 * 1024;
/// 前置上下文的字节上限（仅当页内有 `Tool` 的 `tool_call_id` 在页内找不到父 `Assistant` 时读取；
/// 按实际返回行的字节累计，足以覆盖数千行以上的对话间隔一路读到 BOF）。
const MAX_CONTEXT_BYTES: u64 = 16 * 1024 * 1024;
/// 页尾之后向前读的少量上下文上限（只为补紧邻本页的 `Internal` meta 索引，不进返回列表）。
const CONTEXT_AFTER_MAX_ITEMS: usize = 64;
const CONTEXT_AFTER_MAX_BYTES: u64 = 256 * 1024;

/// 从 JSONL 文件 `[0, upper)` 内倒序逐行读出（不含 `\n` 字节），返回原始行字节与行首字节偏移。
/// 全程只按字节找 `0x0A`：UTF-8 多字节字符的字节都 >= `0x80`，不会在字符中间断开。
struct ReverseLineReader<R: Read + Seek> {
    reader: R,
    pos: u64,
    buf: Vec<u8>,
    chunk_size: u64,
}

impl<R: Read + Seek> ReverseLineReader<R> {
    fn new(reader: R, upper: u64, chunk_size: u64) -> Self {
        Self {
            reader,
            pos: upper,
            buf: Vec::new(),
            chunk_size: chunk_size.max(1),
        }
    }

    fn next_raw_line(&mut self) -> std::io::Result<Option<(u64, Vec<u8>)>> {
        loop {
            if self.pos == 0 && self.buf.is_empty() {
                return Ok(None);
            }
            if self.buf.last() == Some(&b'\n') {
                self.buf.pop();
                self.pos -= 1;
                continue;
            }
            if let Some(nl) = self.buf.iter().rposition(|&b| b == b'\n') {
                let line_end = self.pos;
                let line = self.buf.split_off(nl + 1);
                let line_start = line_end - line.len() as u64;
                self.pos = line_start;
                if line.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }
                return Ok(Some((line_start, line)));
            }
            if self.pos - self.buf.len() as u64 == 0 {
                let line = std::mem::take(&mut self.buf);
                self.pos = 0;
                if line.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }
                return Ok(Some((0, line)));
            }
            let buf_start = self.pos - self.buf.len() as u64;
            let read_len = buf_start.min(self.chunk_size);
            let read_start = buf_start - read_len;
            let mut chunk = vec![0u8; read_len as usize];
            self.reader.seek(SeekFrom::Start(read_start))?;
            self.reader.read_exact(&mut chunk)?;
            chunk.append(&mut self.buf);
            self.buf = chunk;
        }
    }
}

fn is_visible_role(role: Role) -> bool {
    !matches!(role, Role::System | Role::Internal)
}

fn io_err(e: &std::io::Error) -> KernelError {
    KernelError::io(format!("read session messages window failed: {e}"))
}

fn session_message_id(m: &SessionMessage) -> &MessageId {
    match m {
        SessionMessage::User(m) | SessionMessage::Steer(m) | SessionMessage::Interrupted(m) => {
            &m.id
        }
        SessionMessage::Assistant(m) => &m.id,
        SessionMessage::Tool(m) => &m.id,
    }
}

pub(super) fn read_jsonl_window<R: Read + Seek>(
    mut reader: R,
    before_offset: Option<u64>,
    limit: usize,
    chunk_size: u64,
    byte_budget: u64,
) -> Result<(Vec<SessionMessage>, Option<u64>)> {
    let mut cursor = before_offset;
    // 本次请求内如需全量兜底，懒加载并缓存一次全量 `from_storage` 结果复用，
    // 避免跨多个孤儿空页时反复全文件转换并重复打孤儿告警。
    let mut full_cache: Option<Vec<SessionMessage>> = None;
    loop {
        let (msgs, next) = read_jsonl_window_once(
            &mut reader,
            cursor,
            limit,
            chunk_size,
            byte_budget,
            &mut full_cache,
        )?;
        if !msgs.is_empty() || next.is_none() {
            return Ok((msgs, next));
        }
        cursor = next;
    }
}

fn read_jsonl_window_once<R: Read + Seek>(
    reader: &mut R,
    before_offset: Option<u64>,
    limit: usize,
    chunk_size: u64,
    byte_budget: u64,
    full_cache: &mut Option<Vec<SessionMessage>>,
) -> Result<(Vec<SessionMessage>, Option<u64>)> {
    let file_len = reader.seek(SeekFrom::End(0)).map_err(|e| io_err(&e))?;
    let upper = match before_offset {
        Some(offset) if offset > file_len => return Ok((Vec::new(), None)),
        Some(offset) => offset,
        None => file_len,
    };
    if upper == 0 {
        return Ok((Vec::new(), None));
    }
    let limit = limit.max(1);

    // 1) 从 upper 往后（向 BOF 方向）连续读到本页收齐为止：visible_count 达 limit 或命中软字节预算即停。
    //    页内原始行 = 本页区间 [page_oldest_offset, upper) 内全部解析成功的行（含 System/Internal 行供 meta 用）。
    let mut collected_rev: Vec<(u64, Message)> = Vec::new();
    let mut visible_count = 0usize;
    let mut bytes_total = 0u64;
    {
        let mut lines = ReverseLineReader::new(&mut *reader, upper, chunk_size);
        loop {
            if visible_count >= limit || (visible_count > 0 && bytes_total >= byte_budget) {
                break;
            }
            match lines.next_raw_line().map_err(|e| io_err(&e))? {
                None => break,
                Some((offset, bytes)) => {
                    bytes_total += bytes.len() as u64;
                    if let Ok(msg) = serde_json::from_slice::<Message>(&bytes) {
                        if is_visible_role(msg.role) {
                            visible_count += 1;
                        }
                        collected_rev.push((offset, msg));
                    }
                }
            }
        }
    }

    if collected_rev.is_empty() {
        return Ok((Vec::new(), None));
    }
    let page_oldest_offset = collected_rev.last().map_or(0, |(o, _)| *o);

    // 2) 组装页内可见 item 的 id 集合，以及页内 `Tool` 中 `tool_call_id` 不在本页 Assistant 里的缺失集合。
    let mut available_call_ids: HashSet<String> = HashSet::new();
    let mut page_tool_call_ids: HashSet<String> = HashSet::new();
    let mut missing_call_ids: HashSet<String> = HashSet::new();
    for (_, m) in &collected_rev {
        match m.role {
            Role::Assistant => {
                if let Some(calls) = &m.tool_calls {
                    for c in calls {
                        available_call_ids.insert(c.id.clone());
                    }
                }
            }
            Role::Tool => {
                if let Some(tc) = &m.tool_call_id {
                    page_tool_call_ids.insert(tc.clone());
                }
            }
            _ => {}
        }
    }
    for id in &page_tool_call_ids {
        if !available_call_ids.contains(id) {
            missing_call_ids.insert(id.clone());
        }
    }

    // 页内一条 `Tool` 都没有时，前后额外上下文完全用不上（`from_storage` 只用它们建工具索引），零额外读取。
    let need_context = !page_tool_call_ids.is_empty();
    let mut context_before_rev: Vec<Message> = Vec::new();
    if !missing_call_ids.is_empty() {
        let mut ctx_reader = ReverseLineReader::new(&mut *reader, page_oldest_offset, chunk_size);
        let mut ctx_bytes = 0u64;
        while !missing_call_ids.is_empty() && ctx_bytes < MAX_CONTEXT_BYTES {
            match ctx_reader.next_raw_line().map_err(|e| io_err(&e))? {
                None => break,
                Some((_, bytes)) => {
                    ctx_bytes += bytes.len() as u64;
                    if let Ok(msg) = serde_json::from_slice::<Message>(&bytes) {
                        if msg.role == Role::Assistant {
                            if let Some(calls) = &msg.tool_calls {
                                for c in calls {
                                    missing_call_ids.remove(&c.id);
                                }
                            }
                        }
                        context_before_rev.push(msg);
                    }
                }
            }
        }
    }

    let mut context_after: Vec<Message> = Vec::new();
    if need_context && upper < file_len {
        let mut br = BufReader::new(&mut *reader);
        br.seek(SeekFrom::Start(upper)).map_err(|e| io_err(&e))?;
        let mut after_bytes = 0u64;
        let mut line_buf = Vec::new();
        while context_after.len() < CONTEXT_AFTER_MAX_ITEMS && after_bytes < CONTEXT_AFTER_MAX_BYTES
        {
            line_buf.clear();
            let n = br
                .read_until(b'\n', &mut line_buf)
                .map_err(|e| io_err(&e))?;
            if n == 0 {
                break;
            }
            after_bytes += n as u64;
            if line_buf.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            if let Ok(msg) = serde_json::from_slice::<Message>(&line_buf) {
                context_after.push(msg);
            }
        }
    }

    // 3) 按文件正序拼 [前置连续上下文] + [本页原始行] + [后置少量上下文] 一起转换，只留本页可见 id。
    let mut combined: Vec<Message> = context_before_rev.into_iter().rev().collect();
    let mut page_ids: HashSet<MessageId> = HashSet::new();
    for (_, m) in &collected_rev {
        if is_visible_role(m.role) {
            page_ids.insert(m.id.clone());
        }
    }
    // collected_rev 由新到旧，反转后就是正序的本页原始行。
    for (_, m) in collected_rev.into_iter().rev() {
        combined.push(m);
    }
    combined.extend(context_after);
    let mut page_messages: Vec<SessionMessage> = SessionMessage::from_storage(combined)
        .into_iter()
        .filter(|m| page_ids.contains(session_message_id(m)))
        .collect();

    // 可见 id 不漏：上下文受前后字节/条数上限约束，超出预算导致本页原始可见行未全部产出
    // （如跨页乱序的 Tool 父消息在 16MiB 外或后向 64 项之外）时，用全文件 `from_storage`（本次请求缓存复用）
    // 再按本页 id 过滤补齐可见项。正常有父的会话不触发；`meta` 仍取上下文窗口内合并结果。
    let emitted_ids: HashSet<MessageId> = page_messages
        .iter()
        .map(session_message_id)
        .cloned()
        .collect();
    if emitted_ids.len() < page_ids.len() {
        if full_cache.is_none() {
            reader.seek(SeekFrom::Start(0)).map_err(|e| io_err(&e))?;
            let mut all_raw = Vec::new();
            {
                let mut br = BufReader::new(&mut *reader);
                let mut line_buf = Vec::new();
                loop {
                    line_buf.clear();
                    let n = br
                        .read_until(b'\n', &mut line_buf)
                        .map_err(|e| io_err(&e))?;
                    if n == 0 {
                        break;
                    }
                    if let Ok(msg) = serde_json::from_slice::<Message>(&line_buf) {
                        all_raw.push(msg);
                    }
                }
            }
            *full_cache = Some(SessionMessage::from_storage(all_raw));
        }
        page_messages = full_cache
            .as_ref()
            .expect("full_cache just filled")
            .iter()
            .filter(|m| page_ids.contains(session_message_id(m)))
            .cloned()
            .collect();
    }

    // 4) 用独立的 [0, page_oldest_offset) 倒读器探下一页是否还有可见行（与下次 before=游标的读取范围完全一致）。
    let mut has_more = false;
    if page_oldest_offset > 0 {
        let mut probe = ReverseLineReader::new(&mut *reader, page_oldest_offset, chunk_size);
        while let Some((_, bytes)) = probe.next_raw_line().map_err(|e| io_err(&e))? {
            if let Ok(msg) = serde_json::from_slice::<Message>(&bytes) {
                if is_visible_role(msg.role) {
                    has_more = true;
                    break;
                }
            }
        }
    }

    let next_cursor = if has_more {
        Some(page_oldest_offset)
    } else {
        None
    };
    Ok((page_messages, next_cursor))
}

pub(super) fn read_session_window_file(
    path: &std::path::Path,
    before: Option<String>,
    limit: usize,
) -> Result<(Vec<SessionMessage>, Option<String>)> {
    let before_offset = match before {
        Some(raw) => Some(
            raw.trim()
                .parse::<u64>()
                .map_err(|_| KernelError::Storage(format!("invalid message cursor: {raw}")))?,
        ),
        None => None,
    };
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), None));
        }
        Err(e) => return Err(io_err(&e)),
    };
    let (msgs, next) = read_jsonl_window(
        file,
        before_offset,
        limit,
        DEFAULT_CHUNK_SIZE,
        DEFAULT_PAGE_BYTE_BUDGET,
    )?;
    Ok((msgs, next.map(|o| o.to_string())))
}

#[cfg(test)]
#[path = "window_test.rs"]
mod tests;
