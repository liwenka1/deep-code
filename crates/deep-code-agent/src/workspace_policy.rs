use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::fs::{Dir, OpenOptions};

use crate::tool::ToolError;

/// The directories a session may write to: one primary workspace plus zero or
/// more extra roots granted explicitly at launch (`--add-dir`).
///
/// The primary root keeps every anchor role it always had — relative paths
/// resolve against it, sessions/checkpoints/config live under it, displays
/// strip it. Extra roots add *containment zones* only: an absolute path may
/// resolve into one, and the OS sandbox turns each into a write grant, but
/// nothing else about them is special. Keeping the primary distinguished is
/// what lets every single-root call site stay a one-liner (`From<PathBuf>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRoots {
    pub primary: PathBuf,
    pub extras: Vec<PathBuf>,
}

impl WorkspaceRoots {
    #[must_use]
    pub fn new(primary: impl Into<PathBuf>, extras: Vec<PathBuf>) -> Self {
        Self {
            primary: primary.into(),
            extras,
        }
    }
}

impl From<PathBuf> for WorkspaceRoots {
    fn from(primary: PathBuf) -> Self {
        Self {
            primary,
            extras: Vec::new(),
        }
    }
}

impl From<&Path> for WorkspaceRoots {
    fn from(primary: &Path) -> Self {
        Self {
            primary: primary.to_path_buf(),
            extras: Vec::new(),
        }
    }
}

/// One session-wide boundary, shared live by every holder of a clone.
///
/// The primary root is a plain immutable field — its anchor roles (relative
/// paths, spill/checkpoint/session homes, display stripping) never move for
/// the life of a session. Only the extra grants sit behind the shared lock,
/// and the sole mutation is [`Self::grant_resolved`]: an append that runs
/// after an explicit human approval (`/add-dir` relaunch aside, which
/// rebuilds the policy wholesale). Cloning shares the boundary on purpose —
/// that is what lets a mid-session grant reach every already-registered tool
/// (and the sandbox, which re-reads [`Self::granted_roots`] per command)
/// without rebuilding a single registry.
#[derive(Debug, Clone)]
pub(crate) struct WorkspacePolicy {
    /// Canonical primary workspace; never changes after construction.
    primary: PathBuf,
    /// Canonical extra grants (deduped, never equal to the primary). Shared:
    /// every clone of this policy sees an approved grant immediately.
    extras: Arc<RwLock<Vec<PathBuf>>>,
}

/// What [`WorkspacePolicy::grant_resolved`] did with an approved directory.
pub(crate) enum RootGrantOutcome {
    /// Appended as a new writable root.
    Granted { canonical: PathBuf },
    /// Already inside the boundary (an existing root or covered by one) —
    /// nothing changed, writes there work today.
    AlreadyGranted { canonical: PathBuf },
}

/// A path whose parent directory is held open as a capability. Keeping the
/// parent handle for the whole tool call removes the final ambient-path race:
/// replacing an intermediate directory after validation cannot redirect a
/// later read or write.
pub(crate) struct SafePath {
    path: PathBuf,
    parent: Dir,
    leaf: OsString,
}

impl SafePath {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The leaf's own metadata, never the target of a symlink at it.
    ///
    /// This must not open the target: a FIFO would block until a writer
    /// appears. The parent capability makes this no-follow stat race-safe, and
    /// callers reject non-regular file types before reading.
    pub(crate) fn no_follow_metadata(&self) -> std::io::Result<cap_std::fs::Metadata> {
        self.parent.symlink_metadata(&self.leaf)
    }

    pub(crate) fn open_read(&self) -> std::io::Result<cap_std::fs::File> {
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No).nonblock(true);
        self.parent.open_with(&self.leaf, &options)
    }

    pub(crate) fn read_to_string(&self) -> std::io::Result<String> {
        let mut file = self.open_read()?;
        let mut contents = String::new();
        file.read_to_string(&mut contents)?;
        Ok(contents)
    }

    /// Check the opened object before modifying it. A create uses exclusive create,
    /// so a file supplied by another writer after observation is preserved.
    pub(crate) fn replace(&self, content: &[u8], expected: Option<&str>) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom};
        let mut options = OpenOptions::new();
        options
            .write(true)
            .follow(FollowSymlinks::No)
            .nonblock(true);
        if expected.is_some() {
            options.read(true);
        } else {
            options.create_new(true);
        }
        let mut file = self.parent.open_with(&self.leaf, &options)?;
        if let Some(expected) = expected {
            if !file.metadata()?.is_file() || hash_reader(&mut file, || false)? != expected {
                return Err(std::io::Error::other(
                    "file changed since observation; read_file again and reconcile the current contents",
                ));
            }
            file.seek(SeekFrom::Start(0))?;
        }
        file.write_all(content)?;
        file.set_len(content.len() as u64)?;
        if !crate::pinned_dir::same_file(&file.metadata()?, &self.no_follow_metadata()?) {
            return Err(std::io::Error::other(
                "destination replaced during write; inspect current path before retrying",
            ));
        }
        Ok(())
    }
}

