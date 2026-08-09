//! The on-disk scratch tree a multi-node mutation scenario runs in.
//!
//! ```text
//! <stage>/src/<workspace-relative path>   union of every node's .inputs
//! <stage>/rebuild/<node.output_path>      rebuilt artifacts, original names
//! <stage>/overlay/<overlay_dir>/          symlink mirror of the original dir
//! <stage>/runfiles/                       symlink mirror of the real runfiles
//! ```
//!
//! Everything here is built exactly once per campaign: the staged paths do not
//! depend on which mutant is being evaluated, only the *contents* at those
//! paths do. Per mutant the runner rewrites one source file and re-runs rustc.
//!
//! Two parts are load-bearing and easy to get subtly wrong.
//!
//! **The overlay.** `-Ldependency=<dir>` must be *repointed*, never prepended.
//! The original directory still holds the stale copy of every rebuilt crate,
//! and two candidates on the search path make rustc fail with `multiple
//! candidate rlibs found` -- or, worse, silently pick the stale one, which
//! scores the mutant MISSED. So each overlay is a complete mirror of the
//! original directory with the rebuilt artifacts substituted in.
//!
//! **The runfiles mirror.** Rewriting only a manifest would leave
//! `$RUNFILES_DIR` -- which Bazel really does materialize under `bazel test` --
//! holding the stale binary, so a consumer that string-joins `$RUNFILES_DIR/...`
//! instead of using a runfiles library would test un-mutated code and report a
//! survivor. The mirror keeps both views consistent.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use crate::plan::Plan;

