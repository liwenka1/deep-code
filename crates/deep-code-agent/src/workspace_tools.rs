use async_trait::async_trait;
use ignore::WalkBuilder;
use regex::RegexBuilder;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;

use crate::tool::{Tool, ToolCx, ToolError, ToolOutput, ToolRegistry, run_blocking};
#[cfg(test)]
use crate::workspace_policy::WorkspaceRoots;
use crate::workspace_policy::{WorkspacePolicy, contains_symlink, invalid, json_string};

const DEFAULT_READ_LINES: usize = 200;
const MAX_READ_LINES: usize = 500;
const TEXT_READ_PAGE_BYTES: usize = 64 * 1024;
/// Chars held back from [`crate::runtime::tool_result::TOOL_OUTPUT_BUDGET`] for
/// `read_file`'s wrapper fields (path, counts, flags) so the line array plus the
/// wrapper together stay under the budget the runtime enforces on every result.
const READ_WRAPPER_RESERVE: usize = 1_024;
/// Same idea for `grep_files`, whose wrapper is larger: the pattern, four skipped
/// counts, up to four capped skipped-path lists and a note ride alongside the
/// matches, so more is reserved than for a plain read.
const GREP_WRAPPER_RESERVE: usize = 2_048;
/// Whole-file cap for searches and mutation previews. Text reads instead
/// use bounded byte pages and can continue through larger source files.
pub(crate) const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const DEFAULT_GREP_RESULTS: usize = 100;
const MAX_GREP_RESULTS: usize = 500;
const DEFAULT_CONTEXT_LINES: usize = 2;
/// Cap on each skipped-path list in grep results: enough to act on, small
/// enough that a tree full of oversized artifacts cannot flood the output.
const SKIPPED_PATHS_LISTED: usize = 10;
/// Cap on entries returned by `list_dir`. A directory with tens of thousands of
/// direct children (a flat cache, a `node_modules/.bin`, a data dump) would
/// otherwise cost one `metadata()` stat per entry and bury the model's context
/// under a JSON array it cannot use. The window is alphabetical and the result
/// says how many were elided so the caller can narrow the path.
const MAX_LIST_ENTRIES: usize = 1000;

/// The size cap in MiB, for prose. The compile-time assert keeps the division
/// exact: a cap that stops being a MiB multiple would otherwise truncate into
/// understating the limit.
pub(crate) const MAX_FILE_MIB: u64 = {
    assert!(MAX_FILE_BYTES.is_multiple_of(1024 * 1024));
    MAX_FILE_BYTES / (1024 * 1024)
};

#[derive(Debug, Clone)]
pub struct WorkspaceTools {
    root: WorkspacePolicy,
}

impl WorkspaceTools {
    /// Test convenience: own-policy construction. Production launches build
    /// ONE shared policy and use [`Self::with_policy`].
    #[cfg(test)]
    pub fn new(roots: impl Into<WorkspaceRoots>) -> Result<Self, ToolError> {
        Ok(Self::with_policy(WorkspacePolicy::new(roots)?))
    }

    /// Build on an existing (shared) boundary policy — see
    /// [`crate::shell_tools::ShellTools::with_policy`] for why launches share
    /// one policy across tool groups.
    pub(crate) fn with_policy(root: WorkspacePolicy) -> Self {
        Self { root }
    }

    pub fn into_registry(self) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        registry
            .register(ReadFileTool::new(self.root.clone()))
            .expect("built-in workspace tool names must be unique");
        registry
            .register(ListDirTool::new(self.root.clone()))
            .expect("built-in workspace tool names must be unique");
        registry
            .register(GrepFilesTool::new(self.root.clone()))
            .expect("built-in workspace tool names must be unique");
        registry
            .register(WriteFileTool::new(self.root.clone()))
            .expect("built-in workspace tool names must be unique");
        registry
            .register(ApplyPatchTool::new(self.root))
            .expect("built-in workspace tool names must be unique");
        registry
    }
}

/// Test convenience wrapper over [`workspace_tool_registry_from`].
#[cfg(test)]
pub fn workspace_tool_registry(
    roots: impl Into<WorkspaceRoots>,
) -> Result<ToolRegistry, ToolError> {
    Ok(WorkspaceTools::new(roots)?.into_registry())
}

/// Registry from a shared boundary policy (see [`WorkspaceTools::with_policy`]).
pub(crate) fn workspace_tool_registry_from(policy: WorkspacePolicy) -> ToolRegistry {
    WorkspaceTools::with_policy(policy).into_registry()
}

#[derive(Debug, Clone)]
struct ReadFileTool {
    root: WorkspacePolicy,
}

impl ReadFileTool {
    const NAME: &'static str = "read_file";

    fn new(root: WorkspacePolicy) -> Self {
        Self { root }
    }

    fn read_sync(
        &self,
        params: ReadFileParams,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        use crate::content::Content;
        use crate::image::{ImageFormat, MAX_TOOL_IMAGE_BYTES, snapshot_bytes};
        use std::io::{Read, Seek, SeekFrom};

        if cancel.is_cancelled() {
            return Err(ToolError::exec_failed(Self::NAME, "read cancelled"));
        }
        let start_line = params.start_line.unwrap_or(1);
        if start_line == 0 {
            return Err(invalid(Self::NAME, "start_line must be greater than 0"));
        }
        if params.start_byte.is_some() && params.start_line.is_some() {
            return Err(invalid(
                Self::NAME,
                "use start_byte or start_line, not both",
            ));
        }
        let handle = self.root.open_existing(&params.path, Self::NAME)?;
        let path = handle.path().to_path_buf();
        let display = self.root.relative_display(&path);
        let mut file = handle.open_read().map_err(|error| {
            ToolError::exec_failed(Self::NAME, format!("{display} could not be read: {error}"))
        })?;
        let metadata = file
            .metadata()
            .map_err(|error| ToolError::exec_failed(Self::NAME, error.to_string()))?;
        if !metadata.is_file() {
            return Err(invalid(Self::NAME, "path is not a file"));
        }
        let mut header = [0u8; 16];
        let header_bytes = file
            .read(&mut header)
            .map_err(|error| ToolError::exec_failed(Self::NAME, error.to_string()))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|error| ToolError::exec_failed(Self::NAME, error.to_string()))?;
        if ImageFormat::sniff(&header[..header_bytes]).is_some() {
            if params.start_line.is_some()
                || params.max_lines.is_some()
                || params.start_byte.is_some()
            {
                return Err(invalid(
                    Self::NAME,
                    "image reads do not accept text pagination parameters",
                ));
            }
            let mut bytes = Vec::new();
            file.take(MAX_TOOL_IMAGE_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|error| ToolError::exec_failed(Self::NAME, error.to_string()))?;
            if bytes.len() as u64 > MAX_TOOL_IMAGE_BYTES {
                return Err(invalid(
                    Self::NAME,
                    "an image read by a tool exceeds 32 MiB",
                ));
            }
            if cancel.is_cancelled() {
                return Err(ToolError::exec_failed(Self::NAME, "read cancelled"));
            }
            let asset = snapshot_bytes(self.root.root(), &bytes)
                .map_err(|error| ToolError::exec_failed(Self::NAME, error.to_string()))?;
            let mut content = Content::from_text(format!(
                "Image read from {display}; immutable observation {asset}\n"
            ));
            content.push_image(asset);
            return Ok(ToolOutput::observations(content));
        }