pub(crate) fn content_hash(bytes: &[u8]) -> String {
    crate::session_integrity::to_hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

pub(crate) fn hash_reader(
    reader: &mut impl Read,
    cancelled: impl Fn() -> bool,
) -> std::io::Result<String> {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0u8; 16384];
    loop {
        if cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "read cancelled",
            ));
        }
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(crate::session_integrity::to_hex(hash.finish().as_ref()))
}

impl WorkspacePolicy {
    /// Build a policy that canonicalizes its roots. Test-only: every production
    /// launch goes through [`Self::new_pinned`], which refuses a root that no
    /// longer resolves to its approved directory.
    #[cfg(test)]
    pub(crate) fn new(roots: impl Into<WorkspaceRoots>) -> Result<Self, ToolError> {
        Self::new_inner(roots.into(), false)
    }

    /// Launch has already fixed each extra root's canonical identity. Never
    /// resolve an inherited grant into a different directory while assembling
    /// tools, even if a link was swapped after the launch-time validation.
    pub(crate) fn new_pinned(roots: WorkspaceRoots) -> Result<Self, ToolError> {
        Self::new_inner(roots, true)
    }

    fn new_inner(roots: WorkspaceRoots, pinned: bool) -> Result<Self, ToolError> {
        let WorkspaceRoots { primary, extras } = roots;
        let canonical_primary = crate::paths::canonicalize(&primary).map_err(|error| {
            ToolError::exec_failed(
                "workspace",
                format!(
                    "failed to resolve workspace root {}: {error}",
                    primary.display()
                ),
            )
        })?;
        if pinned && canonical_primary != primary {
            return Err(ToolError::exec_failed(
                "workspace",
                "primary workspace no longer resolves to its approved directory",
            ));
        }
        let mut canonical_extras: Vec<PathBuf> = Vec::new();
        for extra in extras {
            // A grant that cannot be resolved refuses the launch instead of
            // silently narrowing the session: the user explicitly asked for
            // this directory to be writable, and proceeding with fewer rights
            // than they believe they granted is how confusing mid-task
            // denials happen.
            let canonical = crate::paths::canonicalize(&extra).map_err(|error| {
                ToolError::exec_failed(
                    "workspace",
                    format!(
                        "failed to resolve --add-dir root {}: {error}",
                        extra.display()
                    ),
                )
            })?;
            if pinned && canonical != extra {
                return Err(ToolError::exec_failed(
                    "workspace",
                    format!(
                        "write grant {} no longer resolves to its approved directory",
                        extra.display()
                    ),
                ));
            }
            if !canonical.is_dir() {
                return Err(ToolError::exec_failed(
                    "workspace",
                    format!("--add-dir root {} is not a directory", extra.display()),
                ));
            }
            if canonical != canonical_primary && !canonical_extras.contains(&canonical) {
                canonical_extras.push(canonical);
            }
        }
        Ok(Self {
            primary: canonical_primary,
            extras: Arc::new(RwLock::new(canonical_extras)),
        })
    }

    /// The primary workspace root (canonical).
    pub(crate) fn root(&self) -> &Path {
        &self.primary
    }

    /// Every granted root (canonical), primary first. This exact list is what
    /// the OS sandbox turns into write grants, so tool-layer containment and
    /// kernel confinement cannot drift apart. Snapshot semantics: taken fresh
    /// per call, so a command spawned after a mid-session grant is confined to
    /// the widened boundary while one already running keeps the old one.
    pub(crate) fn granted_roots(&self) -> Vec<PathBuf> {
        let extras = self
            .extras
            .read()
            .expect("workspace boundary lock poisoned");
        let mut roots = Vec::with_capacity(1 + extras.len());
        roots.push(self.primary.clone());
        roots.extend(extras.iter().cloned());
        roots
    }