/// Where a runfiles-relative path lands inside the staged source tree.
///
/// `short_path` for a file in an external repository is `../repo/pkg/x.rs`,
/// which would escape the stage directory if joined naively. Mapping the
/// leading `..` to `external/` keeps every source's position *relative to every
/// other source* unchanged, which is all that matters: rustc resolves modules
/// and `include_str!` relative to the crate root, and the crate root is staged
/// through this same function.
pub fn staged_relative(path: &Path) -> PathBuf {
    let mut staged = PathBuf::new();
    let mut escaped = false;
    for component in path.components() {
        match component {
            Component::ParentDir => escaped = true,
            Component::Normal(part) => {
                if escaped {
                    staged.push("external");
                    escaped = false;
                }
                staged.push(part);
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    staged
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    if target.is_dir() {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

/// Symlink `target` at `at`, creating the parent directory if that is why it
/// failed.
///
/// Optimistic on purpose. A runfiles mirror is one `link` per entry and a
/// consumer's runfiles can be very large, so paying an unconditional
/// `create_dir_all` plus an unconditional `remove_file` for every one of them
/// costs two syscalls per file to handle cases that arise once per directory,
/// or not at all in a tree being built for the first time.
fn link(target: &Path, at: &Path) -> Result<(), String> {
    let describe = |e: std::io::Error| {
        format!(
            "Failed to link {} -> {}: {}",
            at.display(),
            target.display(),
            e
        )
    };

    match symlink(target, at) {
        Ok(()) => return Ok(()),
        // Overwriting is normal: an overlay is rebuilt whenever the campaign
        // is re-staged, and a stale link would point at the previous run's
        // artifact.
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(at);
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Some(parent) = at.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
            }
        }
        Err(e) => return Err(describe(e)),
    }

    // At most one retry is needed: the first arm leaves nothing at `at`, the
    // second leaves its parent in place, and neither can produce the other's
    // failure.
    symlink(target, at).map_err(describe)
}

/// The crate root, if `param` is the placeholder standing in for it.
///
/// `mutation_args_writer.rs` replaces the crate root -- the one positional
/// argument in a rustc invocation -- with a token, because the params file is
/// generated once and every scenario compiles from a different copy of the
/// sources. Both the single-crate path and the plan path substitute it back,
/// and this is the one place that knows the token is a whole argument rather
/// than a substring.
pub fn crate_root_param(param: &str, crate_root: &Path) -> Option<String> {
    if param == crate::CRATE_ROOT_PLACEHOLDER {
        return Some(crate_root.display().to_string());
    }
    None
}

/// Copy one compile input into a staged tree, keeping its position in the tree.
///
/// `fs::copy` rather than reading into a buffer and writing it back out: the
/// copy happens in the kernel, which can reflink it on a filesystem that
/// supports that, and the file never passes through this process.
///
/// Deliberately *not* `fs::hard_link`. Every path staged here resolves through
/// runfiles to a real file in the source tree or the output base, and a staged
/// source is overwritten with the mutated text -- a hard link would send that
/// write to the checked-in file instead of to the copy.
fn copy_into(root: &Path, from: &Path, relative: &Path) -> Result<(), String> {
    let dest = root.join(relative);
    let describe = |e: std::io::Error| {
        format!(
            "Failed to stage {} as {}: {}",
            from.display(),
            dest.display(),
            e
        )
    };

    // Optimistic: the parent directory is missing only for the first file in
    // it, so paying an unconditional `create_dir_all` per input would be a
    // syscall each to handle one case per directory.
    match fs::copy(from, &dest) {
        Ok(_) => return make_writable(&dest),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(describe(e)),
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {}", parent.display(), e))?;
    }
    // A second `NotFound` now means `from` is what is missing, and says so.
    fs::copy(from, &dest).map_err(describe)?;
    make_writable(&dest)
}

/// Make a staged file writable.
///
/// `fs::copy` carries the source's mode across, and a compile input is
/// perfectly likely to be read-only: anything an external repository fetched,
/// or any file Bazel generated. A staged source is rewritten with the mutated
/// text and restored afterwards, so it has to be writable whatever the original
/// was.
fn make_writable(path: &Path) -> Result<(), String> {
    let mut permissions = fs::metadata(path)
        .map_err(|e| format!("Failed to stat staged file {}: {}", path.display(), e))?
        .permissions();
    if !permissions.readonly() {
        return Ok(());
    }
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions).map_err(|e| {
        format!(
            "Failed to make staged file {} writable: {}",
            path.display(),
            e
        )
    })
}

/// The one staged file the previous scenario overwrote.
///
/// Consecutive scenarios differ in exactly one file, so restaging a crate's
/// whole source set between mutants writes N files to change one of them. This
/// remembers which file that was, so the next scenario can put that file back
/// and leave the rest of the tree alone.
///
/// One per staged tree, because a tree belongs to a single worker and holds one
/// mutant's sources at a time.
pub struct LastMutated(Mutex<Option<PathBuf>>);

impl LastMutated {
    pub fn new() -> LastMutated {
        LastMutated(Mutex::new(None))
    }

    /// Move the tree from the previous scenario's mutation to `target`'s.
    ///
    /// `restore` rewrites a file with its unmutated text; `write` installs the
    /// new mutation.
    pub fn swap<R, W>(&self, target: Option<&Path>, restore: R, write: W) -> Result<(), String>
    where
        R: FnOnce(&Path) -> Result<(), String>,
        W: FnOnce(&Path) -> Result<(), String>,
    {
        let mut last = self
            .0
            .lock()
            .expect("no scenario panics while holding a staged tree");

        if let Some(previous) = last.take() {
            // Restoring a file this scenario is about to overwrite anyway would
            // be two writes saying the same thing.
            if target != Some(previous.as_path()) {
                restore(&previous)?;
            }
        }
        if let Some(target) = target {
            // Recorded before the write, not after: a write that fails partway
            // still leaves a file that the next scenario has to put back.
            *last = Some(target.to_path_buf());
            write(target)?;
        }
        Ok(())
    }
}

impl Default for LastMutated {
    fn default() -> LastMutated {
        LastMutated::new()
    }
}

/// A per-worker copy of one crate's compile inputs.
///
/// What the single-crate path runs in. It used to write every compile input
/// into a fresh temp directory for each mutant and delete the directory
/// afterwards -- the whole crate copied out and thrown away per mutant, to
/// change one file in it. The tree is now staged once per worker and only the
/// mutated file moves.
pub struct SourceTree {
    pub root: PathBuf,
    /// Where rustc is told to put the test binary.
    pub output: PathBuf,
    /// The inputs staged here, in the cwd-relative spelling the mutants use.
    staged: HashSet<PathBuf>,
    last_mutated: LastMutated,
}

impl SourceTree {
    pub fn create(root: &Path, inputs: &[PathBuf]) -> Result<SourceTree, String> {
        fs::create_dir_all(root)
            .map_err(|e| format!("Failed to create {}: {}", root.display(), e))?;

        let mut staged = HashSet::new();
        for input in inputs {
            if !staged.insert(input.clone()) {
                continue;
            }
            // `staged_relative` keeps a file from an external repository --
            // whose runfiles path starts `../` -- from being written outside
            // the tree, while leaving every source's position relative to every
            // other one unchanged.
            copy_into(root, input, &staged_relative(input))?;
        }

        Ok(SourceTree {
            root: root.to_path_buf(),
            output: root.join("test_binary"),
            staged,
            last_mutated: LastMutated::new(),
        })
    }

    /// Where a compile input lives inside the tree.
    pub fn path(&self, relative: &Path) -> PathBuf {
        self.root.join(staged_relative(relative))
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.staged.contains(path)
    }

    /// Point the staged sources at one mutant, or back at the original tree.
    pub fn apply_mutation(&self, mutation: Option<(&Path, &str)>) -> Result<(), String> {
        self.last_mutated.swap(
            mutation.map(|(path, _)| path),
            |previous| copy_into(&self.root, previous, &staged_relative(previous)),
            |path| {
                let (_, mutated) = mutation.expect("a target to write implies a mutation");
                fs::write(self.path(path), mutated).map_err(|e| {
                    format!("Failed to write mutated source {}: {}", path.display(), e)
                })
            },
        )
    }

    /// Remove the previous scenario's binary.
    ///
    /// A rustc crash that leaves it in place would otherwise have the next
    /// scenario run -- and score -- the wrong code.
    pub fn clear_output(&self) -> Result<(), String> {
        match fs::remove_file(&self.output) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!(
                "Failed to remove stale test binary {}: {}",
                self.output.display(),
                e
            )),
        }
    }
}

