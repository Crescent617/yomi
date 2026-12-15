export interface ProjectPathEntry {
  path: string;
  note: string;
}

// 结构化路径以 HTML 注释随 instruction 同字段保存，供编辑面板精确回显；
// 模型读到的是上方渲染好的 Markdown 列表。
const META_MARKER = "<!-- yomi:project-paths\n";
const META_SUFFIX = "\n-->";
// 仅匹配末尾注释块之前紧邻的生成路径段，避免误删 notes 里的同名标题。
const GENERATED_PATHS_RE =
  /(?:^|\n\n)## Associated Paths\n(?:- [^\n]*(?:\n|$))*$/;

export function parseProjectInstruction(raw: string | null | undefined): {
  paths: ProjectPathEntry[];
  notes: string;
} {
  const text = (raw ?? "").trim();
  if (!text) return { paths: [], notes: "" };

  const nlMarker = "\n" + META_MARKER;
  const nlIdx = text.lastIndexOf(nlMarker);
  const startIdx = text.startsWith(META_MARKER)
    ? 0
    : nlIdx >= 0
      ? nlIdx + 1
      : -1;
  if (startIdx < 0) return { paths: [], notes: text };

  const tail = text.slice(startIdx + META_MARKER.length);
  if (!tail.endsWith(META_SUFFIX)) return { paths: [], notes: text };
  try {
    const parsed: unknown = JSON.parse(
      tail.slice(0, tail.length - META_SUFFIX.length),
    );
    if (!Array.isArray(parsed)) return { paths: [], notes: text };
    const paths = parsed
      .filter(
        (item): item is { path: string; note?: unknown } =>
          typeof item === "object" &&
          item !== null &&
          typeof (item as { path?: unknown }).path === "string",
      )
      .map((item) => ({
        path: item.path,
        note: typeof item.note === "string" ? item.note : "",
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
  return value.includes("`") ? "`` " + value + " ``" : "`" + value + "`";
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