    /// Resolve and vet a model-requested grant target, granting nothing.
    ///
    /// Validation mirrors launch-time extras (canonicalize, must be a
    /// directory) plus three request-channel rules. The path must be spelled
    /// absolute — the requester is the model, and a relative spelling is
    /// ambiguous about which base it meant. The resolved name must be free of
    /// control characters, or the approval panel could not display it
    /// faithfully. And the resolved directory must not cover the home
    /// directory or be the filesystem root: the tool description already
    /// promises the model never to ask for those, and a promise the code
    /// does not check is one a symlink can break — a link inside the
    /// workspace can dress `$HOME` up as an innocuous-looking spelling. (A
    /// target already inside the boundary skips that last floor: covering it
    /// again changes nothing and reports as AlreadyGranted.)
    ///
    /// This is the single resolution step of the grant flow: the approval
    /// prompt displays exactly this canonical path, and after the human says
    /// yes the runtime resolves AGAIN and refuses on mismatch (see
    /// `apply_root_grant`) — so what was approved and what gets enforced
    /// cannot differ, no matter what happened to the path in between.
    pub(crate) fn resolve_grant_target(&self, raw: &Path) -> Result<PathBuf, ToolError> {
        const TOOL: &str = "request_write_root";
        if !raw.is_absolute() {
            return Err(invalid(
                TOOL,
                format!(
                    "path must be absolute, got '{}': spell out the full directory path",
                    raw.display()
                ),
            ));
        }
        let canonical = crate::paths::canonicalize(raw).map_err(|error| {
            ToolError::exec_failed(
                TOOL,
                format!(
                    "cannot resolve {}: {error}; the directory must already exist",
                    raw.display()
                ),
            )
        })?;
        if !canonical.is_dir() {
            return Err(invalid(
                TOOL,
                format!("{} is not a directory", canonical.display()),
            ));
        }
        // A name embedding control characters cannot be displayed faithfully
        // on the approval panel (an embedded newline or escape byte could
        // fabricate panel lines inside a security prompt), and the panel IS
        // the approval — so the request is refused before anyone is asked.
        // Legitimate directories don't carry control bytes in their names.
        if canonical.to_string_lossy().chars().any(char::is_control) {
            return Err(invalid(
                TOOL,
                format!(
                    "refusing {canonical:?}: the directory name contains control characters, \
                     which cannot be displayed faithfully in an approval prompt"
                ),
            ));
        }
        if !self.is_granted(&canonical)
            && let Some(reason) = refuse_as_unattended_root(&canonical)
        {
            return Err(invalid(
                TOOL,
                format!(
                    "refusing to grant '{}': {reason}; request the narrowest directory that \
                     unblocks the task",
                    canonical.display()
                ),
            ));
        }
        Ok(canonical)
    }

    /// Widen the boundary with a target vetted by
    /// [`Self::resolve_grant_target`], after the human approved that exact
    /// path. Takes the canonical form on purpose: the caller proves it is
    /// granting what was displayed by passing the displayed value.
    pub(crate) fn grant_resolved(&self, canonical: PathBuf) -> RootGrantOutcome {
        let mut extras = self
            .extras
            .write()
            .expect("workspace boundary lock poisoned");
        // Covered by an existing root (including the primary): report rather
        // than record a redundant grant — writes there already work.
        if canonical.starts_with(&self.primary)
            || extras.iter().any(|root| canonical.starts_with(root))
        {
            return RootGrantOutcome::AlreadyGranted { canonical };
        }
        extras.push(canonical.clone());
        RootGrantOutcome::Granted { canonical }
    }

    /// One-step resolve-and-grant, for tests that need no prompt in between.
    /// The interactive flow deliberately never uses this: it resolves at
    /// prompt time, displays that path, and re-resolves at grant time,
    /// refusing on mismatch.
    #[cfg(test)]
    pub(crate) fn grant_extra(&self, raw: &Path) -> Result<RootGrantOutcome, ToolError> {
        Ok(self.grant_resolved(self.resolve_grant_target(raw)?))
    }

    fn is_granted(&self, canonical: &Path) -> bool {
        if canonical.starts_with(&self.primary) {
            return true;
        }
        self.extras
            .read()
            .expect("workspace boundary lock poisoned")
            .iter()
            .any(|root| canonical.starts_with(root))
    }

    pub(crate) fn resolve_cwd(
        &self,
        raw: Option<&str>,
        tool_name: &str,
    ) -> Result<PathBuf, ToolError> {
        let Some(raw) = raw else {
            return Ok(self.root().to_path_buf());
        };
        self.resolve_existing(raw, tool_name).and_then(|path| {
            if path.is_dir() {
                Ok(path)
            } else {
                Err(invalid(tool_name, "cwd must be a directory"))
            }
        })
    }