        Self::read_text_page(file, &display, metadata.len(), params, cancel)
    }

    fn read_text_page<R: std::io::Read + std::io::Seek>(
        file: R,
        display: &str,
        metadata_bytes: u64,
        params: ReadFileParams,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        use std::io::{BufRead, Read, Seek, SeekFrom};

        let start_line = params.start_line.unwrap_or(1);
        let max_lines = params
            .max_lines
            .unwrap_or(DEFAULT_READ_LINES)
            .clamp(1, MAX_READ_LINES);
        let mut reader = std::io::BufReader::new(file);
        let mut start_byte = params.start_byte.unwrap_or(0);
        if params.start_byte.is_some() {
            reader
                .seek(SeekFrom::Start(start_byte))
                .map_err(|error| ToolError::exec_failed(Self::NAME, error.to_string()))?;
        } else {
            // Skip lines without allocating them, even for very large logs.
            let mut skipped = 0usize;
            while skipped < start_line - 1 {
                if cancel.is_cancelled() {
                    return Err(ToolError::exec_failed(Self::NAME, "read cancelled"));
                }
                let buffer = reader
                    .fill_buf()
                    .map_err(|error| ToolError::exec_failed(Self::NAME, error.to_string()))?;
                if buffer.is_empty() {
                    break;
                }
                let newline = buffer.iter().position(|byte| *byte == b'\n');
                let count = newline.map_or(buffer.len(), |at| at + 1);
                reader.consume(count);
                start_byte += count as u64;
                if newline.is_some() {
                    skipped += 1;
                }
            }
        }
        // The bound is on each observation, not on the source file size.
        let mut bytes = Vec::new();
        reader
            .by_ref()
            .take(TEXT_READ_PAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| ToolError::exec_failed(Self::NAME, error.to_string()))?;
        if cancel.is_cancelled() {
            return Err(ToolError::exec_failed(Self::NAME, "read cancelled"));
        }
        // The extra byte is lookahead. File metadata is only advisory: procfs
        // may report zero and sysfs may report a page regardless of readable data.
        let reached_eof = bytes.len() <= TEXT_READ_PAGE_BYTES;
        let available = bytes.len().min(TEXT_READ_PAGE_BYTES);
        let contents = match std::str::from_utf8(&bytes[..available]) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() && !reached_eof => {
                std::str::from_utf8(&bytes[..error.valid_up_to()])
                    .map_err(|error| ToolError::exec_failed(Self::NAME, error.to_string()))?
            }
            Err(error) => {
                return Err(ToolError::exec_failed(
                    Self::NAME,
                    format!("{display} is not valid UTF-8 at this position: {error}"),
                ));
            }
        };
        let line_budget = crate::runtime::tool_result::TOOL_OUTPUT_BUDGET
            .saturating_sub(READ_WRAPPER_RESERVE + json!(display).to_string().chars().count());
        if line_budget < 64 {
            return Err(invalid(
                Self::NAME,
                "path metadata exceeds the text page budget",
            ));
        }
        let mut selected = Vec::new();
        let mut used = 0usize;
        let mut consumed = 0usize;
        let mut partial_line = false;
        for (index, raw) in contents.split_inclusive('\n').take(max_lines).enumerate() {
            let line = match raw.strip_suffix('\n') {
                Some(line) => line.strip_suffix('\r').unwrap_or(line),
                None => raw,
            };
            let line_number = params.start_byte.is_none().then_some(start_line + index);
            let element = json!({"line": line_number, "text": line});
            let cost = element.to_string().chars().count() + 1;
            if used + cost > line_budget {
                if !selected.is_empty() {
                    break;
                }
                let boundaries: Vec<_> = std::iter::once(0)
                    .chain(line.char_indices().map(|(at, ch)| at + ch.len_utf8()))
                    .collect();
                let (mut low, mut high) = (0, boundaries.len() - 1);
                while low < high {
                    let middle = low + (high - low).div_ceil(2);
                    let element = json!({"line": line_number, "text": &line[..boundaries[middle]]});
                    if element.to_string().chars().count() < line_budget {
                        low = middle;
                    } else {
                        high = middle - 1;
                    }
                }
                let end = boundaries[low];
                if end == 0 {
                    return Err(invalid(
                        Self::NAME,
                        "text page cannot make progress within its budget",
                    ));
                }
                selected.push(json!({"line": line_number, "text": &line[..end]}));
                consumed += end;
                partial_line = true;
                break;
            }
            used += cost;
            consumed += raw.len();
            partial_line = !raw.ends_with('\n') && (consumed < bytes.len() || !reached_eof);
            selected.push(element);
        }
        let next_byte = start_byte + consumed as u64;
        let truncated = consumed < bytes.len() || !reached_eof;
        let next_start_line = (truncated && params.start_byte.is_none() && !partial_line)
            .then_some(start_line + selected.len());
        let total_lines = (start_byte == 0 && reached_eof).then(|| contents.lines().count());
        // A seek beyond EOF cannot establish the source's total length.
        let total_bytes = (reached_eof
            && (params.start_byte.is_none() || start_byte == 0 || !bytes.is_empty()))
        .then_some(start_byte + bytes.len() as u64);
        let sha256 = if start_byte == 0 && reached_eof {
            Some(crate::workspace_policy::content_hash(&bytes))
        } else if params.include_sha256 {
            reader
                .rewind()
                .map_err(|e| ToolError::exec_failed(Self::NAME, e.to_string()))?;
            Some(
                crate::workspace_policy::hash_reader(&mut reader, || cancel.is_cancelled())
                    .map_err(|e| ToolError::exec_failed(Self::NAME, e.to_string()))?,
            )
        } else {
            None
        };
        Ok(ToolOutput::text(json!({
            "sha256": sha256, "path": display, "metadata_bytes": metadata_bytes, "total_bytes": total_bytes, "total_lines": total_lines,
            "start_line": params.start_byte.is_none().then_some(start_line), "start_byte": start_byte,
            "max_lines": max_lines, "returned_lines": selected.len(), "returned_bytes": consumed,
            "truncated": truncated, "partial_line": partial_line,
            "next_start_line": next_start_line, "next_start_byte": truncated.then_some(next_byte),
            "lines": selected,
        }).to_string()))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadFileParams {
    /// Request a whole-file digest for a guarded overwrite of a larger text file.
    #[serde(default)]
    include_sha256: bool,
    /// Workspace-relative file path (absolute allowed only inside a granted root)
    path: String,
    /// 1-based line number, default 1; mutually exclusive with start_byte
    start_line: Option<usize>,
    /// UTF-8 byte cursor returned by a previous read, including partial lines
    start_byte: Option<u64>,
    /// Maximum lines to return, default 200, max 500
    max_lines: Option<usize>,
}

#[async_trait]
impl Tool for ReadFileTool {
    type Params = ReadFileParams;

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Read workspace text or an image. Text uses bounded pages with next_start_byte for exact continuation, even for large files or long lines. Continuation uses actual EOF; metadata_bytes is advisory and total_bytes is null until known. Images return actual visual observations; text pagination parameters do not apply to images."
    }

    async fn run(&self, params: ReadFileParams, cx: &ToolCx) -> Result<ToolOutput, ToolError> {
        let this = self.clone();
        let cancel = cx.cancel_token().clone();
        run_blocking(Self::NAME, move || this.read_sync(params, &cancel)).await
    }
}

#[derive(Debug, Clone)]
struct ListDirTool {
    root: WorkspacePolicy,
}

impl ListDirTool {
    const NAME: &'static str = "list_dir";

    fn new(root: WorkspacePolicy) -> Self {
        Self { root }
    }