/// A prefix tree of the runfiles entries that must be substituted.
///
/// The mirror walks the real runfiles tree only where this tree has branches;
/// everywhere else a single symlink stands in for a whole subdirectory. A
/// consumer's runfiles can be very large, and it is mirrored once per campaign.
#[derive(Default)]
struct SubstitutionTree {
    children: BTreeMap<String, SubstitutionTree>,
    target: Option<PathBuf>,
}

impl SubstitutionTree {
    fn insert(&mut self, rlocation_path: &str, target: PathBuf) {
        let mut node = self;
        for part in rlocation_path.split('/').filter(|p| !p.is_empty()) {
            node = node.children.entry(part.to_string()).or_default();
        }
        node.target = Some(target);
    }
}

fn mirror_entry(node: &SubstitutionTree, from: &Path, to: &Path) -> Result<(), String> {
    match &node.target {
        Some(target) => link(target, to),
        None => mirror_dir(from, to, node),
    }
}

fn mirror_dir(from: &Path, to: &Path, node: &SubstitutionTree) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| format!("Failed to create {}: {}", to.display(), e))?;

    let mut seen: HashSet<String> = HashSet::new();
    if from.is_dir() {
        let entries =
            fs::read_dir(from).map_err(|e| format!("Failed to read {}: {}", from.display(), e))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("Failed to read {}: {}", from.display(), e))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            seen.insert(name.clone());
            match node.children.get(&name) {
                Some(child) => mirror_entry(child, &from.join(&name), &to.join(&name))?,
                None => link(&from.join(&name), &to.join(&name))?,
            }
        }
    }

    // A substituted artifact need not exist in the original tree -- a rebuilt
    // node whose original was pruned from runfiles still has to appear here.
    for (name, child) in &node.children {
        if !seen.contains(name) {
            mirror_entry(child, &from.join(name), &to.join(name))?;
        }
    }

    Ok(())
}

/// How the child processes should be pointed at the staged runfiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedRunfiles {
    /// Becomes `RUNFILES_DIR` and `TEST_SRCDIR`.
    pub root: PathBuf,
    /// Working directory for the test, mirroring what `test-setup.sh` does.
    pub workspace_dir: PathBuf,
    /// Becomes `RUNFILES_MANIFEST_FILE`, in manifest mode only.
    ///
    /// In directory mode this is `None` and the variable is *unset* in the
    /// child, which is what Bazel itself does. Leaving a stale manifest set
    /// would win outright over `RUNFILES_DIR` in every runfiles library and
    /// silently resolve to the un-mutated tree.
    pub manifest: Option<PathBuf>,
}