    pub(crate) fn resolve_existing(
        &self,
        raw: &str,
        tool_name: &str,
    ) -> Result<PathBuf, ToolError> {
        let candidate = self.prepare_candidate(raw, tool_name)?;
        if contains_symlink(&candidate, &self.granted_roots()).map_err(|error| {
            ToolError::exec_failed(
                tool_name,
                format!(
                    "failed to inspect {}: {error}",
                    self.relative_display(&candidate)
                ),
            )
        })? {
            return Err(path_error(tool_name, raw, "symlinks are not allowed"));
        }
        let canonical = crate::paths::canonicalize(&candidate).map_err(|error| {
            ToolError::exec_failed(
                tool_name,
                format!(
                    "failed to resolve {}: {error}",
                    self.relative_display(&candidate)
                ),
            )
        })?;
        if !self.is_granted(&canonical) {
            return Err(path_error(tool_name, raw, OUTSIDE_ROOTS));
        }
        Ok(canonical)
    }

    /// Open an existing path through directory capabilities rather than by
    /// reusing the checked ambient path. Every directory component is opened
    /// with `open_dir_nofollow`, and the leaf is opened with
    /// `FollowSymlinks::No`, so a link planted after `resolve_existing` cannot
    /// redirect the read outside the granted root.
    pub(crate) fn open_existing(&self, raw: &str, tool_name: &str) -> Result<SafePath, ToolError> {
        let path = self.resolve_existing(raw, tool_name)?;
        self.open_existing_path(&path, tool_name)
    }

    /// Capability-backed equivalent of [`Self::open_existing`] for a path
    /// already produced by a directory walk.
    pub(crate) fn open_existing_path(
        &self,
        path: &Path,
        tool_name: &str,
    ) -> Result<SafePath, ToolError> {
        let canonical = crate::paths::canonicalize(path).map_err(|error| {
            ToolError::exec_failed(
                tool_name,
                format!("failed to resolve {}: {error}", self.relative_display(path)),
            )
        })?;
        if !self.is_granted(&canonical) {
            return Err(path_error(
                tool_name,
                &path.to_string_lossy(),
                OUTSIDE_ROOTS,
            ));
        }
        let (root, relative) = self.root_relative(&canonical, tool_name)?;
        let (parent, leaf) = self.open_parent(&root, &relative, false, tool_name)?;
        let handle = SafePath {
            path: canonical,
            parent,
            leaf,
        };
        Ok(handle)
    }

    /// Capability-backed open for a path the caller already knows is canonical
    /// and inside `root`, reusing a root handle it opened once.
    ///
    /// This is the per-file path in `grep_files`: canonicalizing and re-opening
    /// the root for every file in a tree cost two extra syscalls per path
    /// component per file, on a walk that can visit tens of thousands. The
    /// safety properties are the ones [`Self::open_parent_from`] enforces —
    /// every component opened with `open_dir_nofollow`, the leaf never opened
    /// here at all.
    ///
    /// `canonical` must be canonical and under `root`; `root` must be one of
    /// [`Self::granted_roots`]. The only caller gets both from
    /// [`Self::root_relative`] on a walk that does not follow links.
    pub(crate) fn open_existing_beneath(
        &self,
        canonical: &Path,
        root: &Path,
        root_dir: &Dir,
        tool_name: &str,
    ) -> Result<SafePath, ToolError> {
        let relative = canonical
            .strip_prefix(root)
            .map_err(|_| path_error(tool_name, &canonical.to_string_lossy(), OUTSIDE_ROOTS))?;
        let (parent, leaf) = self.open_parent_from(root_dir, relative, false, tool_name)?;
        Ok(SafePath {
            path: canonical.to_path_buf(),
            parent,
            leaf,
        })
    }

