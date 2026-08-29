use crate::{
    ErrorCode, MawvError, PROTOCOL_VERSION, Result,
    config::{ProjectConfig, compile_glob},
    model::{AgentSlot, EngineFingerprint, MergeConflict, MergeStep, ViewManifest, ViewMember},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const FIXED_GIT_DATE: &str = "2000-01-01T00:00:00Z";
const FIXED_MANIFEST_TIME: i64 = 946_684_800;

#[derive(Debug, Clone)]
pub struct GitRepo {
    path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckpointResult {
    pub old_commit: String,
    pub new_commit: String,
    pub tree: String,
    pub changed_paths: Vec<String>,
    pub unchanged: bool,
}

#[derive(Debug, Clone)]
struct RawChange {
    path: String,
    new_mode: String,
    new_oid: String,
}

impl GitRepo {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn import_bundle(bundle: &Path, destination: &Path) -> Result<Self> {
        if destination.exists() {
            return Err(MawvError::new(
                ErrorCode::AlreadyExists,
                format!("repository {} already exists", destination.display()),
            ));
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let output = isolated_git_command()
            .arg("clone")
            .arg("--bare")
            .arg(bundle)
            .arg(destination)
            .output()?;
        ensure_success(output, "import Git bundle")?;
        let repo = Self::new(destination);
        repo.run(["config", "core.hooksPath", "/dev/null"])?;
        Ok(repo)
    }

    pub fn create_bundle(source: &Path, destination: &Path) -> Result<()> {
        let output = isolated_git_command()
            .arg("-C")
            .arg(source)
            .args(["bundle", "create"])
            .arg(destination)
            .arg("--all")
            .output()?;
        ensure_success(output, "create Git bundle").map(|_| ())
    }

    pub fn fingerprint(&self) -> Result<EngineFingerprint> {
        let output = isolated_git_command().arg("--version").output()?;
        let git_version = output_text(ensure_success(output, "read Git version")?)?
            .trim()
            .to_owned();
        Ok(EngineFingerprint {
            git_version,
            merge_config: merge_config(),
            mawv_version: env!("CARGO_PKG_VERSION").into(),
        })
    }

    pub fn resolve_commit(&self, revision: &str) -> Result<String> {
        let spec = format!("{revision}^{{commit}}");
        let output = self.output(["rev-parse", "--verify", &spec])?;
        if !output.status.success() {
            return Err(MawvError::new(
                ErrorCode::NotFound,
                format!("Git revision {revision:?} is not a commit"),
            ));
        }
        Ok(output_text(output.stdout)?.trim().to_owned())
    }

    pub fn tree_of(&self, commit_or_tree: &str) -> Result<String> {
        let spec = format!("{commit_or_tree}^{{tree}}");
        Ok(self
            .run(["rev-parse", "--verify", &spec])?
            .trim()
            .to_owned())
    }

    pub fn first_existing_tree(&self, trees: &[String]) -> Result<Option<String>> {
        if trees.is_empty() {
            return Ok(None);
        }
        let mut command = self.command();
        command
            .arg("cat-file")
            .arg("--batch-check=%(objecttype)")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = command.spawn()?;
        {
            let stdin = child
                .stdin
                .as_mut()
                .ok_or_else(|| MawvError::new(ErrorCode::Internal, "cannot pipe trees to Git"))?;
            for tree in trees {
                writeln!(stdin, "{tree}")?;
            }
        }
        let output = child.wait_with_output()?;
        ensure_status(&output, "check snapshot trees")?;
        let types = output_text(output.stdout)?;
        Ok(trees
            .iter()
            .zip(types.lines())
            .find(|(_, object_type)| *object_type == "tree")
            .map(|(tree, _)| tree.clone()))
    }

    pub fn file_at(&self, revision: &str, path: &str) -> Result<Vec<u8>> {
        let output = self.output_bytes(["show", &format!("{revision}:{path}")])?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(MawvError::new(
                ErrorCode::InvalidRequest,
                format!("tracked {path} is required at baseline {revision}"),
            ))
        }
    }

    pub fn ref_oid(&self, reference: &str) -> Result<String> {
        self.resolve_commit(reference)
    }

    pub fn create_ref(&self, reference: &str, oid: &str) -> Result<()> {
        validate_mawv_ref(reference)?;
        let output = self.output(["update-ref", reference, oid, ""])?;
        if output.status.success() {
            Ok(())
        } else {
            Err(MawvError::new(
                ErrorCode::RefMoved,
                format!("ref {reference} already exists or moved"),
            )
            .with_details(stderr_details(&output)))
        }
    }

    pub fn cas_ref(&self, reference: &str, new_oid: &str, old_oid: &str) -> Result<()> {
        validate_mawv_ref(reference)?;
        let output = self.output(["update-ref", reference, new_oid, old_oid])?;
        if output.status.success() {
            Ok(())
        } else {
            Err(MawvError::new(
                ErrorCode::RefMoved,
                format!("ref {reference} moved since the operation began"),
            )
            .with_details(stderr_details(&output)))
        }
    }

    pub fn delete_ref(&self, reference: &str, old_oid: &str) -> Result<()> {
        let zero = "0".repeat(old_oid.len());
        self.cas_ref(reference, &zero, old_oid)
    }

    pub fn validate_supported(&self, baseline: &str) -> Result<()> {
        let output = self.output_bytes(["ls-tree", "-r", "-z", baseline])?;
        ensure_status(&output, "inspect repository tree")?;
        let mut attribute_paths = Vec::new();
        for entry in output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            let header_end = entry
                .iter()
                .position(|byte| *byte == b'\t')
                .unwrap_or(entry.len());
            let header = &entry[..header_end];
            if header.starts_with(b"160000 ") {
                return Err(MawvError::new(
                    ErrorCode::UnsupportedRepoFeature,
                    "Git submodules are not supported in v1",
                ));
            }
            let path =
                std::str::from_utf8(&entry[header_end.saturating_add(1)..]).map_err(|_| {
                    MawvError::new(
                        ErrorCode::UnsupportedRepoFeature,
                        "non-UTF-8 Git paths are not supported in v1",
                    )
                })?;
            if path == ".gitattributes" || path.ends_with("/.gitattributes") {
                attribute_paths.push(path.to_owned());
            }
        }
        for path in attribute_paths {
            let attributes = self.file_at(baseline, &path)?;
            let text = std::str::from_utf8(&attributes).map_err(|_| {
                MawvError::new(
                    ErrorCode::UnsupportedRepoFeature,
                    format!("{path} is not UTF-8"),
                )
            })?;
            for line in text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
            {
                let unsupported = line.split_whitespace().skip(1).any(|attribute| {
                    attribute.starts_with("filter=")
                        || attribute == "filter"
                        || (attribute.starts_with("merge=")
                            && attribute != "merge=text"
                            && attribute != "merge=binary")
                });
                if unsupported {
                    return Err(MawvError::new(
                        ErrorCode::UnsupportedRepoFeature,
                        "custom clean/smudge/LFS/merge drivers are not supported in v1",
                    )
                    .with_details(serde_json::json!({"path": path, "attribute": line})));
                }
            }
        }
        let lfs = self.output([
            "grep",
            "-l",
            "-F",
            "version https://git-lfs.github.com/spec/v1",
            baseline,
            "--",
        ])?;
        if lfs.status.success() {
            // The grep hit is only a candidate: source files may legitimately
            // mention the spec URL. Reject only structurally complete LFS
            // pointers (version first line + oid sha256 + size).
            let candidates = output_text(lfs.stdout)?;
            let mut pointers = Vec::new();
            let prefix = format!("{baseline}:");
            for line in candidates.lines().filter(|line| !line.is_empty()) {
                // `git grep <tree-ish>` prefixes each path with the revision.
                let path = line.strip_prefix(&prefix).unwrap_or(line);
                if is_lfs_pointer(&self.file_at(baseline, path)?) {
                    pointers.push(path.to_owned());
                }
            }
            if !pointers.is_empty() {
                return Err(MawvError::new(
                    ErrorCode::UnsupportedRepoFeature,
                    "Git LFS pointer files are not supported in v1",
                )
                .with_details(serde_json::json!({"paths": pointers})));
            }
        } else if lfs.status.code() != Some(1) {
            ensure_status(&lfs, "scan for Git LFS pointers")?;
        }
        Ok(())
    }

    pub fn compose_view(
        &self,
        mission_id: &str,
        baseline: &str,
        parent_view: Option<String>,
        members: Vec<ViewMember>,
        scope_hash: String,
    ) -> Result<ViewManifest> {
        let engine = self.fingerprint()?;
        let input = ViewInput {
            protocol: PROTOCOL_VERSION,
            mission_id,
            baseline,
            parent_view: parent_view.as_deref(),
            members: &members,
            engine: &engine,
            scope_hash: &scope_hash,
        };
        let id = hash_json(&input)?;
        let mut current = baseline.to_owned();
        let mut steps = Vec::new();
        let mut conflict = None;
        let mut result_tree = Some(self.tree_of(baseline)?);

        for (ordinal, member) in members.iter().enumerate() {
            let output = self.output([
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--messages",
                &current,
                &member.commit,
            ])?;
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            if !output.status.success() {
                let paths = conflict_paths(&stdout);
                conflict = Some(MergeConflict {
                    paths,
                    output: stdout.clone(),
                });
                steps.push(MergeStep {
                    ordinal,
                    left_commit: current.clone(),
                    right_commit: member.commit.clone(),
                    result_tree: None,
                    synthetic_commit: None,
                });
                result_tree = None;
                break;
            }
            let tree = stdout.lines().next().map(str::trim).filter(|line| is_oid(line)).ok_or_else(|| MawvError::new(ErrorCode::Internal, "git merge-tree did not return a result tree").with_details(serde_json::json!({"stdout": stdout, "stderr": String::from_utf8_lossy(&output.stderr)})))?.to_owned();
            let synthetic = self.synthetic_commit(&tree, &current, &member.commit, ordinal)?;
            steps.push(MergeStep {
                ordinal,
                left_commit: current,
                right_commit: member.commit.clone(),
                result_tree: Some(tree.clone()),
                synthetic_commit: Some(synthetic.clone()),
            });
            current = synthetic;
            result_tree = Some(tree);
        }

        let synthetic_commit = if conflict.is_none() {
            Some(current)
        } else {
            None
        };
        Ok(ViewManifest {
            protocol: PROTOCOL_VERSION.into(),
            id,
            mission_id: mission_id.into(),
            baseline: baseline.into(),
            parent_view,
            members,
            merge_steps: steps,
            result_tree,
            synthetic_commit,
            engine,
            scope_hash,
            conflicts: conflict,
            created_at: FIXED_MANIFEST_TIME,
        })
    }

    fn synthetic_commit(
        &self,
        tree: &str,
        left: &str,
        right: &str,
        ordinal: usize,
    ) -> Result<String> {
        let message =
            format!("mawv synthetic merge step {ordinal}\n\nleft {left}\nright {right}\n");
        let mut command = self.command();
        command.args(["commit-tree", tree, "-p", left, "-p", right, "-m", &message]);
        set_fixed_identity(&mut command);
        let output = command.output()?;
        Ok(
            output_text(ensure_success(output, "create synthetic merge commit")?)?
                .trim()
                .to_owned(),
        )
    }

    pub fn changed_paths(&self, old_treeish: &str, new_treeish: &str) -> Result<Vec<String>> {
        let output = self.output_bytes(["diff", "--name-only", "-z", old_treeish, new_treeish])?;
        ensure_status(&output, "list changed paths")?;
        utf8_nul_paths(&output.stdout)
    }

    pub fn materialize_tree(&self, treeish: &str, destination: &Path) -> Result<()> {
        fs::create_dir_all(destination)?;
        let index = tempfile::NamedTempFile::new()?.into_temp_path();
        let index_path = index.to_path_buf();
        self.command_with_worktree_index(destination, &index_path)
            .args(["read-tree", treeish])
            .run_checked("load materialization index")?;
        self.command_with_worktree_index(destination, &index_path)
            .args(["checkout-index", "--all", "--force"])
            .run_checked("materialize Git tree")?;
        Ok(())
    }

    pub fn verify_worktree_matches(&self, treeish: &str, worktree: &Path) -> Result<()> {
        let expected = self.tree_of(treeish)?;
        let index = tempfile::NamedTempFile::new()?.into_temp_path();
        let index_path = index.to_path_buf();
        self.command_with_worktree_index(worktree, &index_path)
            .args(["read-tree", treeish])
            .run_checked("load runtime verification index")?;
        self.command_with_worktree_index(worktree, &index_path)
            .args(["add", "-A", "--", ":/"])
            .run_checked("hash active runtime source")?;
        let actual = self
            .command_with_worktree_index(worktree, &index_path)
            .args(["write-tree"])
            .run_text("write runtime verification tree")?
            .trim()
            .to_owned();
        if actual == expected {
            Ok(())
        } else {
            Err(MawvError::new(
                ErrorCode::ActivationFailed,
                "validation or runtime startup mutated tracked candidate source",
            )
            .with_details(serde_json::json!({"expected_tree": expected, "actual_tree": actual})))
        }
    }

    pub fn apply_tree_delta(
        &self,
        old_treeish: &str,
        new_treeish: &str,
        destination: &Path,
    ) -> Result<()> {
        let changes = self.raw_changes(old_treeish, new_treeish)?;
        let mut removals: Vec<_> = changes.iter().map(|change| &change.path).collect();
        removals.sort_by_key(|path| std::cmp::Reverse(path.matches('/').count()));
        for relative in removals {
            validate_relative_git_path(relative)?;
            let path = destination.join(relative);
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_dir() {
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
        }

        let additions: Vec<_> = changes
            .iter()
            .filter(|change| change.new_mode != "000000")
            .map(|change| change.path.as_str())
            .collect();
        if additions.is_empty() {
            return Ok(());
        }
        let index = tempfile::NamedTempFile::new()?.into_temp_path();
        let index_path = index.to_path_buf();
        self.command_with_worktree_index(destination, &index_path)
            .args(["read-tree", new_treeish])
            .run_checked("load delta materialization index")?;
        let mut command = self.command();
        command
            .arg(format!("--work-tree={}", destination.display()))
            .env("GIT_INDEX_FILE", &index_path)
            .args(["checkout-index", "--force", "-z", "--stdin"])
            .stdin(Stdio::piped());
        let mut child = command.spawn()?;
        {
            let stdin = child
                .stdin
                .as_mut()
                .ok_or_else(|| MawvError::new(ErrorCode::Internal, "cannot pipe paths to Git"))?;
            for path in additions {
                stdin.write_all(path.as_bytes())?;
                stdin.write_all(&[0])?;
            }
        }
        ensure_success(child.wait_with_output()?, "apply Git tree delta")?;
        Ok(())
    }

    pub fn checkpoint(
        &self,
        agent: &AgentSlot,
        all_agents: &[AgentSlot],
        config: &ProjectConfig,
        workspace: &Path,
        message: &str,
    ) -> Result<CheckpointResult> {
        if !workspace.is_dir() {
            return Err(MawvError::new(
                ErrorCode::InvalidRequest,
                format!("workspace {} is not a directory", workspace.display()),
            ));
        }
        let expected_old = self.ref_oid(&agent.branch)?;
        let index_a = tempfile::NamedTempFile::new()?.into_temp_path();
        let index_a_path = index_a.to_path_buf();
        self.command_with_worktree_index(workspace, &index_a_path)
            .args(["read-tree", &agent.lower_tree])
            .run_checked("load sandbox lower tree")?;
        self.command_with_worktree_index(workspace, &index_a_path)
            .args(["add", "-A", "--", ":/"])
            .run_checked("hash sandbox changes")?;
        let workspace_tree = self
            .command_with_worktree_index(workspace, &index_a_path)
            .args(["write-tree"])
            .run_text("write sandbox tree")?
            .trim()
            .to_owned();
        let changes = self.raw_changes(&agent.lower_tree, &workspace_tree)?;
        let changed_paths: Vec<String> = changes.iter().map(|change| change.path.clone()).collect();
        validate_scope(agent, all_agents, config, &changed_paths)?;
        if changes.is_empty() {
            return Ok(CheckpointResult {
                old_commit: expected_old.clone(),
                new_commit: expected_old,
                tree: self.tree_of(&agent.branch)?,
                changed_paths,
                unchanged: true,
            });
        }

        let index_b = tempfile::NamedTempFile::new()?.into_temp_path();
        let index_b_path = index_b.to_path_buf();
        self.command_with_worktree_index(workspace, &index_b_path)
            .args(["read-tree", &expected_old])
            .run_checked("load agent branch index")?;
        for change in &changes {
            self.command_with_worktree_index(workspace, &index_b_path)
                .args(["update-index", "--force-remove", "--", &change.path])
                .run_checked("remove old path from checkpoint index")?;
        }
        for change in changes.iter().filter(|change| change.new_mode != "000000") {
            self.command_with_worktree_index(workspace, &index_b_path)
                .args([
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &change.new_mode,
                    &change.new_oid,
                    &change.path,
                ])
                .run_checked("apply path to checkpoint index")?;
        }
        let new_tree = self
            .command_with_worktree_index(workspace, &index_b_path)
            .args(["write-tree"])
            .run_text("write checkpoint tree")?
            .trim()
            .to_owned();
        if new_tree == self.tree_of(&expected_old)? {
            return Ok(CheckpointResult {
                old_commit: expected_old.clone(),
                new_commit: expected_old,
                tree: new_tree,
                changed_paths,
                unchanged: true,
            });
        }
        let commit_message = if message.trim().is_empty() {
            format!("mawv checkpoint: {}", agent.name)
        } else {
            message.into()
        };
        let mut command = self.command();
        command.args([
            "commit-tree",
            &new_tree,
            "-p",
            &expected_old,
            "-m",
            &commit_message,
        ]);
        set_identity(&mut command);
        let new_commit = output_text(ensure_success(
            command.output()?,
            "create checkpoint commit",
        )?)?
        .trim()
        .to_owned();
        self.cas_ref(&agent.branch, &new_commit, &expected_old)?;
        Ok(CheckpointResult {
            old_commit: expected_old,
            new_commit,
            tree: new_tree,
            changed_paths,
            unchanged: false,
        })
    }

    fn raw_changes(&self, old_treeish: &str, new_treeish: &str) -> Result<Vec<RawChange>> {
        let output = self.output_bytes([
            "diff-tree",
            "--no-commit-id",
            "-r",
            "--raw",
            "-z",
            "--no-renames",
            old_treeish,
            new_treeish,
        ])?;
        ensure_status(&output, "calculate checkpoint delta")?;
        let chunks: Vec<&[u8]> = output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|chunk| !chunk.is_empty())
            .collect();
        let mut changes = Vec::new();
        let mut index = 0;
        while index + 1 < chunks.len() {
            let metadata = std::str::from_utf8(chunks[index]).map_err(|_| {
                MawvError::new(ErrorCode::UnsupportedRepoFeature, "non-UTF-8 diff metadata")
            })?;
            let path = std::str::from_utf8(chunks[index + 1])
                .map_err(|_| {
                    MawvError::new(
                        ErrorCode::UnsupportedRepoFeature,
                        "non-UTF-8 Git paths are not supported",
                    )
                })?
                .to_owned();
            let fields: Vec<&str> = metadata
                .trim_start_matches(':')
                .split_whitespace()
                .collect();
            if fields.len() < 5 {
                return Err(MawvError::new(
                    ErrorCode::Internal,
                    "unexpected git diff-tree raw output",
                )
                .with_details(metadata));
            }
            changes.push(RawChange {
                path,
                new_mode: fields[1].into(),
                new_oid: fields[3].into(),
            });
            index += 2;
        }
        Ok(changes)
    }

    fn run<const N: usize>(&self, args: [&str; N]) -> Result<String> {
        let output = self.output(args)?;
        output_text(ensure_success(output, "run Git command")?)
    }

    fn output<const N: usize>(&self, args: [&str; N]) -> Result<Output> {
        self.output_bytes(args)
    }

    fn output_bytes<I, S>(&self, args: I) -> Result<Output>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(self.command().args(args).output()?)
    }

    fn command(&self) -> Command {
        let mut command = isolated_git_command();
        command.arg(format!("--git-dir={}", self.path.display()));
        for (key, value) in merge_config() {
            command.arg("-c").arg(format!("{key}={value}"));
        }
        command
    }

    fn command_with_worktree_index(&self, worktree: &Path, index: &Path) -> GitCommand {
        let mut command = self.command();
        command
            .arg(format!("--work-tree={}", worktree.display()))
            .env("GIT_INDEX_FILE", index);
        GitCommand(command)
    }
}