/// Mirror the real runfiles directory, substituting rebuilt artifacts.
fn stage_runfiles_from_dir(
    real_root: &Path,
    dest: &Path,
    workspace: &str,
    substitutions: &BTreeMap<String, PathBuf>,
) -> Result<StagedRunfiles, String> {
    let mut tree = SubstitutionTree::default();
    for (rlocation_path, target) in substitutions {
        tree.insert(rlocation_path, target.clone());
    }

    let _ = fs::remove_dir_all(dest);
    mirror_dir(real_root, dest, &tree)?;

    Ok(StagedRunfiles {
        root: dest.to_path_buf(),
        workspace_dir: dest.join(workspace),
        manifest: None,
    })
}

/// Build a staged tree and a rewritten manifest from the real manifest.
///
/// Manifest lines are `<rlocation path><SPACE><absolute path>`, split on the
/// first space. A line with no space names a runfile with an empty target,
/// which has no source to link to and is skipped.
fn stage_runfiles_from_manifest(
    real_manifest: &Path,
    dest: &Path,
    manifest_dest: &Path,
    workspace: &str,
    substitutions: &BTreeMap<String, PathBuf>,
) -> Result<StagedRunfiles, String> {
    let content = fs::read_to_string(real_manifest).map_err(|e| {
        format!(
            "Failed to read runfiles manifest {}: {}",
            real_manifest.display(),
            e
        )
    })?;

    let _ = fs::remove_dir_all(dest);
    let mut staged_lines = Vec::new();
    // Which rlocation paths the manifest already covered. Rescanning the lines
    // for each substitution instead would be quadratic in the size of a
    // consumer's runfiles, which is the one thing here that is not small.
    let mut staged: HashSet<&str> = HashSet::new();
    for line in content.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some((rlocation_path, original)) = line.split_once(' ') else {
            continue;
        };
        let target = substitutions
            .get(rlocation_path)
            .cloned()
            .unwrap_or_else(|| PathBuf::from(original));
        link(&target, &dest.join(rlocation_path))?;
        staged.insert(rlocation_path);
        staged_lines.push(format!("{} {}", rlocation_path, target.display()));
    }

    // Entries the manifest did not mention at all, e.g. an artifact that is
    // only reachable through the rebuild plan.
    for (rlocation_path, target) in substitutions {
        if !staged.contains(rlocation_path.as_str()) {
            link(target, &dest.join(rlocation_path))?;
            staged_lines.push(format!("{} {}", rlocation_path, target.display()));
        }
    }

    staged_lines.push(String::new());
    fs::write(manifest_dest, staged_lines.join("\n")).map_err(|e| {
        format!(
            "Failed to write staged runfiles manifest {}: {}",
            manifest_dest.display(),
            e
        )
    })?;

    Ok(StagedRunfiles {
        root: dest.to_path_buf(),
        workspace_dir: dest.join(workspace),
        manifest: Some(manifest_dest.to_path_buf()),
    })
}

/// Where the real runfiles are, and in which of the two forms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunfilesSource {
    Directory(PathBuf),
    Manifest(PathBuf),
}

/// The staged tree for one campaign.
pub struct Stage {
    pub root: PathBuf,
    pub src: PathBuf,
    pub rebuild: PathBuf,
    pub overlay: PathBuf,
    /// Artifacts removed before every rebuild, so a rustc crash that leaves the
    /// previous mutant's artifact behind cannot be mistaken for a fresh build.
    outputs: Vec<PathBuf>,
    /// Both the `.rlib` and `.rmeta` spellings of every rebuilt artifact,
    /// keyed by the path a dependent's `--extern=` names.
    externs: BTreeMap<String, PathBuf>,
    /// `output_dir` -> absolute overlay directory.
    overlays: BTreeMap<String, PathBuf>,
    /// `output_rlocation_path` -> absolute rebuilt artifact.
    substitutions: BTreeMap<String, PathBuf>,
    pub runfiles: StagedRunfiles,
    last_mutated: LastMutated,
}

