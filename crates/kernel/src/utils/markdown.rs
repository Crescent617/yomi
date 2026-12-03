//! Markdown-aware text helpers for the platform-neutral agent contracts
//! (attachments, mentions): content inside a fenced code block is an
//! example shown to the user, never a declaration.

/// Apply `f` to each contiguous run of `text` standing outside a fenced
/// code block; fenced runs (fence markers included) pass through verbatim.
/// A fence marker is a line whose first non-whitespace characters are
/// three backticks (inline backticks never count). Runs handed to `f` may span
/// multiple lines, so multi-line blocks inside one run stay parseable.
pub fn map_outside_fences(text: &str, mut f: impl FnMut(&str, &mut String)) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fenced = false;
    let mut run_start = 0usize;
    let mut pos = 0usize;
    for line in text.split_inclusive('\n') {
        let line_end = pos + line.len();
        if line.trim_start().starts_with("```") {
            if !fenced {
                f(&text[run_start..pos], &mut out);
            }
            fenced = !fenced;
            out.push_str(line);
            pos = line_end;
            if !fenced {
                run_start = pos;
            }
        } else {
            pos = line_end;
            if fenced {
                out.push_str(line);
            }
        }
    }
    if !fenced {
        f(&text[run_start..pos], &mut out);
    }
    out
}

#[cfg(test)]
#[path = "markdown_test.rs"]
mod tests;

/// The fence marker char and run length when a (leading-space-stripped,
/// trailing-newline-free) line starts with a code fence — a run of three or
/// more backticks or tildes.
fn fence_run(line: &str) -> Option<(char, usize)> {
    let mut chars = line.chars();
    let marker = chars.next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let len = 1 + chars.take_while(|&c| c == marker).count();
    (len >= 3).then_some((marker, len))
}

/// Code-fence state machine, CommonMark-conservative: feed it every line in
/// order. Lines indented 4+ spaces are indented code blocks, never fences; a
/// backtick opener's info string may not contain a backtick; only a bare run
/// of the opener's marker char, at least as long, closes (so an info-string
/// line like ```` ```rust ```` is content, not a closer).
#[derive(Clone, Copy, Default)]
pub struct FenceTracker {
    open: Option<(char, usize)>,
}

impl FenceTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, line: &str) {
        let line = line.trim_end_matches(['\r', '\n']);
        let spaces = line.len() - line.trim_start_matches(' ').len();
        if spaces > 3 {
            return;
        }
        let trimmed = &line[spaces..];
        let Some((marker, len)) = fence_run(trimmed) else {
            return;
        };
        match self.open {
            // Marker chars are ASCII, so `len` is also the byte index of the
            // run's end. A closer allows only spaces/tabs after the run.
            Some((open_marker, open_len))
                if marker == open_marker
                    && len >= open_len
                    && trimmed[len..]
                        .trim_matches(|c| c == ' ' || c == '\t')
                        .is_empty() =>
            {
                self.open = None;
            }
            None if marker != '`' || !trimmed[len..].contains('`') => {
                self.open = Some((marker, len));
            }
            Some(_) | None => {}
        }
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// The unclosed fence's marker char and run length, to append a closer.
    pub fn open_fence(&self) -> Option<(char, usize)> {
        self.open
    }
}