struct GitCommand(Command);
impl GitCommand {
    fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.0.args(args);
        self
    }
    fn run_checked(&mut self, context: &str) -> Result<()> {
        ensure_success(self.0.output()?, context).map(|_| ())
    }
    fn run_text(&mut self, context: &str) -> Result<String> {
        output_text(ensure_success(self.0.output()?, context)?)
    }
}

fn isolated_git_command() -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("LC_ALL", "C");
    command
}

fn merge_config() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("core.attributesFile".into(), "/dev/null".into()),
        ("core.hooksPath".into(), "/dev/null".into()),
        ("merge.conflictStyle".into(), "merge".into()),
        ("merge.renames".into(), "true".into()),
    ])
}

fn set_fixed_identity(command: &mut Command) {
    command
        .env("GIT_AUTHOR_NAME", "mawv")
        .env("GIT_AUTHOR_EMAIL", "mawv@localhost")
        .env("GIT_COMMITTER_NAME", "mawv")
        .env("GIT_COMMITTER_EMAIL", "mawv@localhost")
        .env("GIT_AUTHOR_DATE", FIXED_GIT_DATE)
        .env("GIT_COMMITTER_DATE", FIXED_GIT_DATE);
}

fn set_identity(command: &mut Command) {
    command
        .env("GIT_AUTHOR_NAME", "mawv agent")
        .env("GIT_AUTHOR_EMAIL", "agent@mawv.local")
        .env("GIT_COMMITTER_NAME", "mawv agent")
        .env("GIT_COMMITTER_EMAIL", "agent@mawv.local");
}