    pub(crate) fn open_existing_dir(
        &self,
        raw: &str,
        tool_name: &str,
    ) -> Result<(PathBuf, Dir), ToolError> {
        let path = self.resolve_existing(raw, tool_name)?;
        let (root, relative) = self.root_relative(&path, tool_name)?;
        let mut directory = crate::pinned_dir::open_canonical(&root).map_err(|error| {
            ToolError::exec_failed(
                tool_name,
                format!("failed to open workspace root {}: {error}", root.display()),
            )
        })?;
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(path_error(
                    tool_name,
                    raw,
                    "path contains an invalid component",
                ));
            };
            directory = directory.open_dir_nofollow(name).map_err(|error| {
                ToolError::exec_failed(
                    tool_name,
                    format!("failed to open {}: {error}", self.relative_display(&path)),
                )
            })?;
        }
        if !directory
            .dir_metadata()
            .map(|meta| meta.is_dir())
            .unwrap_or(false)
        {
            return Err(invalid(tool_name, "path is not a directory"));
        }
        Ok((path, directory))
    }

    /// Prepare a write target without touching the filesystem. Execution uses
    /// [`Self::prepare_write_target`] so the missing parent chain is created
    /// component by component under a capability handle.
    pub(crate) fn prepare_write_target(
        &self,
        raw: &str,
        tool_name: &str,
    ) -> Result<SafePath, ToolError> {
        let candidate = self.resolve_for_write(raw, tool_name)?;
        let (root, relative) = self.root_relative(&candidate, tool_name)?;
        let (parent, leaf) = self
            .open_parent(&root, &relative, true, tool_name)
            .map_err(|error| self.write_parent_failure(&candidate, tool_name, error))?;
        Ok(SafePath {
            path: candidate,
            parent,
            leaf,
        })
    }

    fn write_parent_failure(
        &self,
        candidate: &Path,
        tool_name: &str,
        error: ToolError,
    ) -> ToolError {
        let parent = candidate.parent().unwrap_or(candidate);
        let diagnosis = if contains_symlink(parent, &self.granted_roots()).unwrap_or(false) {
            " (symlinks in the destination path are not allowed)"
        } else if first_file_segment(parent).is_some() {
            " (a file already exists on that path, so the directory cannot be created)"
        } else {
            ""
        };
        ToolError::exec_failed(
            tool_name,
            format!(
                "failed to create destination directory {}: {}{}",
                self.relative_display(parent),
                error.message(),
                diagnosis
            ),
        )
    }

    pub(crate) fn root_relative(
        &self,
        path: &Path,
        tool_name: &str,
    ) -> Result<(PathBuf, PathBuf), ToolError> {
        let root = self
            .granted_roots()
            .into_iter()
            .filter(|candidate| path.starts_with(candidate))
            .max_by_key(|candidate| candidate.components().count())
            .ok_or_else(|| path_error(tool_name, &path.to_string_lossy(), OUTSIDE_ROOTS))?;
        let relative = path
            .strip_prefix(&root)
            .map(Path::to_path_buf)
            .map_err(|_| path_error(tool_name, &path.to_string_lossy(), OUTSIDE_ROOTS))?;
        Ok((root, relative))
    }

    fn open_parent(
        &self,
        root: &Path,
        relative: &Path,
        create_missing: bool,
        tool_name: &str,
    ) -> Result<(Dir, OsString), ToolError> {
        let directory = crate::pinned_dir::open_canonical(root).map_err(|error| {
            ToolError::exec_failed(
                tool_name,
                format!("failed to open workspace root {}: {error}", root.display()),
            )
        })?;
        self.open_parent_from(&directory, relative, create_missing, tool_name)
    }

    /// The component walk half of [`Self::open_parent`], against a root handle
    /// the caller already holds — `grep_files` opens the root once per call
    /// instead of once per file.
    fn open_parent_from(
        &self,
        root_dir: &Dir,
        relative: &Path,
        create_missing: bool,
        tool_name: &str,
    ) -> Result<(Dir, OsString), ToolError> {
        let mut components = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name.to_os_string()),
                _ => None,
            });
        let leaf = components
            .next_back()
            .ok_or_else(|| invalid(tool_name, "path must name a file inside a granted root"))?;
        let mut directory = root_dir.try_clone().map_err(|error| {
            ToolError::exec_failed(
                tool_name,
                format!("failed to reuse the workspace root handle: {error}"),
            )
        })?;
        for name in components {
            match directory.open_dir_nofollow(&name) {
                Ok(next) => directory = next,
                Err(error) if create_missing && error.kind() == std::io::ErrorKind::NotFound => {
                    directory.create_dir(&name).map_err(|create_error| {
                        ToolError::exec_failed(
                            tool_name,
                            format!("failed to create destination directory: {create_error}"),
                        )
                    })?;
                    directory = directory.open_dir_nofollow(&name).map_err(|open_error| {
                        ToolError::exec_failed(
                            tool_name,
                            format!("failed to open destination directory: {open_error}"),
                        )
                    })?;
                }
                Err(error) => {
                    return Err(ToolError::exec_failed(
                        tool_name,
                        format!("failed to open destination directory: {error}"),
                    ));
                }
            }
        }
        Ok((directory, leaf))
    }

    pub(crate) fn resolve_for_write(
        &self,
        raw: &str,
        tool_name: &str,
    ) -> Result<PathBuf, ToolError> {
        if has_trailing_directory_marker(raw) {
            return Err(invalid(tool_name, "path must name a file, not a directory"));
        }
        let candidate = self.prepare_candidate(raw, tool_name)?;
        // `symlink_metadata`, NOT `exists()`: the latter follows symlinks, so a
        // symlink whose target does not exist yet reported `false` and fell to
        // the non-existent branch below — which walks up from `parent` and
        // therefore never stats the leaf at all. The unresolved path was then
        // handed back and `fs::write` (`O_CREAT`, no `O_NOFOLLOW`) created the
        // link's target: `ln -s ~/.ssh/authorized_keys ws/notes.txt` followed by
        // `write_file notes.txt` wrote outside every granted root, with the
        // panel showing "new file notes.txt". Planting the link is an ordinary
        // permitted write inside a root, and these tools run in-process where no
        // sandbox sees them, so this bypassed both fences at once — including
        // the credential floor whose whole reason for existing is that
        // `read_file`/`write_file` never meet the kernel fence.
        //
        // A link that exists is a link whether or not its target does. Both
        // spellings now take this branch, where `contains_symlink` (which stats
        // with `symlink_metadata` too) refuses the leaf.
        if candidate.symlink_metadata().is_ok() {
            if contains_symlink(&candidate, &self.granted_roots()).map_err(|error| {
                ToolError::exec_failed(
                    tool_name,
                    format!(
                        "failed to inspect {}: {error}",
                        self.relative_display(&candidate)
                    ),
                )
            })? {
                return Err(path_error(
                    tool_name,
                    raw,
                    "symlinks in the destination path are not allowed",
                ));
            }
            let canonical = crate::paths::canonicalize(&candidate).map_err(|error| {
                ToolError::exec_failed(
                    tool_name,
                    format!(
                        "failed to resolve {}: {error}",
                        self.relative_display(&candidate)
                    ),
                )
            })?;
            if !self.is_granted(&canonical) {
                return Err(path_error(tool_name, raw, OUTSIDE_ROOTS));
            }
            return Ok(candidate);
        }
        let parent = candidate.parent().ok_or_else(|| {
            path_error(
                tool_name,
                raw,
                "path must have a parent directory inside a granted root",
            )
        })?;
        // Containment is decided on the deepest ancestor that actually exists —
        // canonicalized, and symlink-checked over the same existing portion —
        // so a symlinked or otherwise escaping ancestor still cannot be used
        // to write outside the granted roots. (A non-existent path can be
        // neither canonicalized nor stat'd, so the old code failed here rather
        // than at any deliberate check.)
        //
        // Resolution itself touches NOTHING on disk. It also runs at
        // preview/approval time, before any human decision, and a denied
        // write must leave no trace — missing parents used to be created
        // right here, which meant rendering the approval panel planted
        // directories the user then declined. Execution creates them via
        // [`Self::prepare_write_target`] after the decision.
        // `symlink_metadata`, not `exists()`: the latter FOLLOWS links, so a
        // dangling one answers "absent" and this walk climbs straight past the
        // very entry `contains_symlink` below is meant to judge. That is the
        // exact predicate, in this exact function, whose `exists()` spelling
        // 45 lines up is documented as a past write-through — safe here today
        // only because the capability-backed parent walk in
        // [`Self::prepare_write_target`] refuses every non-directory
        // component, including a link planted after this check.
        let mut existing = parent;
        while existing.symlink_metadata().is_err() {
            match existing.parent() {
                Some(next) => existing = next,
                None => break,
            }
        }
        if contains_symlink(existing, &self.granted_roots()).map_err(|error| {
            ToolError::exec_failed(
                tool_name,
                format!(
                    "failed to inspect {}: {error}",
                    self.relative_display(existing)
                ),
            )
        })? {
            return Err(path_error(
                tool_name,
                raw,
                "symlinks in the destination path are not allowed",
            ));
        }
        let existing_canonical = crate::paths::canonicalize(existing).map_err(|error| {
            ToolError::exec_failed(
                tool_name,
                format!(
                    "destination parent {} cannot be resolved: {error}",
                    self.relative_display(existing)
                ),
            )
        })?;
        if !self.is_granted(&existing_canonical) {
            return Err(path_error(tool_name, raw, OUTSIDE_ROOTS));
        }
        Ok(candidate)
    }

    /// Test helper for the capability-backed write preparation. Production
    /// writes call [`Self::prepare_write_target`] directly so they retain the
    /// parent handle through the final open.
    #[cfg(test)]
    pub(crate) fn prepare_for_write(
        &self,
        raw: &str,
        tool_name: &str,
    ) -> Result<PathBuf, ToolError> {
        let candidate = self.resolve_for_write(raw, tool_name)?;
        let (root, relative) = self.root_relative(&candidate, tool_name)?;
        self.open_parent(&root, &relative, true, tool_name)
            .map_err(|error| self.write_parent_failure(&candidate, tool_name, error))?;
        Ok(candidate)
    }

    pub(crate) fn relative_display(&self, path: &Path) -> String {
        path.strip_prefix(self.root())
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }

    fn prepare_candidate(&self, raw: &str, tool_name: &str) -> Result<PathBuf, ToolError> {
        let raw_path = Path::new(raw);
        if raw.trim().is_empty() {
            return Err(path_error(tool_name, raw, "path must not be empty"));
        }
        // An absolute path is a containment ticket, not a free pass: the
        // candidate is taken as-is here, and `resolve_*` then requires its
        // canonical form to land inside a granted root. Parent traversal stays
        // banned even in absolute form — a `..` segment is exactly the tool
        // for wandering out of the root the prefix appeared to promise, and
        // the model can always write the resolved path instead.
        if raw_path.is_absolute() {
            if raw_path
                .components()
                .any(|component| matches!(component, Component::ParentDir))
            {
                return Err(path_error(
                    tool_name,
                    raw,
                    "parent traversal is not allowed",
                ));
            }
            return Ok(raw_path.to_path_buf());
        }
        if raw_path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::Prefix(_) | Component::RootDir
            )
        }) {
            return Err(path_error(
                tool_name,
                raw,
                "parent traversal and absolute prefixes are not allowed",
            ));
        }
        Ok(self.root().join(raw_path))
    }
}