    fn list_sync(&self, params: ListDirParams) -> Result<ToolOutput, ToolError> {
        let path_arg = params.path.as_deref().unwrap_or(".");
        let (path, directory) = self.root.open_existing_dir(path_arg, Self::NAME)?;
        // Keep only the alphabetically first window while streaming readdir.
        // The old collect-and-sort path held every child in memory before
        // applying the output cap, so a flat cache could still exhaust the
        // process. The bounded map makes memory proportional to the response
        // limit while the counter preserves the true total for the caller.
        let mut total = 0;
        let mut keyed: BTreeMap<std::ffi::OsString, cap_std::fs::DirEntry> = BTreeMap::new();
        for entry in directory.entries().map_err(|error| {
            ToolError::exec_failed(
                Self::NAME,
                format!(
                    "failed to list {}: {error}",
                    self.root.relative_display(&path)
                ),
            )
        })? {
            let entry = entry.map_err(|error| {
                ToolError::exec_failed(
                    Self::NAME,
                    format!("failed to read directory entry: {error}"),
                )
            })?;
            total += 1;
            let name = entry.file_name();
            if keyed.len() < MAX_LIST_ENTRIES {
                keyed.insert(name, entry);
            } else if keyed
                .keys()
                .next_back()
                .is_some_and(|last| name.as_os_str() < last.as_os_str())
            {
                let _ = keyed.pop_last();
                keyed.insert(name, entry);
            }
        }
        let keyed: Vec<(std::ffi::OsString, cap_std::fs::DirEntry)> = keyed.into_iter().collect();
        let truncated = total > MAX_LIST_ENTRIES;
        let entries = keyed
            .iter()
            .map(|(_, entry)| {
                let file_type = entry.file_type().map_err(|error| {
                    ToolError::exec_failed(
                        Self::NAME,
                        format!("failed to read entry type: {error}"),
                    )
                })?;
                let kind = if file_type.is_dir() {
                    "directory"
                } else if file_type.is_file() {
                    "file"
                } else if file_type.is_symlink() {
                    "symlink"
                } else {
                    "other"
                };
                let metadata = if file_type.is_file() {
                    directory
                        .symlink_metadata(entry.file_name())
                        .ok()
                        .filter(|metadata| metadata.is_file())
                } else {
                    None
                };
                let entry_path = path.join(entry.file_name());
                Ok(json!({
                    "name": entry.file_name().to_string_lossy(),
                    "path": self.root.relative_display(&entry_path),
                    "kind": kind,
                    "size_bytes": metadata.as_ref().map(|metadata| metadata.len()),
                }))
            })
            .collect::<Result<Vec<_>, ToolError>>()?;
        let mut result = json!({
            "path": self.root.relative_display(&path),
            "entries": entries,
        });
        if truncated {
            result["total_entries"] = json!(total);
            result["truncated"] = json!(true);
            result["note"] = json!(format!(
                "directory has {total} entries; showing the first {MAX_LIST_ENTRIES} by name — \
                 narrow with a subdirectory path or grep_files"
            ));
        }
        Ok(ToolOutput::text(json_string(result)))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListDirParams {
    /// Workspace-relative directory path, default . (absolute allowed only inside a granted root)
    path: Option<String>,
}

#[async_trait]
impl Tool for ListDirTool {
    type Params = ListDirParams;

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "List a workspace directory (non-recursive) with structured entries. At most 1000 entries \
         are returned, alphabetically; if the directory holds more, the result carries \
         total_entries and truncated:true — narrow with a subdirectory path or grep_files."
    }

    async fn run(&self, params: ListDirParams, _cx: &ToolCx) -> Result<ToolOutput, ToolError> {
        let this = self.clone();
        run_blocking(Self::NAME, move || this.list_sync(params)).await
    }
}

#[derive(Debug, Clone)]
struct GrepFilesTool {
    root: WorkspacePolicy,
}

impl GrepFilesTool {
    const NAME: &'static str = "grep_files";

    fn new(root: WorkspacePolicy) -> Self {
        Self { root }
    }