fn ensure_success(output: Output, context: &str) -> Result<Vec<u8>> {
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(
            MawvError::new(ErrorCode::Internal, format!("failed to {context}"))
                .with_details(stderr_details(&output)),
        )
    }
}

fn ensure_status(output: &Output, context: &str) -> Result<()> {
    if output.status.success() {
        Ok(())
    } else {
        Err(
            MawvError::new(ErrorCode::Internal, format!("failed to {context}"))
                .with_details(stderr_details(output)),
        )
    }
}

fn stderr_details(output: &Output) -> serde_json::Value {
    serde_json::json!({"exit_code": output.status.code(), "stderr": String::from_utf8_lossy(&output.stderr), "stdout": String::from_utf8_lossy(&output.stdout)})
}

fn output_text(bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes).map_err(|_| {
        MawvError::new(
            ErrorCode::UnsupportedRepoFeature,
            "Git produced non-UTF-8 output",
        )
    })
}

fn utf8_nul_paths(bytes: &[u8]) -> Result<Vec<String>> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| {
            std::str::from_utf8(path).map(str::to_owned).map_err(|_| {
                MawvError::new(
                    ErrorCode::UnsupportedRepoFeature,
                    "non-UTF-8 Git paths are not supported",
                )
            })
        })
        .collect()
}