impl Stage {
    /// Build the whole tree: sources, overlays, and the runfiles mirror.
    ///
    /// `cwd` is the runfiles workspace directory the runner itself executes in,
    /// which is what every plan path is relative to.
    pub fn create(
        root: &Path,
        plan: &Plan,
        cwd: &Path,
        runfiles_source: &RunfilesSource,
        workspace: &str,
    ) -> Result<Stage, String> {
        let src = root.join("src");
        let rebuild = root.join("rebuild");
        let overlay = root.join("overlay");
        for dir in [&src, &rebuild, &overlay] {
            fs::create_dir_all(dir)
                .map_err(|e| format!("Failed to create {}: {}", dir.display(), e))?;
        }

        let mut outputs = Vec::new();
        let mut externs = BTreeMap::new();
        let mut substitutions = BTreeMap::new();
        for node in &plan.rebuild_order {
            let artifact = rebuild.join(&node.output_path);
            outputs.push(artifact.clone());
            externs.insert(node.output_path.clone(), artifact.clone());
            // rules_rust can name a dependency by its `.rmeta` under pipelined
            // compilation. We only ever emit the link output, and rustc accepts
            // an rlib wherever an rmeta was named, so both spellings resolve to
            // the one artifact we actually produce.
            if let Some(stem) = node.output_path.strip_suffix(".rlib") {
                externs.insert(format!("{stem}.rmeta"), artifact.clone());
            }
            substitutions.insert(node.output_rlocation_path.clone(), artifact);
        }

        let mut stage = Stage {
            root: root.to_path_buf(),
            src,
            rebuild,
            overlay,
            outputs,
            externs,
            overlays: BTreeMap::new(),
            substitutions,
            runfiles: StagedRunfiles {
                root: PathBuf::new(),
                workspace_dir: PathBuf::new(),
                manifest: None,
            },
            last_mutated: LastMutated::new(),
        };

        stage.stage_sources(plan, cwd)?;
        stage.build_overlays(plan, cwd)?;
        stage.runfiles = match runfiles_source {
            RunfilesSource::Directory(real_root) => stage_runfiles_from_dir(
                real_root,
                &stage.root.join("runfiles"),
                workspace,
                &stage.substitutions,
            )?,
            RunfilesSource::Manifest(real_manifest) => stage_runfiles_from_manifest(
                real_manifest,
                &stage.root.join("runfiles"),
                &stage.root.join("runfiles.MANIFEST"),
                workspace,
                &stage.substitutions,
            )?,
        };

        // The runner creates `external -> ../` next to the real runfiles root
        // so that the `external/repo/...` spelling in rustc arguments resolves.
        // Mirroring that symlink verbatim would point out of the staged tree
        // and back at the un-mutated artifacts, so it is repointed here.
        fs::create_dir_all(&stage.runfiles.workspace_dir).map_err(|e| {
            format!(
                "Failed to create {}: {}",
                stage.runfiles.workspace_dir.display(),
                e
            )
        })?;
        link(
            &stage.runfiles.root,
            &stage.runfiles.workspace_dir.join("external"),
        )?;

        Ok(stage)
    }

    /// Copy the union of every node's compile inputs into `<stage>/src`.
    fn stage_sources(&self, plan: &Plan, cwd: &Path) -> Result<(), String> {
        let mut staged: HashSet<PathBuf> = HashSet::new();
        for node in &plan.rebuild_order {
            let list = cwd.join(&node.inputs_path);
            let content = fs::read_to_string(&list).map_err(|e| {
                format!(
                    "Failed to read compile inputs for {} from {}: {}",
                    node.label,
                    list.display(),
                    e
                )
            })?;
            for line in content.lines() {
                let input = line.trim();
                if input.is_empty() {
                    continue;
                }
                let relative = staged_relative(Path::new(input));
                if !staged.insert(relative.clone()) {
                    continue;
                }
                copy_into(&self.src, &cwd.join(input), &relative)?;
            }
        }
        Ok(())
    }

