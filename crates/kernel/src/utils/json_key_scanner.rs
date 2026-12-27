//! Incremental JSON key scanner for streaming tool-call arguments.
//!
//! This is a streaming JSON tokenizer, not a validating parser — it only
//! tracks enough state to tell key strings from everything else. Keys at
//! any depth count (degenerate model output repeats `"keyN":false`
//! regardless of nesting). String values are skipped (they may contain
//! arbitrary text, including JSON-looking content), so legitimately writing
//! a big JSON file never trips the cap. Structural characters are ASCII, so
//! byte-level scanning is UTF-8 safe; multibyte bytes are never structural
//! and are ignored.

/// Incremental scanner counting JSON keys in a streamed JSON text.
#[derive(Debug, Default)]
pub struct JsonKeyScanner {
    in_string: bool,
    escape: bool,
    /// A string just closed: the next non-whitespace char may be `:`.
    expect_colon: bool,
    keys: usize,
}

impl JsonKeyScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one chunk of the JSON text (e.g. one tool-call argument delta).
    /// Returns true once the key count exceeds `cap`.
    pub fn process(&mut self, bytes: &[u8], cap: usize) -> bool {
        for &b in bytes {
            if self.in_string {
                if self.escape {
                    self.escape = false;
                } else if b == b'\\' {
                    self.escape = true;
                } else if b == b'"' {
                    self.in_string = false;
                    self.expect_colon = true;
                }
                continue;
            }
            // Bytes >= 0x80 are never structural: they belong to a multibyte
            // char (e.g. a full-width space between tokens) and must not
            // disturb the key-detection state.
            if b >= 0x80 {
                continue;
            }
            match b {
                b'"' => self.in_string = true,
                b':' if self.expect_colon => {
                    self.expect_colon = false;
                    self.keys += 1;
                    if self.keys > cap {
                        return true;
                    }
                }
                _ if b.is_ascii_whitespace() => {}
                _ => self.expect_colon = false,
            }
        }
        false
    }

    /// Keys counted so far.
    pub fn key_count(&self) -> usize {
        self.keys
    }
}

#[cfg(test)]
#[path = "json_key_scanner_test.rs"]
mod tests;