/// A Git LFS pointer is a small text file whose first line is the spec
/// version URL, followed by an `oid sha256:<64 hex>` line and a
/// `size <decimal>` line. Anything else — including source code that merely
/// contains the spec URL — is not a pointer and must not be rejected.
pub fn is_lfs_pointer(content: &[u8]) -> bool {
    if content.is_empty() || content.len() > 1024 {
        return false;
    }
    let Ok(text) = std::str::from_utf8(content) else {
        return false;
    };
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return false;
    };
    if first.trim_end() != "version https://git-lfs.github.com/spec/v1" {
        return false;
    }
    let mut has_oid = false;
    let mut has_size = false;
    for line in lines.map(str::trim_end) {
        if let Some(rest) = line.strip_prefix("oid sha256:") {
            has_oid |= rest.len() == 64 && rest.bytes().all(|byte| byte.is_ascii_hexdigit());
        } else if let Some(rest) = line.strip_prefix("size ") {
            has_size |= !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit());
        }
    }
    has_oid && has_size
}

fn validate_mawv_ref(reference: &str) -> Result<()> {
    if !(reference.starts_with("refs/heads/mawv/") || reference.starts_with("refs/mawv/")) {
        return Err(MawvError::new(
            ErrorCode::InvalidRequest,
            "mawv can only update refs/heads/mawv/* or refs/mawv/*",
        ));
    }
    Ok(())
}