/// Message for a path whose canonical form is not under any granted root. It
/// teaches the sanctioned remedies — the model's own `request_write_root`
/// request (user-approved) first, the user-typed `/add-dir` second — so a
/// model that meant to touch a sibling repo learns the grant channel instead
/// of retrying blind. Also the in-band marker `record_tool_result` uses to
/// classify the failure as a boundary denial (circuit breaker + cascade
/// exemption); producer and consumer share the constant so they cannot drift.
pub(crate) const OUTSIDE_ROOTS: &str = "path is outside every granted root (the workspace and \
--add-dir directories); if this directory is genuinely needed, request it with the \
request_write_root tool (the user will be asked), or the user can grant it with /add-dir";

/// The first secret store `canonical` overlaps, in either direction: the
/// candidate sitting inside one, or being an ancestor that would cover one.
/// Split out from [`WorkspacePolicy::resolve_grant_target`] so the rule itself
/// is testable without needing real credential directories on the host.
fn sensitive_overlap<'a>(canonical: &Path, secrets: &'a [PathBuf]) -> Option<&'a Path> {
    secrets
        .iter()
        .find(|secret| canonical.starts_with(secret) || secret.starts_with(canonical))
        .map(PathBuf::as_path)
}

/// Why this canonical directory may not become a writable root through any
/// channel the human did not type — or `None` when it may.
///
/// Two channels are subject to it, and both for the same reason: nobody is
/// vouching for the path at the moment it takes effect.
///
/// 1. `request_write_root` — the model chooses the target, so a plausible
///    spelling is all it takes. Refused before anyone is prompted.
/// 2. A grant restored from a session record on resume. The record lives at
///    `<workspace>/.deep-code/sessions/<id>.json`, **inside the primary
///    writable root**, so it is an ordinary `write_file` target for the model;
///    and `-c` picks the newest host-authenticated record by its signed
///    `updated_at_ms`. Without this floor every check above was bypassable by
///    writing a record with `extra_roots: ["/"]` and a large timestamp — the
///    approval prompt was not defeated, it was skipped.
///
/// `--add-dir` is deliberately NOT subject to it: that path is the human's own
/// command line, exercised knowingly, and refusing `--add-dir ~` would break a
/// legitimate (if unwise) choice. The distinction is authorship, not danger.
pub(crate) fn refuse_as_unattended_root(canonical: &Path) -> Option<String> {
    if canonical.parent().is_none() {
        return Some("it is the filesystem root".to_string());
    }
    if let Some(home) =
        crate::paths::home_dir().and_then(|home| crate::paths::canonicalize(&home).ok())
        && home.starts_with(canonical)
    {
        return Some("it would make the entire home directory writable".to_string());
    }
    // Credential stores and deep-code's own config directory. The OS sandbox
    // already denies writes to exactly these under every policy, precisely so
    // that a writable root cannot reach them — but `read_file`/`write_file` run
    // in-process and never meet the sandbox, so without this floor a grant
    // would hand over what the kernel fence refuses. `~/.deep-code` is the
    // worst of them: it holds the plaintext API key, and `auto_allow` is
    // honoured only from that file, so a write there outlives the session any
    // approval prompt scopes itself to.
    //
    // Overlap in EITHER direction is refused: the target may not be inside a
    // secret store, nor an ancestor that would cover one.
    if let Some(secret) = sensitive_overlap(canonical, &crate::paths::sensitive_paths()) {
        return Some(format!(
            "it overlaps the credential store '{}', which is never writable through an \
             unattended grant",
            secret.display()
        ));
    }
    None
}

