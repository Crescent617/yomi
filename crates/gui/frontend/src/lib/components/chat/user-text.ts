export type UserTextSegment =
  | { type: "text"; content: string }
  | { type: "system_reminder"; content: string };

const OPEN_TAG = "<system_reminder>";
const CLOSE_TAG = "</system_reminder>";

const CHANNEL_CONTEXT_TAGS = [
  { open: "<quoted_message>", close: "</quoted_message>" },
  { open: "<recent_chat_history>", close: "</recent_chat_history>" },
  { open: "<comment_thread_history>", close: "</comment_thread_history>" },
] as const;

export function userTextForHeight(text: string): string {
  return parseUserText(text)
    .filter((segment) => segment.type === "text")
    .map((segment) => segment.content)
    .join("");
}

function stripChannelContextBlocks(text: string): string {
  let out = "";
  let offset = 0;
  while (offset < text.length) {
    let found: { start: number; end: number } | null = null;
    for (const tag of CHANNEL_CONTEXT_TAGS) {
      const start = text.indexOf(tag.open, offset);
      if (start === -1 || (found && start >= found.start)) continue;
      const close = text.indexOf(tag.close, start + tag.open.length);
      if (close === -1) continue;
      found = { start, end: close + tag.close.length };
    }
    if (!found) {
      out += text.slice(offset);
      break;
    }
    out += text.slice(offset, found.start);
    offset = found.end;
  }
  return out;
}

function isMetadataHeaderLine(line: string): boolean {
  return (
    line.startsWith("[") && line.includes("][") && line.includes("[platform:")
  );
}

function stripMetadataHeaderLine(text: string): string {
  const start = text.search(/\S/);
  if (start === -1) return text;
  const rest = text.slice(start);
  const nl = rest.indexOf("\n");
  if (nl === -1) return isMetadataHeaderLine(rest) ? "" : text;
  const head = rest.slice(0, nl);
  return isMetadataHeaderLine(head) ? rest.slice(nl + 1) : text;
}

export function parseUserText(rawText: string): UserTextSegment[] {
  // 渠道触发把上下文块与身份头并进 user 消息给模型，气泡与高度测量只显示用户正文。
  const text = stripMetadataHeaderLine(stripChannelContextBlocks(rawText));
  const segments: UserTextSegment[] = [];
  let offset = 0;

  while (offset < text.length) {
    const start = text.indexOf(OPEN_TAG, offset);
    if (start === -1) {
      segments.push({ type: "text", content: text.slice(offset) });
      break;
    }

    const contentStart = start + OPEN_TAG.length;
    const end = text.indexOf(CLOSE_TAG, contentStart);
    if (end === -1) {
      segments.push({ type: "text", content: text.slice(offset) });
      break;
    }

    if (start > offset) {
      const before = text.slice(offset, start);
      segments.push({
        type: "text",
        content: before.replace(/\s+$/, " "),
      });
    }

    const reminder = text.slice(contentStart, end).trim();
    if (reminder) {
      segments.push({ type: "system_reminder", content: reminder });
    }

    offset = end + CLOSE_TAG.length;
    const nextStart = text.indexOf(OPEN_TAG, offset);
    const boundary = nextStart === -1 ? text.length : nextStart;
    const after = text.slice(offset, boundary);
    if (after) {
      segments.push({
        type: "text",
        content: after.replace(/^\s+/, " "),
      });
      offset = boundary;
    }
  }

  return segments;
}