    /// One complete symlink mirror per directory holding a rebuilt artifact.
    fn build_overlays(&mut self, plan: &Plan, cwd: &Path) -> Result<(), String> {
        // One overlay directory can contain another: a `rust_test` binary lives
        // in `pkg/test-<hash>/` while the rlibs it links against live in `pkg/`.
        // Mirroring `pkg` entry by entry would put a *symlink* at
        // `pkg/test-<hash>`, and the inner overlay's own links would then
        // resolve through it and land in the real artifact directory instead of
        // in the overlay -- which is not an overlay at all, and which two
        // workers staging at once race each other to write.
        let nested: HashSet<&str> = plan.overlay_dirs.iter().map(String::as_str).collect();

        for dir in &plan.overlay_dirs {
            let original = cwd.join(dir);
            let staged = self.overlay.join(dir);
            fs::create_dir_all(&staged)
                .map_err(|e| format!("Failed to create overlay {}: {}", staged.display(), e))?;

            let entries = fs::read_dir(&original).map_err(|e| {
                format!(
                    "Failed to read artifact directory {}: {}",
                    original.display(),
                    e
                )
            })?;
            for entry in entries {
                let entry =
                    entry.map_err(|e| format!("Failed to read {}: {}", original.display(), e))?;
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                let key = if dir.is_empty() {
                    name_str.to_string()
                } else {
                    format!("{dir}/{name_str}")
                };
                match self.externs.get(&key) {
                    Some(rebuilt) => link(rebuilt, &staged.join(&name))?,
                    // An overlay of its own, filled in by its own pass.
                    None if nested.contains(key.as_str()) => {
                        fs::create_dir_all(staged.join(&name)).map_err(|e| {
                            format!("Failed to create nested overlay {}: {}", key, e)
                        })?;
                    }
                    None => link(&original.join(&name), &staged.join(&name))?,
                }
            }

            self.overlays.insert(dir.clone(), staged);
        }
        Ok(())
    }

    /// Write the mutated text of one source file into the staged tree.
    pub fn write_source(&self, source_path: &Path, content: &str) -> Result<(), String> {
        let dest = self.src.join(staged_relative(source_path));
        if !dest.exists() {
            return Err(format!(
                "Mutation source {} is not among the staged compile inputs; the rebuild plan \
does not cover the crate being mutated",
                source_path.display()
            ));
        }
        fs::write(&dest, content)
            .map_err(|e| format!("Failed to write staged source {}: {}", dest.display(), e))
    }

    /// Point the staged sources at one mutant, or back at the original tree.
    ///
    /// `sources` is the mutated crate's unmutated text, which is what a file
    /// the *previous* scenario mutated has to be rewritten with.
    pub fn apply_mutation(
        &self,
        sources: &HashMap<PathBuf, String>,
        mutation: Option<(&Path, &str)>,
    ) -> Result<(), String> {
        self.last_mutated.swap(
            mutation.map(|(path, _)| path),
            |previous| {
                let original = sources.get(previous).ok_or_else(|| {
                    format!(
                        "No unmutated text for {}, which the previous scenario mutated",
                        previous.display()
                    )
                })?;
                self.write_source(previous, original)
            },
            |path| {
                let (_, mutated) = mutation.expect("a target to write implies a mutation");
                self.write_source(path, mutated)
            },
        )
    }