fn validate_relative_git_path(path: &str) -> Result<()> {
    use std::path::Component;
    if !path.is_empty()
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        Ok(())
    } else {
        Err(MawvError::new(
            ErrorCode::UnsupportedRepoFeature,
            format!("unsafe Git path {path:?}"),
        ))
    }
}

fn is_oid(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn conflict_paths(stdout: &str) -> Vec<String> {
    let mut lines = stdout.lines();
    let _tree = lines.next();
    let mut paths = BTreeSet::new();
    for line in lines.by_ref() {
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if !line.starts_with("Auto-merging ") && !line.starts_with("CONFLICT ") {
            paths.insert(line.to_owned());
        }
    }
    if paths.is_empty() {
        for line in stdout.lines().filter(|line| line.starts_with("CONFLICT ")) {
            if let Some((_, path)) = line.rsplit_once(" in ") {
                paths.insert(path.trim().to_owned());
            }
        }
    }
    paths.into_iter().collect()
}

#[derive(Serialize)]
struct ViewInput<'a> {
    protocol: &'a str,
    mission_id: &'a str,
    baseline: &'a str,
    parent_view: Option<&'a str>,
    members: &'a [ViewMember],
    engine: &'a EngineFingerprint,
    scope_hash: &'a str,
}

pub fn hash_json(value: &impl Serialize) -> Result<String> {
    let bytes = serde_json::to_vec(value)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

pub fn scope_hash(agents: &[AgentSlot], config: &ProjectConfig) -> Result<String> {
    #[derive(Serialize)]
    struct ScopeInput<'a> {
        agents: Vec<(&'a str, &'a Vec<String>)>,
        reserved: &'a Vec<String>,
        shared: &'a BTreeMap<String, String>,
    }
    let mut entries: Vec<_> = agents
        .iter()
        .map(|agent| (agent.name.as_str(), &agent.scopes))
        .collect();
    entries.sort_by(|left, right| left.0.cmp(right.0));
    hash_json(&ScopeInput {
        agents: entries,
        reserved: &config.scope.reserved_paths,
        shared: &config.scope.shared_owners,
    })
}

