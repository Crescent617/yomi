export interface ProjectPathEntry {
  path: string;
  note: string;
}

// 结构化路径以 HTML 注释随 instruction 同字段保存，供编辑面板精确回显；
// 后端 `SystemPromptBuilder` 注入 SP 前会剥离末尾该注释块（保留格式，勿在 notes 末尾手写）。
const META_MARKER = "<!-- yomi:project-paths\n";
const META_SUFFIX = "\n-->";
// 仅匹配末尾注释块之前紧邻的生成路径段，避免误删 notes 里的同名标题。
const GENERATED_PATHS_RE =
  /(?:^|\n\n)## Associated Paths\n(?:- [^\n]*(?:\n|$))*$/;

export function parseProjectInstruction(raw: string | null | undefined): {
  paths: ProjectPathEntry[];
  notes: string;
} {
  const text = (raw ?? "").replace(/\r\n?/g, "\n").trim();
  if (!text) return { paths: [], notes: "" };

  const nlMarker = "\n" + META_MARKER;
  const nlIdx = text.lastIndexOf(nlMarker);
  const startIdx =
    nlIdx >= 0 ? nlIdx + 1 : text.startsWith(META_MARKER) ? 0 : -1;
  if (startIdx < 0) return { paths: [], notes: text };

  const tail = text.slice(startIdx + META_MARKER.length);
  if (!tail.endsWith(META_SUFFIX)) return { paths: [], notes: text };
  try {
    const parsed: unknown = JSON.parse(
      tail.slice(0, tail.length - META_SUFFIX.length),
    );
    if (
      !Array.isArray(parsed) ||
      parsed.some(
        (item) =>
          typeof item !== "object" ||
          item === null ||
          typeof (item as { path?: unknown }).path !== "string",
      )
    ) {
      return { paths: [], notes: text };
    }
    const paths = parsed.map((item) => ({
      path: (item as { path: string }).path,
      note:
        typeof (item as { note?: unknown }).note === "string"
          ? (item as { note: string }).note
          : "",
    }));
    const notes = text
      .slice(0, startIdx)
      .trimEnd()
      .replace(GENERATED_PATHS_RE, "")
      .trim();
    return { paths, notes };
  } catch {
    return { paths: [], notes: text };
  }
}

function codeSpan(value: string): string {
  const runs = value.match(/`+/g);
  if (!runs) return "`" + value + "`";
  const fence = "`".repeat(Math.max(...runs.map((r) => r.length)) + 1);
  return `${fence} ${value} ${fence}`;
}

export function formatProjectInstruction(
  paths: ProjectPathEntry[],
  notes: string,
): string {
  const cleanPaths = paths
    .map((p) => ({
      path: p.path.replace(/[\r\n]+/g, "").trim(),
      note: p.note.replace(/\s*\n\s*/g, " ").trim(),
    }))
    .filter((p) => p.path.length > 0);
  const cleanNotes = notes.trim();

  const sections: string[] = [];
  if (cleanNotes) {
    sections.push(cleanNotes);
  }
  if (cleanPaths.length > 0) {
    const lines = cleanPaths.map((p) =>
      p.note ? `- ${codeSpan(p.path)} — ${p.note}` : `- ${codeSpan(p.path)}`,
    );
    sections.push(`## Associated Paths\n${lines.join("\n")}`);
    sections.push(
      `<!-- yomi:project-paths\n${JSON.stringify(cleanPaths)}\n-->`,
    );
  }
  return sections.join("\n\n");
}