    /// Remove every rebuilt artifact.
    ///
    /// A rustc crash that leaves the previous mutant's artifact in place would
    /// otherwise make the next scenario link -- and score -- the wrong code.
    pub fn clear_artifacts(&self) -> Result<(), String> {
        for output in &self.outputs {
            match fs::remove_file(output) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(format!(
                        "Failed to remove stale artifact {}: {}",
                        output.display(),
                        e
                    ));
                }
            }
        }
        Ok(())
    }

    /// Absolute path of a node's rebuilt artifact.
    pub fn artifact(&self, output_path: &str) -> PathBuf {
        self.rebuild.join(output_path)
    }

    /// Absolute path of a node's crate root in the staged source tree.
    pub fn crate_root(&self, crate_root_path: &str) -> PathBuf {
        self.src.join(staged_relative(Path::new(crate_root_path)))
    }

    /// `CARGO_MANIFEST_DIR` for a node, inside the staged source tree.
    ///
    /// `manifest_dir` is the crate's package directory as the plan recorded it,
    /// *not* the directory holding its crate root: a crate rooted at
    /// `pkg/src/lib.rs` has a manifest directory of `pkg`. Guessing it from the
    /// crate root would send `include_str!(concat!(env!("CARGO_MANIFEST_DIR"),
    /// "/src/pages/index.html"))` -- and every macro shaped like it -- looking
    /// under `pkg/src/src/pages/`.
    pub fn manifest_dir(&self, manifest_dir: &str) -> PathBuf {
        self.src.join(staged_relative(Path::new(manifest_dir)))
    }

    /// Rewrite one node's rustc params to compile against the staged tree.
    ///
    /// `-o` is not appended here; the caller adds it, because a params file
    /// says nothing about where output goes (`mutation_args_writer.rs` strips
    /// `--emit=` and `--out-dir=`, and with no `--emit` rustc produces a single
    /// link output that `-o` fully determines, rlibs included).
    pub fn rewrite_params(&self, params: &[String], crate_root: &Path) -> Vec<String> {
        let mut rewritten = Vec::with_capacity(params.len());
        let mut skip_next = false;
        for param in params {
            if skip_next {
                // The value half of the toolchain's two-line `-L`. It names a
                // sysroot directory that holds nothing we rebuild, and it is
                // not in `-Ldependency=<dir>` form, so it must pass through
                // untouched.
                skip_next = false;
                rewritten.push(param.clone());
                continue;
            }
            if let Some(root) = crate_root_param(param, crate_root) {
                rewritten.push(root);
                continue;
            }
            if param == "-L" {
                skip_next = true;
                rewritten.push(param.clone());
                continue;
            }
            if let Some(rewritten_param) = self.rewrite_extern(param) {
                rewritten.push(rewritten_param);
                continue;
            }
            if let Some(rewritten_param) = self.rewrite_dependency_path(param) {
                rewritten.push(rewritten_param);
                continue;
            }
            rewritten.push(param.clone());
        }
        rewritten
    }

    /// `--extern=<name>=<path>` where `<path>` is a rebuilt artifact.
    ///
    /// A miss passes through: a third-party dependency is not rebuilt, and its
    /// original relative path still resolves from the runner's own cwd.
    fn rewrite_extern(&self, param: &str) -> Option<String> {
        let value = param.strip_prefix("--extern=")?;
        // `--extern=<name>` with no path names a sysroot crate.
        let (name, path) = value.split_once('=')?;
        let rebuilt = self.externs.get(path)?;
        Some(format!("--extern={}={}", name, rebuilt.display()))
    }

    /// `-Ldependency=<dir>` where `<dir>` holds a rebuilt artifact.
    fn rewrite_dependency_path(&self, param: &str) -> Option<String> {
        let dir = param.strip_prefix("-Ldependency=")?;
        let overlay = self.overlays.get(dir)?;
        Some(format!("-Ldependency={}", overlay.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage_with(externs: &[(&str, &str)], overlays: &[(&str, &str)]) -> Stage {
        Stage {
            root: PathBuf::from("/stage"),
            src: PathBuf::from("/stage/src"),
            rebuild: PathBuf::from("/stage/rebuild"),
            overlay: PathBuf::from("/stage/overlay"),
            outputs: Vec::new(),
            externs: externs
                .iter()
                .map(|(k, v)| (k.to_string(), PathBuf::from(v)))
                .collect(),
            overlays: overlays
                .iter()
                .map(|(k, v)| (k.to_string(), PathBuf::from(v)))
                .collect(),
            substitutions: BTreeMap::new(),
            runfiles: StagedRunfiles {
                root: PathBuf::new(),
                workspace_dir: PathBuf::new(),
                manifest: None,
            },
            last_mutated: LastMutated::new(),
        }
    }

    fn rewrite(params: &[&str]) -> Vec<String> {
        let stage = stage_with(
            &[("test/libfoo-1.rlib", "/stage/rebuild/test/libfoo-1.rlib")],
            &[("test", "/stage/overlay/test")],
        );
        let owned: Vec<String> = params.iter().map(|p| p.to_string()).collect();
        stage.rewrite_params(&owned, Path::new("/stage/src/test/lib.rs"))
    }

    #[test]
    fn the_crate_root_placeholder_is_substituted() {
        assert_eq!(
            rewrite(&[crate::CRATE_ROOT_PLACEHOLDER]),
            vec!["/stage/src/test/lib.rs".to_string()]
        );
    }

    #[test]
    fn an_extern_naming_a_rebuilt_artifact_is_repointed() {
        assert_eq!(
            rewrite(&["--extern=foo=test/libfoo-1.rlib"]),
            vec!["--extern=foo=/stage/rebuild/test/libfoo-1.rlib".to_string()]
        );
    }

    #[test]
    fn an_extern_naming_something_else_is_untouched() {
        // A third-party dependency is not rebuilt, and its original relative
        // path still resolves from the runner's cwd.
        assert_eq!(
            rewrite(&["--extern=serde=external/crates/libserde-9.rlib"]),
            vec!["--extern=serde=external/crates/libserde-9.rlib".to_string()]
        );
        // A sysroot crate has no path half at all.
        assert_eq!(
            rewrite(&["--extern=proc_macro"]),
            vec!["--extern=proc_macro"]
        );
    }

    #[test]
    fn the_rmeta_spelling_of_a_rebuilt_rlib_also_resolves() {
        let stage = stage_with(
            &[
                ("test/libfoo-1.rlib", "/stage/rebuild/test/libfoo-1.rlib"),
                ("test/libfoo-1.rmeta", "/stage/rebuild/test/libfoo-1.rlib"),
            ],
            &[],
        );
        assert_eq!(
            stage.rewrite_params(
                &["--extern=foo=test/libfoo-1.rmeta".to_string()],
                Path::new("/x")
            ),
            vec!["--extern=foo=/stage/rebuild/test/libfoo-1.rlib".to_string()]
        );
    }

    #[test]
    fn a_dependency_search_path_holding_a_rebuilt_artifact_is_repointed() {
        // Repointed, not prepended: leaving the original on the search path
        // makes rustc see two candidates for the same crate.
        assert_eq!(
            rewrite(&["-Ldependency=test"]),
            vec!["-Ldependency=/stage/overlay/test".to_string()]
        );
    }

    #[test]
    fn a_dependency_search_path_with_no_overlay_is_untouched() {
        assert_eq!(
            rewrite(&["-Ldependency=external/crates"]),
            vec!["-Ldependency=external/crates".to_string()]
        );
    }

    #[test]
    fn the_toolchains_two_line_search_path_is_untouched() {
        // The toolchain emits `-L` and its value on separate lines. Treating
        // the value line as a standalone argument would corrupt it.
        assert_eq!(
            rewrite(&["-L", "test", "--edition=2021"]),
            vec![
                "-L".to_string(),
                "test".to_string(),
                "--edition=2021".to_string()
            ]
        );
    }

    #[test]
    fn codegen_metadata_is_untouched() {
        // `-Cmetadata` must match the original build exactly or dependents
        // reject the rebuilt artifact.
        assert_eq!(
            rewrite(&[
                "--codegen=metadata=-117593251",
                "--codegen=extra-filename=-117593251"
            ]),
            vec![
                "--codegen=metadata=-117593251".to_string(),
                "--codegen=extra-filename=-117593251".to_string()
            ]
        );
    }

    #[test]
    fn staged_relative_keeps_workspace_paths_as_they_are() {
        assert_eq!(
            staged_relative(Path::new("test/chain/leaf.rs")),
            PathBuf::from("test/chain/leaf.rs")
        );
    }

    #[test]
    fn staged_relative_reroots_external_repositories_without_escaping() {
        // `../repo/pkg/x.rs` joined naively would land outside the stage.
        assert_eq!(
            staged_relative(Path::new("../repo/pkg/x.rs")),
            PathBuf::from("external/repo/pkg/x.rs")
        );
        // Two files from the same external package stay siblings, which is
        // what module and `include_str!` resolution depends on.
        assert_eq!(
            staged_relative(Path::new("../repo/pkg/y.rs")),
            PathBuf::from("external/repo/pkg/y.rs")
        );
    }

    #[test]
    fn manifest_dir_is_the_staged_package_directory() {
        let stage = stage_with(&[], &[]);
        // The crate root under this package is `test/manifest_dir/lib.rs`; the
        // manifest directory is the package, one level above the crate root's
        // own directory rather than equal to it.
        assert_eq!(stage.manifest_dir("test"), PathBuf::from("/stage/src/test"));
        // A crate in the root package.
        assert_eq!(stage.manifest_dir(""), PathBuf::from("/stage/src"));
        // An external repository lands under `external/`, the same remapping
        // its sources get.
        assert_eq!(
            stage.manifest_dir("external/some_repo+/pkg"),
            PathBuf::from("/stage/src/external/some_repo+/pkg")
        );
    }
}
