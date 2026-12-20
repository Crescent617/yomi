export interface InterruptedParts {
  label: string;
  details: string;
}

const INTERRUPTED_LINE = /^\[interrupted:\s*([^\]\r\n]+?)\s*\]$/;

export function parseInterruptedText(text: string): InterruptedParts {
  const trimmed = text.trim();
  const idx = trimmed.indexOf("\n");
  const firstLine = (idx === -1 ? trimmed : trimmed.slice(0, idx)).trim();
  const rest = idx === -1 ? "" : trimmed.slice(idx + 1).trim();
  const match = firstLine.match(INTERRUPTED_LINE);
  return match
    ? { label: match[1], details: rest }
    : { label: trimmed, details: "" };
}