    fn grep_sync(
        &self,
        params: GrepFilesParams,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let pattern = params.pattern.as_str();
        let path_arg = params.path.as_deref().unwrap_or(".");
        let context_lines = params.context_lines.unwrap_or(DEFAULT_CONTEXT_LINES);
        let case_insensitive = params.case_insensitive.unwrap_or(false);
        let max_results = params
            .max_results
            .unwrap_or(DEFAULT_GREP_RESULTS)
            .clamp(1, MAX_GREP_RESULTS);
        let regex = RegexBuilder::new(pattern)
            .case_insensitive(case_insensitive)
            .build()
            .map_err(|error| invalid(Self::NAME, format!("invalid regex pattern: {error}")))?;
        let search_path = self.root.resolve_existing(path_arg, Self::NAME)?;
        // The walk starts inside one granted root and never follows a link, so
        // every file it yields is a canonical path under that root. Open the
        // root once per call: the per-file open used to canonicalize and
        // re-open it, which is two extra syscalls per path component on a walk
        // that can visit tens of thousands of files.
        let (walk_root, _) = self.root.root_relative(&search_path, Self::NAME)?;
        let walk_root_dir = crate::pinned_dir::open_canonical(&walk_root).map_err(|error| {
            ToolError::exec_failed(
                Self::NAME,
                format!(
                    "failed to open workspace root {}: {error}",
                    walk_root.display()
                ),
            )
        })?;
        let mut files_searched = 0usize;
        // Refusals are counted, not silently dropped: a file this loop refuses
        // to search is a place a match may be hiding, and "0 matches" without
        // the counts reads as "searched everything, found nothing". Four
        // ledgers, split by what the caller would DO about each — one bucket
        // holding four unrelated causes is a list of actionless action items:
        //
        // * oversized — over the size cap, greppable by other means
        // * binary — not UTF-8, so no regex over text was ever going to match
        // * symlink — refused by the boundary, not by a coverage limit
        // * unreadable — a genuine IO failure, incl. a directory the walk
        //   could not open, which takes its whole subtree with it
        //
        // Paths are listed (capped) so the caller can actually go look.
        //
        // One deliberate non-ledger: `standard_filters` exclusions (hidden
        // files, .gitignore/.ignore/.git/info/exclude, the global excludes
        // file, and ignore files in ancestors ABOVE the workspace). These are
        // the LARGEST class of unsearched files by far, and counting them per
        // call would drown the real refusals in thousands of `target/`
        // entries — so they are declared once, in `description()`, where the
        // caller learns the rule instead of re-reading a census.
        let mut skipped_oversized = 0usize;
        let mut skipped_oversized_paths: Vec<String> = Vec::new();
        let mut skipped_binary = 0usize;
        let mut skipped_binary_paths: Vec<String> = Vec::new();
        let mut skipped_symlinks = 0usize;
        let mut skipped_symlink_paths: Vec<String> = Vec::new();
        let mut skipped_unreadable = 0usize;
        let mut skipped_unreadable_paths: Vec<String> = Vec::new();
        // A directory the walk could not open hides an unknown number of files
        // beneath it, so every count above becomes a floor rather than a
        // census — the same caveat truncation carries, from a different cause.
        let mut subtree_lost = false;
        // Set if the walk stopped on the turn's cancel token. Without it a
        // cancelled grep returns a partial result that `truncated: false` reads
        // as a complete search — and the batch loop records that result before
        // it acts on the cancel (see `tool_result::process_tool_batch`), so a
        // later turn reading it from the session would trust "searched
        // everything, found only these". This is the same census lie the
        // skipped_* ledgers above exist to prevent, so it gets the same honesty.
        let mut cancelled = false;
        let mut matches = Vec::new();
        // Bytes the serialized `matches` array has spent so far, against a budget
        // derived from the runtime's per-result ceiling. 100 matches with context
        // ran to ~50k chars, which the runtime cut to 12k — so the model saw ~14
        // of them while `truncated` (keyed only on `max_results`) claimed a
        // complete search. Cap by size too, and set `truncated` when the cap
        // stops the walk. `GREP_WRAPPER_RESERVE` leaves room for the counts,
        // skipped-path lists and note that ride alongside.
        let match_budget =
            crate::runtime::tool_result::TOOL_OUTPUT_BUDGET.saturating_sub(GREP_WRAPPER_RESERVE);
        let mut matches_bytes = 0usize;
        let mut size_capped = false;
        // Boundary snapshot taken once: `granted_roots()` locks and clones per
        // call, and this loop visits every file in the tree — per-file calls
        // would be thousands of lock+clone rounds for a boundary that cannot
        // change within one tool call.
        let granted_roots = self.root.granted_roots();

        for entry in WalkBuilder::new(&search_path)
            .standard_filters(true)
            .follow_links(false)
            .build()
        {
            // Cooperative cancellation. This runs on a `spawn_blocking` thread
            // that tokio cannot abort, so without a check a walk over a huge
            // tree — or one whose pattern matches nothing and therefore reads
            // every file to the end — kept a pool thread pinned long after the
            // user pressed Esc. An atomic load per entry is free beside the
            // readdir and file read it guards; on cancel we stop and return the
            // matches gathered so far, MARKED incomplete (see `cancelled` above).
            if cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                // A DIRECTORY the walk could not read (EACCES, a subtree that
                // vanished mid-walk) surfaces here, and dropping it silently
                // discarded everything beneath it — the same "searched
                // everything, found nothing" lie the per-file ledgers exist to
                // prevent, one level up and far larger.
                //
                // But ONLY an IO failure costs coverage. `Walk` yields `Err`
                // for non-fatal problems too — most commonly a glob it could
                // not parse in an ignore file, and `standard_filters(true)`
                // implies `parents(true)`, so that includes ignore files in
                // every ANCESTOR of the search path — after which the walk
                // proceeds and searches everything anyway. Counting those
                // invented a permanent phantom gap that fired on every call in
                // such a workspace: the exact mirror of the lie this ledger
                // exists to prevent, and one that teaches the model to
                // distrust a correct "0 matches". The reported "path" was an
                // ignore file too, possibly outside every granted root, which
                // the note then told the caller to go shell-grep.
                Err(error) => {
                    if !error.is_io() {
                        continue;
                    }
                    subtree_lost = true;
                    skipped_unreadable += 1;
                    push_capped(
                        &mut skipped_unreadable_paths,
                        match ignore_error_path(&error) {
                            Some(path) => self.root.relative_display(path),
                            // No path on the error (a loop, a partial read):
                            // the message is all there is, and it beats silence.
                            None => error.to_string(),
                        },
                    );
                    continue;
                }
            };
            let path = entry.path();
            // From the walker's readdir data — `path.is_file()` would re-stat
            // the full path (following symlinks, at odds with
            // `follow_links(false)`) once per entry; `ListDirTool` already
            // reads the entry the same way. A symlink never counts as a file
            // here, which is where the boundary wants it anyway.
            let Some(file_type) = entry.file_type() else {
                continue;
            };
            // A symlink is refused, and refused ON THE RECORD — this is where
            // `follow_links(false)` surfaces it, before `contains_symlink`
            // below ever sees it, so counting only there caught links in
            // ancestor directories and let a directly-linked file vanish.
            if file_type.is_symlink() {
                skipped_symlinks += 1;
                push_capped(&mut skipped_symlink_paths, self.root.relative_display(path));
                // A refused link may BE a directory, and `follow_links(false)`
                // means the walk never looked inside it — so, exactly as for an
                // unreadable directory, the counts below are a floor and the
                // note has to say so. Only the unreadable cause got that hedge.
                if path.metadata().is_ok_and(|meta| meta.is_dir()) {
                    subtree_lost = true;
                }
                continue;
            }
            if !file_type.is_file() {
                // Directories (the walk descends into them separately) and
                // non-regular files — FIFO, socket, device. Nothing a text
                // regex was ever going to search, and nothing the caller could
                // do about it, so this one stays uncounted on purpose.
                continue;
            }
            match contains_symlink(path, &granted_roots) {
                // Boundary policy rather than a coverage limit — but still a
                // place a match may be hiding, and grep is the ONE tool where
                // the caller cannot tell the difference: `read_file` and
                // `apply_patch` answer a symlinked path with an explicit
                // "symlinks are not allowed", while here it used to be
                // indistinguishable from the file not existing.
                Ok(true) => {
                    skipped_symlinks += 1;
                    push_capped(&mut skipped_symlink_paths, self.root.relative_display(path));
                    continue;
                }
                Ok(false) => {}
                // An lstat that itself failed: fail closed AND on the record.
                Err(_) => {
                    skipped_unreadable += 1;
                    push_capped(
                        &mut skipped_unreadable_paths,
                        self.root.relative_display(path),
                    );
                    continue;
                }
            }
            // The walker's path is only an enumeration hint. Re-open it from
            // the approved root with no-follow capabilities before reading or
            // even trusting its size; otherwise an intermediate directory
            // swapped after the walk could redirect this in-process tool. The
            // root handle was opened once above, and the walk never followed a
            // link, so `path` is canonical under it.
            let safe =
                match self
                    .root
                    .open_existing_beneath(path, &walk_root, &walk_root_dir, Self::NAME)
                {
                    Ok(safe) => safe,
                    Err(_) => {
                        skipped_unreadable += 1;
                        push_capped(
                            &mut skipped_unreadable_paths,
                            self.root.relative_display(path),
                        );
                        continue;
                    }
                };
            let Ok(metadata) = safe.no_follow_metadata() else {
                skipped_unreadable += 1;
                push_capped(
                    &mut skipped_unreadable_paths,
                    self.root.relative_display(path),
                );
                continue;
            };
            if metadata.len() > MAX_FILE_BYTES {
                skipped_oversized += 1;
                push_capped(
                    &mut skipped_oversized_paths,
                    self.root.relative_display(path),
                );
                continue;
            }
            let contents = match safe.read_to_string() {
                Ok(contents) => contents,
                // `InvalidData` is "not UTF-8" — a PNG, not a permission
                // problem. Filed together they produced an unanswerable list:
                // any repo with non-ignored images reported a dozen
                // "unreadable" files on every call, each one an action item
                // the caller cannot triage and none of which a text regex was
                // ever going to match.
                Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                    skipped_binary += 1;
                    push_capped(&mut skipped_binary_paths, self.root.relative_display(path));
                    continue;
                }
                Err(_) => {
                    skipped_unreadable += 1;
                    push_capped(
                        &mut skipped_unreadable_paths,
                        self.root.relative_display(path),
                    );
                    continue;
                }
            };
            files_searched += 1;
            let lines = contents.lines().collect::<Vec<_>>();
            for (index, line) in lines.iter().enumerate() {
                if !regex.is_match(line) {
                    continue;
                }
                let before_start = index.saturating_sub(context_lines);
                let after_end = index
                    .saturating_add(context_lines)
                    .saturating_add(1)
                    .min(lines.len());
                let entry = json!({
                    "path": self.root.relative_display(path),
                    "line_number": index + 1,
                    "file_lines": lines.len(),
                    "line": line,
                    "context_before": (before_start..index)
                        .map(|line_index| json!({"line": line_index + 1, "text": lines[line_index]}))
                        .collect::<Vec<_>>(),
                    "context_after": ((index + 1)..after_end)
                        .map(|line_index| json!({"line": line_index + 1, "text": lines[line_index]}))
                        .collect::<Vec<_>>(),
                });
                let cost = serde_json::to_string(&entry).map_or(0, |text| text.chars().count()) + 1;
                // Always keep at least one match (the runtime trims a single huge
                // one), but past the budget stop and report it as truncated rather
                // than let the runtime silently drop the tail.
                if !matches.is_empty() && matches_bytes + cost > match_budget {
                    size_capped = true;
                    break;
                }
                matches_bytes += cost;
                matches.push(entry);
                if matches.len() >= max_results {
                    break;
                }
            }
            if size_capped || matches.len() >= max_results {
                break;
            }
        }