pub(crate) fn invalid(name: impl Into<String>, message: impl Into<String>) -> ToolError {
    ToolError::InvalidArguments {
        name: name.into(),
        message: message.into(),
    }
}

pub(crate) fn json_string(value: impl serde::Serialize) -> String {
    serde_json::to_string_pretty(&value).expect("serializing tool output should not fail")
}

/// Walk `path` yielding the accumulated prefix for every NAMED segment.
///
/// Prefix/RootDir are accumulated into the prefix but never yielded, because
/// they are not stattable paths on their own: these paths are canonical, so on
/// Windows the first component is a verbatim prefix (`\\?\C:`) whose
/// `symlink_metadata` fails with ERROR_INVALID_FUNCTION (os error 1).
///
/// One function because both walkers below need that rule and both learned it
/// separately — `first_file_segment` learned it the hard way, by shipping a
/// diagnosis that could never fire on Windows at all, forty lines under a
/// `contains_symlink` that already spelled the rule out. The next
/// component-walking function should not have to learn it a third time.
fn stattable_segments(path: &Path) -> impl Iterator<Item = (usize, PathBuf)> + '_ {
    let mut current = PathBuf::new();
    path.components()
        .enumerate()
        .filter_map(move |(index, component)| {
            current.push(component.as_os_str());
            matches!(component, Component::Normal(_)).then(|| (index, current.clone()))
        })
}