fn validate_scope(
    agent: &AgentSlot,
    all_agents: &[AgentSlot],
    config: &ProjectConfig,
    paths: &[String],
) -> Result<()> {
    let reserved = config
        .scope
        .reserved_paths
        .iter()
        .map(|pattern| Ok((pattern, compile_glob(pattern)?)))
        .collect::<Result<Vec<_>>>()?;
    let shared = config
        .scope
        .shared_owners
        .iter()
        .map(|(pattern, owner)| Ok((pattern, owner, compile_glob(pattern)?)))
        .collect::<Result<Vec<_>>>()?;
    let compiled = all_agents
        .iter()
        .map(|candidate| {
            let matchers = candidate
                .scopes
                .iter()
                .map(|pattern| compile_glob(pattern))
                .collect::<Result<Vec<_>>>()?;
            Ok((candidate, matchers))
        })
        .collect::<Result<Vec<_>>>()?;

    for path in paths {
        if let Some((pattern, _)) = reserved.iter().find(|(_, matcher)| matcher.is_match(path)) {
            return Err(MawvError::new(
                ErrorCode::ScopeViolation,
                format!("reserved path {path:?} cannot be checkpointed"),
            )
            .with_details(serde_json::json!({"path": path, "reserved_pattern": pattern})));
        }
        let shared_owners: BTreeSet<&String> = shared
            .iter()
            .filter(|(_, _, matcher)| matcher.is_match(path))
            .map(|(_, owner, _)| *owner)
            .collect();
        if shared_owners.len() > 1 {
            return Err(MawvError::new(
                ErrorCode::ScopeAmbiguous,
                format!("shared path {path:?} has multiple owners"),
            )
            .with_details(&shared_owners));
        }
        if let Some(owner) = shared_owners.first() {
            if owner.as_str() != agent.name {
                return Err(MawvError::new(
                    ErrorCode::ScopeViolation,
                    format!("shared path {path:?} is owned by {owner:?}"),
                ));
            }
            continue;
        }
        let owners: Vec<&str> = compiled
            .iter()
            .filter(|(_, matchers)| matchers.iter().any(|matcher| matcher.is_match(path)))
            .map(|(candidate, _)| candidate.name.as_str())
            .collect();
        match owners.as_slice() {
            [owner] if *owner == agent.name => {}
            [] => {
                return Err(MawvError::new(
                    ErrorCode::ScopeViolation,
                    format!("path {path:?} is outside every assigned scope"),
                )
                .with_details(serde_json::json!({"path": path, "agent": agent.name})));
            }
            [_] => {
                return Err(MawvError::new(
                    ErrorCode::ScopeViolation,
                    format!("path {path:?} belongs to another agent"),
                )
                .with_details(serde_json::json!({"path": path, "owners": owners})));
            }
            _ => {
                return Err(MawvError::new(
                    ErrorCode::ScopeAmbiguous,
                    format!("path {path:?} matches multiple agent scopes"),
                )
                .with_details(serde_json::json!({"path": path, "owners": owners})));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lfs_pointer_requires_complete_structure() {
        let pointer = b"version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d22e80d3\nsize 12345\n";
        assert!(is_lfs_pointer(pointer));
    }

    #[test]
    fn source_mentioning_spec_url_is_not_an_lfs_pointer() {
        // The canonical URL inside source code or docs must never be flagged.
        let source =
            b"// see version https://git-lfs.github.com/spec/v1 for the format\nfn main() {}\n";
        assert!(!is_lfs_pointer(source));
        // Version line first but missing `size` is not a complete pointer.
        let partial = b"version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d22e80d3\n";
        assert!(!is_lfs_pointer(partial));
        // Version line first but missing a valid `oid sha256` is not one.
        let bad_oid = b"version https://git-lfs.github.com/spec/v1\noid sha256:xyz\nsize 10\n";
        assert!(!is_lfs_pointer(bad_oid));
        // Pointer fields without the version first line are not a pointer.
        let no_version = b"oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d22e80d3\nsize 10\n";
        assert!(!is_lfs_pointer(no_version));
    }

    #[test]
    fn view_input_hash_is_stable() {
        #[derive(Serialize)]
        struct Value {
            a: u8,
            b: &'static str,
        }
        assert_eq!(
            hash_json(&Value { a: 1, b: "x" }).unwrap(),
            hash_json(&Value { a: 1, b: "x" }).unwrap()
        );
    }
}