        let truncated = size_capped || matches.len() >= max_results;
        let mut result = json!({
            "pattern": pattern,
            "path": self.root.relative_display(&search_path),
            "files_searched": files_searched,
            "skipped_oversized": skipped_oversized,
            "skipped_binary": skipped_binary,
            "skipped_symlinks": skipped_symlinks,
            "skipped_unreadable": skipped_unreadable,
            "truncated": truncated,
            "cancelled": cancelled,
            "matches": matches
        });
        let mut parts = Vec::new();
        for (count, paths, key, phrase) in [
            (
                skipped_oversized,
                skipped_oversized_paths,
                "skipped_oversized_paths",
                format!("{skipped_oversized} file(s) over the {MAX_FILE_MIB} MiB search limit"),
            ),
            (
                skipped_binary,
                skipped_binary_paths,
                "skipped_binary_paths",
                format!("{skipped_binary} non-UTF-8 file(s)"),
            ),
            (
                skipped_symlinks,
                skipped_symlink_paths,
                "skipped_symlink_paths",
                // No comma inside a phrase: the fragments below are joined with
                // ", ", so an internal one made three buckets read as four.
                format!("{skipped_symlinks} symlinked path(s) refused by the workspace boundary"),
            ),
            (
                skipped_unreadable,
                skipped_unreadable_paths,
                "skipped_unreadable_paths",
                format!("{skipped_unreadable} unreadable path(s)"),
            ),
        ] {
            if count == 0 {
                continue;
            }
            let listed = paths.len();
            result[key] = json!(paths);
            parts.push(if listed < count {
                format!("{phrase} (first {listed} listed)")
            } else {
                phrase
            });
        }
        if cancelled {
            // A cancelled walk needs its own note even when nothing was
            // skipped: with empty `parts` the branch below stays silent, and the
            // result would otherwise look like a clean, complete search. Say
            // plainly that it stopped early so a later turn does not trust it.
            let tail = if parts.is_empty() {
                String::new()
            } else {
                format!("; not searched so far: at least {}", parts.join(", "))
            };
            result["note"] = json!(format!(
                "search cancelled before completion — matches are partial and may miss \
                 files not yet reached{tail}"
            ));
        } else if !parts.is_empty() {
            // What was counted is a floor, not a census, whenever the walk did
            // not finish. TWO causes, not one: truncation stops it mid-tree,
            // and a directory it could not open hides an unknown number of
            // files beneath it — the second used to be missing here, so a
            // mode-000 directory holding ten thousand files reported "not
            // searched: 1 unreadable file(s)" with no hedge at all.
            let census = if truncated || subtree_lost {
                "at least "
            } else {
                ""
            };
            // No promise the caller cannot keep: shell grep needs approval in
            // gated contexts, so the paths themselves are the reliable part of
            // this note — enough to report the gap even when no tool can close
            // it. Symlinked paths are the exception the sentence must not
            // over-promise on: the boundary refuses those to every tool.
            result["note"] = json!(format!(
                "not searched: {census}{} — see the skipped_*_paths lists; the shell tool can \
                 grep the non-symlinked ones where approval allows",
                parts.join(", ")
            ));
        } else if truncated {
            // Truncated but nothing was skipped and it was not cancelled: the
            // match set itself hit the count or size cap. There is no pagination,
            // so tell the model to narrow rather than let `truncated: true` sit
            // unexplained.
            result["note"] = json!(
                "results truncated (hit the match count or output-size cap) — narrow the \
                 pattern or search a subdirectory to see the rest"
            );
        }
        // Compact, not pretty: the size budget above is measured in compact
        // chars, so the emitted result must be compact to stay within it.
        Ok(ToolOutput::text(
            serde_json::to_string(&result).unwrap_or_else(|_| "{}".to_string()),
        ))
    }
}

/// Chars of unified diff a write tool carries in its UI `details`. Past this
/// the transcript would be scrolling a rewrite, not showing an edit; the head
/// is kept and the record says it was cut.
const DETAILS_DIFF_MAX_CHARS: usize = 64 * 1024;

/// The UI-facing record of what a write actually did: a unified diff of the
/// file before and after, built from the bytes that were written — so a
/// fuzzy-matched `apply_patch` shows the re-indented text it spliced, not the
/// model's `new` argument, and a CRLF file shows its own line endings. Never
/// sent to the model (`ToolOutput::details`), so its size costs no context.
fn edit_details(display: &str, before: &str, after: &str, new_file: bool) -> serde_json::Value {
    let diff = crate::approval_preview::unified_diff(before, after);
    let (added, removed) = diff
        .lines()
        .fold((0usize, 0usize), |(added, removed), line| {
            match line.as_bytes().first() {
                Some(b'+') => (added + 1, removed),
                Some(b'-') => (added, removed + 1),
                _ => (added, removed),
            }
        });
    let truncated = diff.chars().count() > DETAILS_DIFF_MAX_CHARS;
    let diff: String = if truncated {
        diff.chars().take(DETAILS_DIFF_MAX_CHARS).collect()
    } else {
        diff
    };
    json!({
        "edit": {
            "path": display,
            "diff": diff,
            "added": added,
            "removed": removed,
            "truncated": truncated,
            "new_file": new_file,
        }
    })
}

/// A no-follow write failure, mapped to a message that names the rule.
///
/// A no-follow open refuses a symlinked final component with `ELOOP` (or, on
/// macOS, `EMLINK`), whose stock text is "Too many levels of symbolic links" —
/// for a *single* link. Handed that bare, the model reads a loop it must have
/// built rather than the boundary it just hit, and retries into word salad.
/// This is the same unreadable-errno problem the workspace parent walk grew a
/// diagnosis for; the write leaf gets the matching half.
fn write_failed(tool_name: &str, relative: &str, error: &std::io::Error) -> ToolError {
    let diagnosis = if crate::pinned_dir::is_symlink_refusal(error) {
        " (the final path component is a symlink; symlinks are never written through)"
    } else {
        ""
    };
    ToolError::exec_failed(
        tool_name,
        format!("failed to write {}: {error}{diagnosis}", relative),
    )
}

/// The path an `ignore` walk error is about, dug out of its wrappers.
///
/// `WithDepth` and `WithLineNumber` nest AROUND `WithPath`, so matching only
/// the outermost variant would miss the path on the errors that carry the most
/// context. The recursion is kept for that shape, but note what the only
/// caller does before reaching here: it takes this branch solely when
/// `is_io()` holds, and an IO walk error is built by `Error::from_walkdir` as
/// bare `Io` or `WithPath { Io }`. `WithLineNumber` wraps only `Glob` and
/// `WithDepth` only `Loop`, and both of those answer `is_io() == false`. So on
/// today's call path the nested arms are unreachable — they are defence for a
/// future caller that does not pre-filter, not something the ledger relies on.
fn ignore_error_path(error: &ignore::Error) -> Option<&std::path::Path> {
    match error {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            ignore_error_path(err)
        }
        _ => None,
    }
}