/// The first ancestor segment of `path` that exists and is NOT a directory —
/// the plain file blocking component-by-component parent creation. `None` when
/// nothing on the path is a non-directory, which is the ordinary case for
/// every other failure.
fn first_file_segment(path: &Path) -> Option<PathBuf> {
    for (_, current) in stattable_segments(path) {
        match fs::symlink_metadata(&current) {
            Ok(meta) if !meta.is_dir() => return Some(current),
            // Missing from here down: nothing left to block anything.
            Err(_) => return None,
            Ok(_) => {}
        }
    }
    None
}

/// `skip` entries must be CANONICAL directories (they are the granted roots):
/// that is what licenses not stat'ing them or their ancestors at all.
pub(crate) fn contains_symlink(path: &Path, skip: &[PathBuf]) -> std::io::Result<bool> {
    // Fast-forward past the deepest skip root covering `path`. Canonical
    // roots cannot be symlinks and neither can their ancestors, yet the old
    // exact-match skip still lstat'd every segment ABOVE the root — grep
    // calls this once per file, so a workspace five directories deep paid
    // root-depth × file-count pure-waste syscalls per search. Segments at or
    // above the covering root are skipped without touching the disk; every
    // segment below it — the ones the caller actually chose — is checked
    // exactly as before.
    let start = skip
        .iter()
        .filter(|root| path.starts_with(root))
        .map(|root| root.components().count())
        .max()
        .unwrap_or(0);
    for (index, current) in stattable_segments(path) {
        if index < start {
            continue;
        }
        if fs::symlink_metadata(&current)?.file_type().is_symlink() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn path_error(tool_name: &str, raw: &str, message: &str) -> ToolError {
    invalid(tool_name, format!("invalid path '{raw}': {message}"))
}

fn has_trailing_directory_marker(raw: &str) -> bool {
    raw == "."
        || raw.ends_with('/')
        || raw.ends_with("/.")
        || cfg!(windows) && (raw.ends_with('\\') || raw.ends_with("\\."))
}

#[cfg(test)]
mod tests;
