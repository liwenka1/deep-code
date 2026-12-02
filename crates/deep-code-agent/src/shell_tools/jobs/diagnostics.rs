//! A bounded index of likely diagnostics, independent of the spill file and ring tail.

use std::sync::LazyLock;

use regex::bytes::Regex;

const MAX_LINES: usize = 4;
const PREFIX_BYTES: usize = 256;

// Common compiler and test-runner lines. Match the diagnostic itself so passing
// tests named "error_handler" and totals such as "0 failed" don't fill the index.
static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ix-u) ^\s*(?:\x1b\[[0-9;]*m)*(?: (?:---\s+)?fail(?:ed)?\b | traceback\s+\(most\s+recent | panic: )
        | (?:fatal\s+)?error(?:\[[a-z0-9]+\]|\s+[a-z]+[0-9]+)?:
        | \bassertionerror\b | \bpanicked\s+at\b | \.\.\.\s+failed\s*$")
        .expect("diagnostic line pattern")
});

pub(crate) fn is_diagnostic(line: &str) -> bool {
    DIAGNOSTIC.is_match(line.as_bytes())
}

#[derive(Debug, Default)]
pub(super) struct DiagnosticLines {
    prefix: Vec<u8>,
    line_start: usize,
    line_number: usize,
    // Original start byte and the numbered excerpt.
    found: Vec<(usize, String)>,
}

impl DiagnosticLines {
    pub(super) fn push(&mut self, bytes: &[u8], mut offset: usize) {
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            if self.found.len() == MAX_LINES {
                return;
            }
            self.prefix
                .extend_from_slice(&part[..part.len().min(PREFIX_BYTES - self.prefix.len())]);
            offset += part.len();
            if part.ends_with(b"\n") {
                self.finish_line(offset);
            }
        }
    }

    pub(super) fn finish_line(&mut self, end: usize) {
        if self.prefix.is_empty() {
            return;
        }
        self.line_number += 1;
        if DIAGNOSTIC.is_match(&self.prefix) {
            let text = String::from_utf8_lossy(&self.prefix);
            let prefix_end = self.line_start + self.prefix.len();
            let ellipsis = if prefix_end < end { "…" } else { "" };
            self.found.push((
                self.line_start,
                format!("{} | {}{ellipsis}\n", self.line_number, text.trim_end()),
            ));
        }
        self.line_start = end;
        self.prefix.clear();
    }

    pub(super) fn omitted_excerpt(&self, before: usize, mut room: usize) -> String {
        let mut excerpt = String::new();
        for (start, line) in &self.found {
            let chars = line.chars().count();
            if *start >= before || chars > room {
                break;
            }
            excerpt.push_str(line);
            room -= chars;
        }
        excerpt
    }
}