/// Append to a skipped-path list unless it already holds
/// [`SKIPPED_PATHS_LISTED`] entries (the sibling counter keeps the true
/// total; the list is a sample to act on, not the census).
fn push_capped(paths: &mut Vec<String>, path: String) {
    if paths.len() < SKIPPED_PATHS_LISTED {
        paths.push(path);
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GrepFilesParams {
    /// Regex pattern
    pattern: String,
    /// Workspace-relative file or directory, default . (absolute allowed only inside a granted root)
    path: Option<String>,
    /// Context lines before and after each match, default 2
    context_lines: Option<usize>,
    /// Case-insensitive search, default false
    case_insensitive: Option<bool>,
    /// Maximum matches, default 100, max 500
    max_results: Option<usize>,
}

#[async_trait]
impl Tool for GrepFilesTool {
    type Params = GrepFilesParams;

    fn name(&self) -> &str {
        Self::NAME
    }

    /// The exclusions belong in the CONTRACT, not just in the result. The
    /// ledgers in the output cover files the loop refused one at a time, but
    /// the walker's standard filters drop far more before the loop ever sees
    /// them — and those never appear in any count, so a caller reading
    /// "0 matches" has no way to learn that an ignore rule hid the answer.
    /// Saying so here is the only place that gap can be closed.
    ///
    /// So it has to name ALL of `standard_filters(true)`, which is six rules,
    /// not the two the old wording listed: `hidden`, `parents`, `ignore`,
    /// `git_ignore`, `git_global`, `git_exclude`. The three that were missing
    /// are exactly the ones a caller cannot guess. This very repository
    /// excludes `docs/` through `.git/info/exclude` — not hidden, not in any
    /// `.gitignore` — so "is the bot design documented?" answered `0 matches`
    /// against a contract that could not explain it.
    fn description(&self) -> &str {
        "Search UTF-8 workspace files with a regex. Returns structured matches with file, line \
         number, file_lines, and context. To trace callers of a common name, search the defining module path, then any local import alias. A window spanning lines 1..file_lines already shows the whole file. Directory walks skip without counting hidden files and anything \
         excluded by .gitignore/.ignore, .git/info/exclude, the global core.excludesFile, or a \
         .ignore file in any parent directory above the workspace (the git-specific rules need a \
         .git and stop at the nearest repository root, so an ancestor's .gitignore does not \
         apply inside a repo, and none of them apply outside one). Pass a known file as path, \
         including a shell spill log, to search it directly. Files refused individually are reported with their paths in \
         skipped_oversized (over the size limit), skipped_binary (not UTF-8), skipped_symlinks \
         (refused by the workspace boundary), and skipped_unreadable (IO failure; a directory \
         that cannot be opened hides its whole subtree)."
    }

    async fn run(&self, params: GrepFilesParams, cx: &ToolCx) -> Result<ToolOutput, ToolError> {
        let this = self.clone();
        let cancel = cx.cancel_token().clone();
        run_blocking(Self::NAME, move || this.grep_sync(params, &cancel)).await
    }
}

#[derive(Debug, Clone)]
struct WriteFileTool {
    root: WorkspacePolicy,
}

impl WriteFileTool {
    const NAME: &'static str = "write_file";

    fn new(root: WorkspacePolicy) -> Self {
        Self { root }
    }

    fn write_sync(&self, params: WriteFileParams) -> Result<ToolOutput, ToolError> {
        // `prepare_`, not `resolve_`: execution is the one place allowed to
        // create missing parent directories — preview/approval resolve the
        // same path side-effect-free.
        let target = if params.expected_sha256.is_some() {
            self.root.open_existing(&params.path, Self::NAME)?
        } else {
            self.root.prepare_write_target(&params.path, Self::NAME)?
        };
        let path = target.path().to_path_buf();
        // Refuse a FIFO/socket/device/dir destination before opening it: writing
        // to a FIFO blocks the thread until a reader appears, hanging the turn.
        let metadata = match target.no_follow_metadata() {
            Ok(metadata) => Some(metadata),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(write_failed(Self::NAME, &params.path, &e)),
        };
        if let Some(metadata) = &metadata {
            let kind = metadata.file_type();
            if kind.is_symlink() {
                return Err(invalid(
                    Self::NAME,
                    "symlinks in the destination path are not allowed",
                ));
            }
            if !kind.is_file() {
                return Err(invalid(
                    Self::NAME,
                    format!(
                        "{} exists but is not a regular file (a directory, FIFO, socket or device); refusing to touch it",
                        self.root.relative_display(&path)
                    ),
                ));
            }
        }
        let new_file = metadata.is_none();
        let digest = crate::workspace_policy::content_hash(params.content.as_bytes());
        if metadata
            .as_ref()
            .is_some_and(|m| m.len() == params.content.len() as u64)
            && let Ok(mut file) = target.open_read()
            && crate::workspace_policy::hash_reader(&mut file, || false)
                .is_ok_and(|hash| hash == digest)
        {
            // A retry can observe the already achieved state without claiming a write.
            return Ok(ToolOutput::text(json_string(json!({"path":self.root.relative_display(&path), "bytes_written":0, "unchanged":true}))).with_details(json!({"unchanged":true})));
        }
        if !new_file && params.expected_sha256.is_none() {
            return Err(invalid(
                Self::NAME,
                "existing file; read_file and pass its sha256 as expected_sha256, or use apply_patch on a unique excerpt",
            ));
        }
        let before = if new_file {
            Some(String::new())
        } else {
            metadata
                .filter(|m| m.len() <= MAX_FILE_BYTES)
                .and_then(|_| target.read_to_string().ok())
        };
        target
            .replace(params.content.as_bytes(), params.expected_sha256.as_deref())
            .map_err(|error| {
                write_failed(Self::NAME, &self.root.relative_display(&path), &error)
            })?;
        let display = self.root.relative_display(&path);
        let output = ToolOutput::text(json_string(json!({
            "path": display,
            "bytes_written": params.content.len(), "sha256": digest
        })));
        Ok(match before {
            Some(before) => {
                output.with_details(edit_details(&display, &before, &params.content, new_file))
            }
            None => output,
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WriteFileParams {
    /// Required to replace an existing file. Use the sha256 returned by read_file.
    /// Omit only when creating a new file.
    expected_sha256: Option<String>,
    /// Workspace-relative file path (absolute allowed only inside a granted root)
    path: String,
    /// Full file contents
    content: String,
}

#[async_trait]
impl Tool for WriteFileTool {
    type Params = WriteFileParams;

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Create a UTF-8 file, or replace one using its observed expected_sha256. Prefer apply_patch for local edits. Gated by the session's approval \
         policy: it prompts in the default tier and runs unprompted under accept_edits and above."
    }

    fn requires_approval(&self) -> bool {
        true
    }

    async fn run(&self, params: WriteFileParams, _cx: &ToolCx) -> Result<ToolOutput, ToolError> {
        let this = self.clone();
        run_blocking(Self::NAME, move || this.write_sync(params)).await
    }
}

#[derive(Debug, Clone)]
struct ApplyPatchTool {
    root: WorkspacePolicy,
}

impl ApplyPatchTool {
    const NAME: &'static str = "apply_patch";

    fn new(root: WorkspacePolicy) -> Self {
        Self { root }
    }

    fn patch_sync(&self, params: ApplyPatchParams) -> Result<ToolOutput, ToolError> {
        if params.old.is_empty() {
            return Err(invalid(Self::NAME, "old must not be empty"));
        }
        if params.old == params.new {
            return Err(invalid(
                Self::NAME,
                "old and new are identical; no change intended",
            ));
        }
        let target = self.root.open_existing(&params.path, Self::NAME)?;
        let path = target.path().to_path_buf();
        // Reading a FIFO blocks until a writer appears; refuse a non-regular
        // target before `read_to_string` can hang the turn. The capability
        // handle is checked and then reused for the eventual replacement.
        let metadata = target.no_follow_metadata().map_err(|error| {
            ToolError::exec_failed(
                Self::NAME,
                format!(
                    "failed to read metadata for {}: {error}",
                    self.root.relative_display(&path)
                ),
            )
        })?;
        if !metadata.is_file() {
            return Err(invalid(Self::NAME, "path is not a regular file"));
        }
        let contents = target.read_to_string().map_err(|error| {
            // Name the cause, and use the workspace-relative spelling. One
            // `map_err` covered both "the bytes are not UTF-8" and every IO
            // failure, so a permission error came back as "failed to read X as
            // UTF-8: Permission denied" — the same two causes grep splits into
            // separate ledgers, still conflated here. It also reached for
            // `path.display()` while the size check nearby uses
            // `relative_display`, leaking the absolute host path to the model.
            let cause = if error.kind() == std::io::ErrorKind::InvalidData {
                "is not valid UTF-8"
            } else {
                "could not be read"
            };
            ToolError::exec_failed(
                Self::NAME,
                format!("{} {cause}: {error}", self.root.relative_display(&path)),
            )
        })?;
        let display = self.root.relative_display(&path);

        let located = locate_match(&contents, &params.old, &params.new)
            .map_err(|error| invalid(Self::NAME, error.message(&display)))?;

        // The effective replacement text. The indentation-insensitive layer may
        // rewrite `new`'s own indentation to match the file it landed in (see
        // `locate_match`); every other layer replaces `new` verbatim.
        let new_text = located.new_override.as_deref().unwrap_or(&params.new);

        // The model writes `new` with LF (that is how `read_file` showed it), so
        // in a CRLF file splice in the file's own convention — otherwise a
        // successful patch leaves a block of LF-only lines in an otherwise CRLF
        // file and every later diff shows the whole region as changed.
        let replacement = if contents.contains("\r\n") && !new_text.contains('\r') {
            to_crlf(new_text)
        } else {
            new_text.to_string()
        };

        // Splice the matched *original* byte range out and drop `new` in: every
        // byte outside `[start, end)` is preserved verbatim, so CRLF, BOM, and
        // any untouched typographic characters elsewhere in the file survive a
        // fuzzy match unchanged (only the matched region is rewritten).
        let updated = format!(
            "{}{}{}",
            &contents[..located.start],
            replacement,
            &contents[located.end..]
        );
        // The capability handle, not an ambient path, is used here. The window
        // is WIDER, not narrower: the existing file is followed by a read, a
        // fuzzy `locate_match`, and a CRLF pass before this open, all of which
        // a concurrent `job` can outlive. `apply_patch` is the same
        // `ToolKind::WriteFile` as `write_file` and auto-approves under
        // `accept_edits`, so leaving it on the following open made the lock on
        // its twin decorative.
        target
            .replace(
                updated.as_bytes(),
                Some(&crate::workspace_policy::content_hash(contents.as_bytes())),
            )
            .map_err(|error| {
                write_failed(Self::NAME, &self.root.relative_display(&path), &error)
            })?;
        Ok(ToolOutput::text(json_string(json!({
            "path": display,
            "replacements": 1,
            "match": located.kind.label(),
        })))
        .with_details(edit_details(&display, &contents, &updated, false)))
    }
}

/// Which matching layer located the `old` text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchKind {
    /// Byte-for-byte match.
    Exact,
    /// Matched after ignoring each line's leading whitespace (indentation).
    Indent,
    /// Matched after normalizing typographic punctuation (smart quotes,
    /// dashes, non-breaking/wide spaces) to ASCII.
    Punct,
}

impl MatchKind {
    fn label(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Indent => "fuzzy-indent",
            Self::Punct => "fuzzy-punct",
        }
    }

    /// Clause appended to the "matched N places" error so the model knows which
    /// relaxation produced the ambiguity.
    fn ambiguity_qualifier(self) -> &'static str {
        match self {
            Self::Exact => "",
            Self::Indent => " after ignoring indentation",
            Self::Punct => " after normalizing punctuation",
        }
    }
}

/// The located byte range in the ORIGINAL contents plus the layer that found it.
struct Located {
    start: usize,
    end: usize,
    kind: MatchKind,
    /// A rewritten replacement text, when the matching layer had to adjust
    /// `new` before splicing — today only the indentation-insensitive layer,
    /// which re-indents `new` to the file's own indentation. `None` means splice
    /// `new` verbatim.
    new_override: Option<String>,
}

enum MatchError {
    NotFound,
    NonUnique { count: usize, kind: MatchKind },
}

impl MatchError {
    fn message(&self, path: &str) -> String {
        match self {
            Self::NotFound => format!(
                "old text not found in {path} (tried exact, indentation-insensitive, and \
                 punctuation-normalized matching). Recovery: call read_file on \"{path}\" and \
                 copy `old` verbatim from the current contents."
            ),
            Self::NonUnique { count, kind } => format!(
                "old text matched {count} places in {path}{}. Recovery: call read_file on \
                 \"{path}\" and extend `old` with surrounding lines so it is unique.",
                kind.ambiguity_qualifier()
            ),
        }
    }
}

/// Convert lone `\n` to `\r\n`, leaving any existing `\r\n` untouched.
fn to_crlf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// Where `needle` occurs in `haystack`, counting OVERLAPPING occurrences:
/// the number of them, and the offset of the first.
///
/// `str::matches` counts NON-overlapping ones, and that is the wrong question
/// for a uniqueness check. In
///
/// ```text
/// haystack: "x = x\nx = x\nx = x\n"
/// needle:   "x = x\nx = x\n"
/// ```
///
/// two positions match and `matches(..).count()` answers 1, so
/// [`locate_match`] reported a unique `exact` hit and silently rewrote the
/// first of the two — where the tool's own contract ("`old` must occur
/// exactly once") and [`MatchError::NonUnique`] exist to make the caller
/// disambiguate. Repeated line blocks are ordinary in real code (a run of
/// identical assignments, a pair of blank lines, two `}` closers), so this is
/// not a corner the contract can afford to lose.
///
/// Read by every layer, not just the exact one: the indentation and
/// punctuation layers ask the same question of their normalized text, and a
/// second spelling of "how many places is this" is how the two would drift.
///
/// Linear in `haystack` overall despite the loop: each step advances past at
/// least one character, and the bytes a `find` scans before the next hit are
/// bytes no later `find` re-scans.
fn overlapping_matches(haystack: &str, needle: &str) -> (usize, Option<usize>) {
    if needle.is_empty() {
        return (0, None);
    }
    let mut count = 0usize;
    let mut first = None;
    let mut from = 0usize;
    while let Some(offset) = haystack[from..].find(needle) {
        let at = from + offset;
        if first.is_none() {
            first = Some(at);
        }
        count += 1;
        // One CHARACTER on, not one match on: an occurrence that starts inside
        // the previous one is exactly what this function exists to see.
        from = at + haystack[at..].chars().next().map_or(1, char::len_utf8);
        if from >= haystack.len() {
            break;
        }
    }
    (count, first)
}

/// Locate `old` in `contents` through a cascade of increasingly tolerant
/// layers — exact, then indentation-insensitive, then punctuation-normalized —
/// each requiring a UNIQUE match. Returns the range in the original bytes.
///
/// `new` is read by one rule only ([`realign_partial_indent`]): whether an
/// exact match that landed partway through a line's indentation may be spliced
/// where it sits. Nothing else here looks at the replacement text.
fn locate_match(contents: &str, old: &str, new: &str) -> Result<Located, MatchError> {
    // 1. Exact.
    match overlapping_matches(contents, old) {
        (1, Some(found)) => {
            return Ok(Located {
                start: realign_partial_indent(contents, found, old, new),
                end: found + old.len(),
                kind: MatchKind::Exact,
                new_override: None,
            });
        }
        (count, _) if count > 1 => {
            return Err(MatchError::NonUnique {
                count,
                kind: MatchKind::Exact,
            });
        }
        _ => {}
    }

    // 1b. CRLF: `read_file` splits with `str::lines`, which drops the `\r`, so
    // the model faithfully copies LF-only text out of a CRLF file and then no
    // layer here can ever match it — exact sees `\n` vs `\r\n`, the indentation
    // layer only strips *leading* whitespace, and punctuation folding does not
    // touch `\r`. The failure told the model to "copy `old` verbatim from
    // read_file", which is exactly what it had just done: an unrecoverable retry
    // loop on every multi-line edit in a CRLF repo. Re-matching with the needle
    // converted to the file's own line ending keeps the range in original
    // coordinates, so the surrounding CRLF is preserved rather than normalized.
    if contents.contains("\r\n") && !old.contains('\r') && old.contains('\n') {
        let crlf_old = to_crlf(old);
        match overlapping_matches(contents, &crlf_old) {
            (1, Some(found)) => {
                return Ok(Located {
                    start: realign_partial_indent(contents, found, &crlf_old, new),
                    end: found + crlf_old.len(),
                    kind: MatchKind::Exact,
                    new_override: None,
                });
            }
            (count, _) if count > 1 => {
                return Err(MatchError::NonUnique {
                    count,
                    kind: MatchKind::Exact,
                });
            }
            _ => {}
        }
    }

    // 2. Indentation-insensitive: strip each line's leading whitespace on both
    //    sides, then require a unique match. The matched region is only accepted
    //    when the file is `old` shifted right by ONE consistent whitespace prefix
    //    (see `uniform_indent_shift`); `new` is then re-indented by that same
    //    prefix so it adopts the file's indentation. Splicing `new` verbatim
    //    instead — the old behaviour — silently mis-indented code and reported
    //    success: a tab-indented file patched with a space-indented `old`/`new`
    //    came out with the block dedented (TabError), and a stepped `old` against
    //    a flat file moved statements across scope. Those are exactly the cases
    //    with no single consistent shift, so they now fall through to a NotFound
    //    the model can recover from, rather than a corrupt file.
    let (hay_indent, indent_map) = strip_leading_ws_with_map(contents);
    let needle_indent = strip_leading_ws_with_map(old).0;
    match unique_range(contents, &hay_indent, &indent_map, &needle_indent) {
        Ok((start, end)) => {
            let region_start = expand_to_line_start(contents, start);
            return Ok(Located {
                start: region_start,
                end,
                kind: MatchKind::Indent,
                // Anchor `new` to the file's indentation at the match site rather
                // than splicing it verbatim. `new` verbatim discarded the file's
                // indentation and used its own, which — when they differ in width
                // OR in tabs-vs-spaces — dedented the block relative to its
                // unchanged neighbours: in Python it moved a statement out of the
                // enclosing block (TabError / wrong scope), reported as success.
                new_override: Some(reindent_to_file(
                    new,
                    leading_indent(&contents[region_start..end]),
                )),
            });
        }
        Err(Some(count)) => {
            return Err(MatchError::NonUnique {
                count,
                kind: MatchKind::Indent,
            });
        }
        Err(None) => {}
    }

    // 3. Punctuation-normalized: fold smart quotes / dashes / exotic spaces to
    //    ASCII on both sides, then require a unique match.
    let (hay_punct, punct_map) = normalize_punct_with_map(contents);
    let needle_punct = normalize_punct_with_map(old).0;
    match unique_range(contents, &hay_punct, &punct_map, &needle_punct) {
        Ok((start, end)) => Ok(Located {
            start,
            end,
            kind: MatchKind::Punct,
            new_override: None,
        }),
        Err(Some(count)) => Err(MatchError::NonUnique {
            count,
            kind: MatchKind::Punct,
        }),
        Err(None) => Err(MatchError::NotFound),
    }
}

/// Re-indent `new` so its block sits at the file's indentation `file_base`,
/// preserving `new`'s own internal structure.
///
/// The block is anchored on `new`'s FIRST non-blank line: that line adopts
/// `file_base`, and every other line keeps its indentation *relative* to that
/// first line. So a `new` written with less (or differently-styled) indentation
/// than the file lands at the file's level instead of dedenting the block out of
/// its enclosing scope, while a genuine indent step inside `new` is kept. Blank
/// lines stay blank; a line less-indented than the anchor (a dedent below
/// `new`'s own first line) is left untouched rather than guessed at.
fn reindent_to_file(new: &str, file_base: &str) -> String {
    let new_base = leading_indent(new);
    if new_base == file_base {
        return new.to_string();
    }
    new.split('\n')
        .map(|line| {
            if line.trim().is_empty() {
                line.to_string()
            } else if let Some(rest) = line.strip_prefix(new_base) {
                format!("{file_base}{rest}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Find the unique occurrence of `needle` in the normalized `hay` and map its
/// bounds back into `original` via `map` (`map[i]` = the original offset of the
/// character behind normalized byte `i`, with a terminal entry for the end).
/// `Err(None)` means no match, `Err(Some(n))` means `n > 1` ambiguous matches.
///
/// The end is deliberately NOT `map[ne]`. That is where the character *after*
/// the match begins, and a normalization that DELETES bytes —
/// [`strip_leading_ws_with_map`] deletes every line's indentation — leaves the
/// deleted bytes sitting between the two. A match ending at a line break
/// therefore reported the NEXT line's first non-blank character as its end, and
/// splicing on it dropped that line's indentation: a line the patch never
/// named, silently, with `status: success` on the result. In a tab-indented
/// Python file
///
/// ```text
/// def f(x):          old:  "    if x:\n        return 1\n"
/// \tif x:            new:  "\tif x > 0:\n\t\treturn 1\n"
/// \t\treturn 1
/// \treturn 0         → `\treturn 0` came back as `return 0`
/// ```
///
/// which moves the statement out of the function. The end of a match is one
/// past the last character the match really consumed — [`original_char_end`].
fn unique_range(
    original: &str,
    hay: &str,
    map: &[usize],
    needle: &str,
) -> Result<(usize, usize), Option<usize>> {
    if needle.is_empty() {
        return Err(None);
    }
    match overlapping_matches(hay, needle) {
        (1, Some(ns)) => {
            let ne = ns + needle.len();
            Ok((map[ns], original_char_end(original, map[ne - 1])))
        }
        (0, _) => Err(None),
        (count, _) => Err(Some(count)),
    }
}

/// One past the character that begins at `start` in `original`.
///
/// Both maps in this module are character-aligned — every entry is the offset
/// of some character's FIRST byte — so the character's own length is all the
/// end needs, and reading it back out of `original` costs one `chars().next()`
/// instead of a second map the size of the file.
fn original_char_end(original: &str, start: usize) -> usize {
    start + original[start..].chars().next().map_or(0, char::len_utf8)
}

/// Realign an exact match that begins *inside* a line's leading whitespace.
///
/// `contents.find(old)` is a byte search with no notion of a line, so an `old`
/// spelled with less indentation than the file carries still matches — from
/// partway through the file's own indentation. Splicing it where it sits is
/// right as long as `old` and `new` open with the SAME indentation: the
/// leftover prefix then sits on both sides of the edit and the line keeps its
/// shape (`  x` for `  x` inside a four-space file still comes out four-space,
/// which is the common case and must not regress).
///
/// When the two differ, that leftover is concatenated onto `new`'s own
/// indentation and the line ends up indented like neither — a four-space file
/// with a two-space `old` and a four-space `new` produced six. Then the match
/// is pulled back to the line start so `new`'s indentation is the whole of it,
/// which is the rule the indentation-insensitive layer already applies.
///
/// Only when `old` itself opens with whitespace. An `old` that starts at the
/// first non-blank character (`println!(…)` inside an indented line) is asking
/// to replace the expression, not the line, and pulling its start back would
/// delete an indentation `new` never carried.
fn realign_partial_indent(contents: &str, start: usize, old: &str, new: &str) -> usize {
    let old_indent = leading_indent(old);
    if old_indent.is_empty() || old_indent == leading_indent(new) {
        return start;
    }
    expand_to_line_start(contents, start)
}

/// The spaces and tabs opening `text`'s first line.
fn leading_indent(text: &str) -> &str {
    let first = text.split('\n').next().unwrap_or(text);
    &first[..first.len() - first.trim_start_matches([' ', '\t']).len()]
}

/// If the matched region begins partway into a line preceded only by
/// whitespace, extend the start back to the line start so the replacement text
/// (which carries its own indentation) supersedes the original indentation.
fn expand_to_line_start(contents: &str, start: usize) -> usize {
    let line_begin = contents[..start].rfind('\n').map_or(0, |index| index + 1);
    if contents[line_begin..start]
        .chars()
        .all(|ch| ch == ' ' || ch == '\t')
    {
        line_begin
    } else {
        start
    }
}

/// Drop each line's leading spaces/tabs, returning the normalized string and a
/// map from every normalized byte index to its original byte offset (plus a
/// terminal entry mapping the end).
fn strip_leading_ws_with_map(s: &str) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(s.len());
    let mut map = Vec::with_capacity(s.len() + 1);
    let mut offset = 0usize;
    for line in s.split_inclusive('\n') {
        let ws_len = line.len() - line.trim_start_matches([' ', '\t']).len();
        let base = offset + ws_len;
        for (index, ch) in line[ws_len..].char_indices() {
            let origin = base + index;
            let before = out.len();
            out.push(ch);
            for _ in before..out.len() {
                map.push(origin);
            }
        }
        offset += line.len();
    }
    map.push(s.len());
    (out, map)
}

/// Fold typographic punctuation to ASCII, returning the normalized string and
/// the same normalized→original byte map as [`strip_leading_ws_with_map`].
fn normalize_punct_with_map(s: &str) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(s.len());
    let mut map = Vec::with_capacity(s.len() + 1);
    for (index, ch) in s.char_indices() {
        let before = out.len();
        out.push(normalize_punct_char(ch));
        for _ in before..out.len() {
            map.push(index);
        }
    }
    map.push(s.len());
    (out, map)
}

fn normalize_punct_char(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        other => other,
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ApplyPatchParams {
    /// Workspace-relative file path (absolute allowed only inside a granted root)
    path: String,
    /// Text to replace; must occur exactly once
    old: String,
    /// Replacement text
    new: String,
}

#[async_trait]
impl Tool for ApplyPatchTool {
    type Params = ApplyPatchParams;

    fn name(&self) -> &str {
        Self::NAME
    }

    fn description(&self) -> &str {
        "Replace `old` with `new` in one workspace file. `old` must identify a unique location; \
         it is matched exactly first, then falling back to ignoring indentation and normalizing \
         typographic punctuation. Include enough surrounding context to make `old` unique. \
         Gated by the session's approval policy: it prompts in the default tier and runs \
         unprompted under accept_edits and above."
    }

    fn requires_approval(&self) -> bool {
        true
    }

    async fn run(&self, params: ApplyPatchParams, _cx: &ToolCx) -> Result<ToolOutput, ToolError> {
        let this = self.clone();
        run_blocking(Self::NAME, move || this.patch_sync(params)).await
    }
}

#[cfg(test)]
#[path = "workspace_tools/tests.rs"]
mod tests;
