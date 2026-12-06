//! Git, shelled out. The data branch is only ever appended to; neither it nor auxiliary refs
//! are force-pushed.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail};

const ACTIONS_BOT: (&str, &str) = (
    "github-actions[bot]",
    "41898282+github-actions[bot]@users.noreply.github.com",
);
const LOCAL_FALLBACK: (&str, &str) = ("aggr", "aggr@localhost");
const PUSH_ATTEMPTS: usize = 3;

/// The checkout holding `aggr.toml`.
#[derive(Debug)]
pub struct Repo {
    root: PathBuf,
}

/// A checkout of the data branch, linked to a [`Repo`].
#[derive(Debug)]
pub struct Worktree {
    dir: PathBuf,
    branch: String,
}

impl Worktree {
    /// Open an existing clean archive without fetching, creating refs, or changing its checkout.
    pub fn open_existing(dir: &Path, branch: &str) -> Result<Self> {
        let worktree = Self {
            dir: dir.to_path_buf(),
            branch: branch.to_string(),
        };
        if !worktree.is_on_branch()? {
            bail!(
                "{} is not an existing checkout of {branch:?}; run sync first",
                dir.display()
            );
        }
        let status = git(dir, &["status", "--porcelain=v1", "--untracked-files=all"])?;
        if !stdout(&status).is_empty() {
            bail!(
                "archive checkout {} has pending changes; save them before pruning renditions",
                dir.display()
            );
        }
        Ok(worktree)
    }

    /// A non-git store used by `aggr dev`; its owner controls the temporary directory lifetime.
    pub fn ephemeral(dir: PathBuf) -> Self {
        Self {
            dir,
            branch: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    Pushed,
    UpToDate,
    NoRemote,
}

/// Subject, free-form body lines, and trailers rendered the way `git interpret-trailers` expects
/// them: after a blank line, one `Key: value` per line, nothing after.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitMessage {
    pub subject: String,
    pub body: Vec<String>,
    pub trailers: Vec<(String, String)>,
}

impl CommitMessage {
    pub fn render(&self) -> String {
        let mut out = self.subject.trim().to_string();
        out.push('\n');
        if !self.body.is_empty() {
            out.push('\n');
            for line in &self.body {
                out.push_str(line.trim_end());
                out.push('\n');
            }
        }
        if !self.trailers.is_empty() {
            out.push('\n');
            for (key, value) in &self.trailers {
                out.push_str(&format!("{}: {}\n", key.trim(), value.trim()));
            }
        }
        out
    }
}

impl Repo {
    pub fn discover(start: &Path) -> Result<Repo> {
        let out = git(start, &["rev-parse", "--show-toplevel"])
            .with_context(|| format!("{} is not inside a git repository", start.display()))?;
        Ok(Repo {
            root: PathBuf::from(stdout(&out)),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve only objects already present, without contacting a promisor remote.
    pub fn local_commit(&self, reference: &str) -> Result<String> {
        let spec = format!("{reference}^{{commit}}");
        let out = command(
            &self.root,
            &["rev-parse", "--verify", "--end-of-options", &spec],
        )
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()?;
        if !out.status.success() {
            bail!("archive ref {reference:?} is not available locally; sync or fetch it first");
        }
        Ok(stdout(&out))
    }

    pub fn local_file(&self, sha: &str, path: &str) -> Result<Option<Vec<u8>>> {
        let object = format!("{sha}:{path}");
        let out = command(&self.root, &["cat-file", "blob", &object])
            .env("GIT_NO_LAZY_FETCH", "1")
            .output()?;
        if out.status.success() {
            Ok(Some(out.stdout))
        } else {
            let exists = command(&self.root, &["ls-tree", sha, "--", path])
                .env("GIT_NO_LAZY_FETCH", "1")
                .output()?;
            if !exists.status.success() || !exists.stdout.is_empty() {
                bail!("archive object {object} is not available locally; sync or fetch it first");
            }
            Ok(None)
        }
    }

    pub fn local_commit_time(&self, sha: &str) -> Result<chrono::DateTime<chrono::Utc>> {
        let out = command(&self.root, &["show", "-s", "--format=%ct", sha])
            .env("GIT_NO_LAZY_FETCH", "1")
            .output()?;
        let seconds = stdout(&check(out, &["show"])?).parse::<i64>()?;
        chrono::DateTime::from_timestamp(seconds, 0)
            .context("archive commit has an invalid timestamp")
    }

    /// Materialize raw blobs without checkout hooks, filters, worktrees, or changes to refs.
    pub fn local_snapshot(&self, sha: &str, include_media: bool) -> Result<LocalSnapshot> {
        use std::io::{BufRead as _, Read as _};
        let tree = command(
            &self.root,
            &["ls-tree", "-r", "-z", "-l", "--full-tree", sha],
        )
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()?;
        let tree = check(tree, &["ls-tree"])?;
        let tmp = tempfile::Builder::new().prefix("aggr-offline-").tempdir()?;
        let mut child = command(&self.root, &["cat-file", "--batch"])
            .env("GIT_NO_LAZY_FETCH", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut sizes = std::collections::BTreeMap::new();
        let result = (|| -> Result<()> {
            let mut input = child.stdin.take().context("Git object input")?;
            let mut output =
                std::io::BufReader::new(child.stdout.take().context("Git object output")?);
            for entry in tree
                .stdout
                .split(|byte| *byte == 0)
                .filter(|entry| !entry.is_empty())
            {
                let entry = std::str::from_utf8(entry).context("archive paths must be UTF-8")?;
                let (metadata, name) = entry
                    .split_once('\t')
                    .context("invalid archive tree entry")?;
                let mut metadata = metadata.split_whitespace();
                let mode = metadata.next().context("archive mode")?;
                let kind = metadata.next().context("archive object kind")?;
                let oid = metadata.next().context("archive object id")?;
                let size = metadata.next().context("archive object size")?.parse::<u64>()
                    .with_context(|| format!("archive object for {name} is not available locally; sync or fetch it first"))?;
                sizes.insert(name.to_owned(), size);
                let path = Path::new(name);
                if kind != "blob"
                    || !matches!(mode, "100644" | "100755")
                    || name.contains('\\')
                    || path.components().any(|part| {
                        !matches!(part, std::path::Component::Normal(_))
                            || part
                                .as_os_str()
                                .to_string_lossy()
                                .eq_ignore_ascii_case(".git")
                    })
                {
                    bail!(
                        "unsafe archive entry {name:?}; only ordinary relative files are supported"
                    );
                }
                if !include_media
                    && path
                        .extension()
                        .and_then(|v| v.to_str())
                        .is_some_and(|ext| {
                            matches!(
                                ext.to_ascii_lowercase().as_str(),
                                "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg" | "avif" | "pdf"
                            )
                        })
                {
                    continue;
                }
                writeln!(input, "{oid}")?;
                input.flush()?;
                let mut header = String::new();
                output.read_line(&mut header)?;
                let fields: Vec<_> = header.split_whitespace().collect();
                if fields.len() != 3 || fields[1] != "blob" || fields[0] != oid {
                    bail!(
                        "archive object for {name} is not available locally; sync or fetch it first"
                    );
                }
                let size = fields[2].parse::<u64>().context("invalid Git blob size")?;
                let destination = tmp.path().join(path);
                fs::create_dir_all(destination.parent().context("archive file parent")?)?;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&destination)
                    .with_context(|| format!("creating unique archive path {name:?}"))?;
                let copied = std::io::copy(&mut (&mut output).take(size), &mut file)?;
                let mut delimiter = [0];
                output.read_exact(&mut delimiter)?;
                if copied != size || delimiter != *b"\n" {
                    bail!("truncated archive object {name}");
                }
            }
            drop(input);
            Ok(())
        })();
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        result?;
        if !status.success() {
            bail!("reading local archive objects failed");
        }
        Ok(LocalSnapshot {
            tmp,
            sizes: std::sync::Arc::new(sizes),
        })
    }

    /// Whether every file is tracked at `HEAD` with exactly the bytes aggr loaded. This prevents
    /// dirty or untracked config from being attributed to an unrelated commit permalink.
    pub fn head_matches_files(&self, files: &[PathBuf]) -> Result<bool> {
        if self.local_commit("HEAD").is_err() {
            return Ok(false);
        }
        for file in files {
            let Some(relative) = self.relative_path(file) else {
                return Ok(false);
            };
            let relative = relative.to_string_lossy().replace('\\', "/");
            let object = format!("HEAD:{relative}");
            let committed = command(&self.root, &["cat-file", "blob", &object])
                .env("GIT_NO_LAZY_FETCH", "1")
                .output()?;
            if !committed.status.success() {
                return Ok(false);
            }
            let loaded = fs::read(file).with_context(|| format!("reading {}", file.display()))?;
            if committed.stdout != loaded {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn has_remote(&self, name: &str) -> Result<bool> {
        let out = git(&self.root, &["remote"])?;
        Ok(stdout(&out).lines().any(|line| line == name))
    }

    pub fn ensure_worktree(&self, branch: &str, dir: &Path) -> Result<Worktree> {
        let dir = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            self.root.join(dir)
        };
        let remote_ref = format!("origin/{branch}");
        let local_ref = format!("refs/heads/{branch}");
        let has_local_branch = rev_parse(&self.root, &local_ref)?.is_some();

        if self.has_remote("origin")? {
            if remote_branch_exists(&self.root, "origin", branch)? {
                let refspec = format!("refs/heads/{branch}:refs/remotes/origin/{branch}");
                let mut args = vec!["fetch", "--no-tags"];
                if !has_local_branch {
                    args.extend(["--depth=1", "origin", refspec.as_str()]);
                } else {
                    args.extend(["origin", refspec.as_str()]);
                }
                git(&self.root, &args)?;
            } else {
                // The remote branch does not exist before the first sync; that is not an error.
                log::debug!("origin/{branch} does not exist yet");
            }
        }
        let has_remote_branch = rev_parse(&self.root, &remote_ref)?.is_some();

        let worktree = Worktree {
            dir: dir.clone(),
            branch: branch.to_string(),
        };
        if worktree.is_on_branch()? {
            if has_remote_branch {
                rebase_onto(&dir, &remote_ref, true)?;
            }
        } else if dir.exists() && fs::read_dir(&dir)?.next().is_some() {
            bail!(
                "{} exists but is not a worktree of branch {branch:?}; move it away or set [store] dir",
                dir.display()
            );
        } else {
            if let Some(parent) = dir.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            // A hand-deleted `.aggr/` leaves a registration `worktree add` would refuse.
            git(&self.root, &["worktree", "prune"])?;
            let dir_str = dir.to_string_lossy();
            if has_local_branch {
                git(&self.root, &["worktree", "add", &dir_str, branch])?;
            } else if has_remote_branch {
                let remote_full_ref = format!("refs/remotes/origin/{branch}");
                git(
                    &self.root,
                    &[
                        "worktree",
                        "add",
                        "--no-track",
                        "-b",
                        branch,
                        &dir_str,
                        &remote_full_ref,
                    ],
                )?;
            } else {
                add_orphan_worktree(&self.root, branch, &dir_str)?;
            }
        }

        self.exclude(&dir)?;
        Ok(worktree)
    }

    /// Append the worktree directory to `.git/info/exclude` so it never shows up in `git status`
    /// on the main checkout, without touching the user's `.gitignore`.
    pub fn exclude(&self, dir: &Path) -> Result<()> {
        let Some(rel) = self.relative_path(dir) else {
            return Ok(());
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if rel.is_empty() {
            return Ok(());
        }
        let pattern = format!("/{}/", rel.trim_matches('/'));

        let out = git(&self.root, &["rev-parse", "--git-common-dir"])?;
        let common = PathBuf::from(stdout(&out));
        let common = if common.is_absolute() {
            common
        } else {
            self.root.join(common)
        };
        let exclude = common.join("info").join("exclude");
        let current = fs::read_to_string(&exclude).unwrap_or_default();
        if current.lines().any(|line| line.trim() == pattern) {
            return Ok(());
        }
        fs::create_dir_all(exclude.parent().context("exclude has a parent")?)?;
        let mut text = current;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&pattern);
        text.push('\n');
        fs::write(&exclude, text).with_context(|| format!("writing {}", exclude.display()))
    }

    /// `dir` relative to the root, or `None` when it lies outside the repository. The root
    /// comes from `git rev-parse` (`C:/…`, `/private/tmp/…`) while callers hand over paths
    /// built from `canonicalize()` (`\\?\C:\…`), so the canonical root is tried as well.
    pub(crate) fn relative_path(&self, dir: &Path) -> Option<PathBuf> {
        if let Ok(rel) = dir.strip_prefix(&self.root) {
            return Some(rel.to_path_buf());
        }
        let root = self.root.canonicalize().ok()?;
        dir.strip_prefix(&root).ok().map(Path::to_path_buf)
    }
}

fn add_orphan_worktree(root: &Path, branch: &str, dir: &str) -> Result<()> {
    match git(root, &["worktree", "add", "--orphan", "-b", branch, dir]) {
        Ok(_) => Ok(()),
        Err(err) if format!("{err:#}").contains("unknown option") => {
            bail!("creating the {branch:?} branch needs git >= 2.42 (`git worktree add --orphan`)")
        }
        Err(err) => Err(err),
    }
}

impl Worktree {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }

    pub fn head_sha(&self) -> Result<Option<String>> {
        rev_parse(&self.dir, "HEAD")
    }

    #[cfg(test)]
    pub fn is_dirty(&self) -> Result<bool> {
        let out = git(&self.dir, &["status", "--porcelain"])?;
        Ok(!stdout(&out).is_empty())
    }

    #[cfg(test)]
    pub fn rev_parse(&self, rev: &str) -> Result<Option<String>> {
        rev_parse(&self.dir, rev)
    }

    fn is_on_branch(&self) -> Result<bool> {
        if !self.dir.join(".git").exists() {
            return Ok(false);
        }
        let Some(out) = git_ok(&self.dir, &["symbolic-ref", "--short", "-q", "HEAD"])? else {
            return Ok(false);
        };
        Ok(stdout(&out) == self.branch)
    }

    pub fn commit(&self, message: &CommitMessage) -> Result<Option<String>> {
        git(&self.dir, &["add", "-A"])?;
        // `diff --cached --quiet` fails on an unborn branch; fall back to the index listing there.
        let staged = match self.head_sha()? {
            Some(_) => git_ok(&self.dir, &["diff", "--cached", "--quiet"])?.is_none(),
            None => !stdout(&git(&self.dir, &["ls-files", "--cached"])?).is_empty(),
        };
        if !staged {
            return Ok(None);
        }

        let identity = identity_args(&self.dir)?;
        let mut args: Vec<&str> = identity.iter().map(String::as_str).collect();
        args.extend(["commit", "-q", "-F", "-"]);
        git_stdin(&self.dir, &args, &message.render()).context("committing to the data branch")?;
        self.head_sha()
    }

    pub fn push(&self) -> Result<PushOutcome> {
        let remotes = git(&self.dir, &["remote"])?;
        if !stdout(&remotes).lines().any(|line| line == "origin") {
            return Ok(PushOutcome::NoRemote);
        }
        let remote_ref = format!("origin/{}", self.branch);

        for attempt in 1..=PUSH_ATTEMPTS {
            let out = command(&self.dir, &["push", "origin", &self.branch])
                .output()
                .context("running git push")?;
            let stderr = String::from_utf8_lossy(&out.stderr);
            if out.status.success() {
                return Ok(if stderr.contains("Everything up-to-date") {
                    PushOutcome::UpToDate
                } else {
                    PushOutcome::Pushed
                });
            }
            let rejected = stderr.contains("[rejected]")
                || stderr.contains("non-fast-forward")
                || stderr.contains("fetch first");
            if !rejected || attempt == PUSH_ATTEMPTS {
                bail!(
                    "git push origin {} failed after {attempt} attempt(s): {}",
                    self.branch,
                    stderr.trim()
                );
            }

            let shallow = git_ok(&self.dir, &["rev-parse", "--is-shallow-repository"])?
                .is_some_and(|out| stdout(&out) == "true");
            let refspec = format!(
                "refs/heads/{}:refs/remotes/origin/{}",
                self.branch, self.branch
            );
            let mut fetch = vec!["fetch", "--no-tags"];
            if shallow {
                fetch.push("--deepen=100");
            }
            fetch.extend(["origin", refspec.as_str()]);
            git(&self.dir, &fetch)?;

            rebase_onto(&self.dir, &remote_ref, false)?;
        }
        unreachable!("push loop returns or bails")
    }

    /// Advance an auxiliary ref without ever moving it backwards. Local compare-and-swap catches
    /// races in one checkout; the non-forced push lets the remote enforce the same ancestry.
    /// A rejected push may only mean a shallow clone lacks the remote pointer's history.
    pub fn update_ref(&self, name: &str, sha: &str) -> Result<()> {
        let old = rev_parse(&self.dir, name)?;
        if let Some(old) = old.as_deref()
            && old != sha
            && git_ok(&self.dir, &["merge-base", "--is-ancestor", old, sha])?.is_none()
        {
            self.fetch_complete_data_history()?;
            if git_ok(&self.dir, &["merge-base", "--is-ancestor", old, sha])?.is_none() {
                bail!("ref {name} cannot move backwards from {old} to {sha}");
            }
        }
        let expected =
            old.unwrap_or_else(|| zero_oid(&self.dir).unwrap_or_else(|_| "0".repeat(40)));
        let mut target = sha.to_owned();
        if self.has_origin()? {
            let refspec = format!("{sha}:{name}");
            for attempt in 1..=PUSH_ATTEMPTS {
                let out = command(&self.dir, &["push", "-q", "origin", &refspec])
                    .output()
                    .with_context(|| format!("pushing {name}"))?;
                if out.status.success() {
                    break;
                }
                let stderr = String::from_utf8_lossy(&out.stderr);
                if !stderr.contains("[rejected]") || attempt == PUSH_ATTEMPTS {
                    bail!(
                        "pushing {name} failed after {attempt} attempt(s): {}",
                        stderr.trim()
                    );
                }
                git(&self.dir, &["fetch", "--no-tags", "origin", name])
                    .with_context(|| format!("fetching recovery pointer {name}"))?;
                let remote = rev_parse(&self.dir, "FETCH_HEAD")?
                    .context("fetched recovery pointer is missing")?;
                self.fetch_complete_data_history()?;
                if git_ok(&self.dir, &["merge-base", "--is-ancestor", &remote, sha])?.is_some() {
                    continue;
                }
                if git_ok(&self.dir, &["merge-base", "--is-ancestor", sha, &remote])?.is_some() {
                    // A later successful run already published a newer healthy snapshot.
                    target = remote;
                    break;
                }
                bail!("{name} points to unrelated history at {remote}; leaving it unchanged");
            }
        }
        git(&self.dir, &["update-ref", name, &target, &expected])?;
        Ok(())
    }

    fn fetch_complete_data_history(&self) -> Result<()> {
        // Pay for full data ancestry only when a shallow boundary prevents verifying a pointer.
        if git_ok(&self.dir, &["rev-parse", "--is-shallow-repository"])?
            .is_some_and(|out| stdout(&out) == "true")
            && self.has_origin()?
        {
            git(
                &self.dir,
                &["fetch", "--no-tags", "--unshallow", "origin", &self.branch],
            )?;
        }
        Ok(())
    }

    fn has_origin(&self) -> Result<bool> {
        let remotes = git(&self.dir, &["remote"])?;
        Ok(stdout(&remotes).lines().any(|line| line == "origin"))
    }
}

pub struct LocalSnapshot {
    tmp: tempfile::TempDir,
    sizes: std::sync::Arc<std::collections::BTreeMap<String, u64>>,
}

impl LocalSnapshot {
    pub fn sizes(&self) -> std::sync::Arc<std::collections::BTreeMap<String, u64>> {
        self.sizes.clone()
    }

    pub fn dir(&self) -> &Path {
        self.tmp.path()
    }
}

/// Whether `branch` exists on `remote`, distinguishing a missing ref (exit 2) from transport or
/// authentication errors.
fn remote_branch_exists(root: &Path, remote: &str, branch: &str) -> Result<bool> {
    let spec = format!("refs/heads/{branch}");
    let args = ["ls-remote", "--refs", "--exit-code", remote, &spec];
    let out = command(root, &args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if out.status.code() == Some(MISSING_REF_EXIT_CODE) {
        return Ok(false);
    }
    check(out, &args)?;
    Ok(true)
}

/// Tip of `branch` at `url` without cloning anything; `None` when the branch does not exist.
pub fn remote_tip(url: &str, branch: &str) -> Result<Option<String>> {
    let spec = format!("refs/heads/{branch}");
    let args = ["ls-remote", "--refs", "--exit-code", url, &spec];
    let out = command(Path::new("."), &args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    // `--exit-code` makes ls-remote exit 2 when no ref matches; an unreachable remote exits 128.
    // The numeric code is the contract, not its rendering in an error message.
    if out.status.code() == Some(MISSING_REF_EXIT_CODE) {
        return Ok(None);
    }
    let out = check(out, &args)?;
    Ok(stdout(&out)
        .lines()
        .find_map(|line| line.split_once('\t').map(|(sha, _)| sha.to_string())))
}

/// `git ls-remote --exit-code` when the remote is reachable but holds no matching ref.
const MISSING_REF_EXIT_CODE: i32 = 2;

/// Keep a depth-1 checkout of `url`'s `branch` in `dir`, returning the tip sha. Used to read
/// another aggr repository's data branch without any history.
pub fn mirror(url: &str, branch: &str, dir: &Path) -> Result<String> {
    if dir.join(".git").exists() {
        // Fetch from the effective URL but never save credentials from it in `.git/config`.
        git(dir, &["fetch", "-q", "--depth=1", url, branch])
            .with_context(|| format!("fetching {branch} from {url}"))?;
        git(dir, &["reset", "-q", "--hard", "FETCH_HEAD"])?;
    } else {
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        git(
            dir.parent().unwrap_or(Path::new(".")),
            &[
                "clone",
                "-q",
                "--depth=1",
                "--single-branch",
                "--branch",
                branch,
                url,
                &dir.to_string_lossy(),
            ],
        )
        .with_context(|| format!("cloning {branch} from {url}"))?;
    }
    if let Some(public) = redacted_remote(url) {
        git(dir, &["remote", "set-url", "origin", &public])?;
    }
    rev_parse(dir, "HEAD")?.context("mirror has no commit")
}

fn redacted_remote(raw: &str) -> Option<String> {
    let mut url = url::Url::parse(raw).ok()?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

/// Replay local commits on top of `onto`. During a rebase "theirs" is the commit being replayed,
/// i.e. this run's work, so regenerated files (state.toml, status.toml) keep the newest content;
/// seen.txt is union-merged through .gitattributes and never conflicts.
fn rebase_onto(dir: &Path, onto: &str, autostash: bool) -> Result<()> {
    let identity = identity_args(dir)?;
    let mut args: Vec<&str> = identity.iter().map(String::as_str).collect();
    args.push("rebase");
    if autostash {
        args.push("--autostash");
    }
    args.extend(["-X", "theirs", onto]);
    if git_ok(dir, &args)?.is_none() {
        let _ = git_ok(dir, &["rebase", "--abort"]);
        bail!(
            "the data branch diverged from {onto} and could not be rebased; resolve manually in {}",
            dir.display()
        );
    }
    Ok(())
}

/// `-c user.name=… -c user.email=…` for commands that create commits. Git refuses to commit or
/// rebase without an identity, and CI checkouts have none configured; nothing is written to config.
fn identity_args(dir: &Path) -> Result<Vec<String>> {
    let name = git_ok(dir, &["config", "user.name"])?.map(|out| stdout(&out));
    let email = git_ok(dir, &["config", "user.email"])?.map(|out| stdout(&out));
    let (name, email) = match (name, email) {
        (Some(name), Some(email)) if !name.is_empty() && !email.is_empty() => (name, email),
        _ => {
            let (name, email) = if std::env::var_os("GITHUB_ACTIONS").is_some() {
                ACTIONS_BOT
            } else {
                LOCAL_FALLBACK
            };
            (name.to_string(), email.to_string())
        }
    };
    Ok(vec![
        "-c".into(),
        format!("user.name={name}"),
        "-c".into(),
        format!("user.email={email}"),
    ])
}

fn rev_parse(dir: &Path, rev: &str) -> Result<Option<String>> {
    let spec = format!("{rev}^{{commit}}");
    Ok(git_ok(dir, &["rev-parse", "--verify", "-q", &spec])?.map(|out| stdout(&out)))
}

fn zero_oid(dir: &Path) -> Result<String> {
    let format = stdout(&git(dir, &["rev-parse", "--show-object-format"])?);
    Ok("0".repeat(if format == "sha256" { 64 } else { 40 }))
}

/// Every git invocation: no credential prompts, no stdin, and the C locale so the few places
/// that read git's human-facing output ("Everything up-to-date", "[rejected]", "non-fast-forward",
/// "fetch first") see the same words on every machine.
fn command(dir: &Path, args: &[&str]) -> Command {
    log::debug!("git {} (in {})", args.join(" "), dir.display());
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("LANGUAGE", "")
        .stdin(Stdio::null());
    #[cfg(test)]
    {
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
    }
    cmd
}

/// Run git and fail on a non-zero exit, with the command and stderr in the error.
fn git(dir: &Path, args: &[&str]) -> Result<Output> {
    let out = command(dir, args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    check(out, args)
}

/// Run git, returning `None` on a non-zero exit. For probes where failure is an answer.
fn git_ok(dir: &Path, args: &[&str]) -> Result<Option<Output>> {
    let out = command(dir, args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    Ok(out.status.success().then_some(out))
}

fn git_stdin(dir: &Path, args: &[&str], input: &str) -> Result<Output> {
    let mut child = command(dir, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    child
        .stdin
        .take()
        .context("git stdin")?
        .write_all(input.as_bytes())
        .context("writing to git stdin")?;
    let out = child.wait_with_output().context("waiting for git")?;
    check(out, args)
}

fn check(out: Output, args: &[&str]) -> Result<Output> {
    if out.status.success() {
        return Ok(out);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stderr = stderr.trim();
    let detail = if stderr.is_empty() {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else {
        stderr.to_string()
    };
    bail!("git {} failed ({}): {detail}", args.join(" "), out.status)
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sh(dir: &Path, args: &[&str]) -> String {
        stdout(&git(dir, args).unwrap_or_else(|err| panic!("{err:#}")))
    }

    fn identity() -> [&'static str; 4] {
        ["-c", "user.name=t", "-c", "user.email=t@t"]
    }

    fn commit_all(dir: &Path, msg: &str) {
        let mut args = identity().to_vec();
        args.extend(["commit", "-q", "-m", msg]);
        git(dir, &["add", "-A"]).unwrap();
        git(dir, &args).unwrap();
    }

    /// Bare origin + a clone with one commit on `main`.
    fn fixture() -> (TempDir, Repo) {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        git(
            tmp.path(),
            &["init", "-q", "--bare", "-b", "main", "origin.git"],
        )
        .unwrap();
        let clone = tmp.path().join("clone");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        )
        .unwrap();
        fs::write(clone.join("aggr.toml"), "[site]\n").unwrap();
        commit_all(&clone, "init");
        git(&clone, &["push", "-q", "-u", "origin", "main"]).unwrap();
        let repo = Repo::discover(&clone).unwrap();
        (tmp, repo)
    }

    fn local_fixture(with_commit: bool) -> (TempDir, Repo) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        git(tmp.path(), &["init", "-q", "-b", "main", "repo"]).unwrap();
        if with_commit {
            fs::write(root.join("aggr.toml"), "[site]\n").unwrap();
            commit_all(&root, "init");
        }
        let repo = Repo::discover(&root).unwrap();
        (tmp, repo)
    }

    fn second_clone(tmp: &TempDir, branch: &str) -> PathBuf {
        let origin = tmp.path().join("origin.git");
        let other = tmp.path().join("other");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "-b",
                branch,
                origin.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        )
        .unwrap();
        other
    }

    fn origin_file(tmp: &TempDir, branch: &str, path: &str) -> Option<String> {
        let origin = tmp.path().join("origin.git");
        git_ok(&origin, &["show", &format!("{branch}:{path}")])
            .unwrap()
            .map(|out| String::from_utf8_lossy(&out.stdout).to_string())
    }

    fn ls_remote(tmp: &TempDir) -> String {
        sh(&tmp.path().join("origin.git"), &["ls-remote", "."])
    }

    #[test]
    fn renders_commit_messages() {
        let plain = CommitMessage {
            subject: "aggr: +3 items".into(),
            ..Default::default()
        };
        assert_eq!(plain.render(), "aggr: +3 items\n");

        let full = CommitMessage {
            subject: "aggr: +3 items".into(),
            body: vec!["rust-blog: +2".into(), "hn: +1".into()],
            trailers: vec![
                ("Aggr-Version".into(), "0.1.0".into()),
                ("Aggr-Sources".into(), "2 ok, 0 error".into()),
            ],
        };
        assert_eq!(
            full.render(),
            "aggr: +3 items\n\nrust-blog: +2\nhn: +1\n\nAggr-Version: 0.1.0\nAggr-Sources: 2 ok, 0 error\n"
        );

        let trailers_only = CommitMessage {
            subject: "aggr: init".into(),
            trailers: vec![("Aggr-Version".into(), "0.1.0".into())],
            ..Default::default()
        };
        assert_eq!(
            trailers_only.render(),
            "aggr: init\n\nAggr-Version: 0.1.0\n"
        );
    }

    #[test]
    fn discovers_root_and_head() {
        let (_tmp, repo) = fixture();
        assert!(repo.root().join("aggr.toml").exists());
        assert!(repo.local_commit("HEAD").is_ok());
        assert!(repo.has_remote("origin").unwrap());
        assert!(!repo.has_remote("upstream").unwrap());
        let sub = repo.root().join("sub");
        fs::create_dir(&sub).unwrap();
        assert_eq!(Repo::discover(&sub).unwrap().root(), repo.root());
        assert!(Repo::discover(_tmp.path()).is_err());
    }

    #[test]
    fn config_provenance_requires_exact_tracked_bytes() {
        let (_tmp, repo) = fixture();
        let config = repo.root().join("aggr.toml");
        assert!(
            repo.head_matches_files(std::slice::from_ref(&config))
                .unwrap()
        );

        fs::write(&config, "[site]\ntitle = \"dirty\"\n").unwrap();
        assert!(
            !repo
                .head_matches_files(std::slice::from_ref(&config))
                .unwrap()
        );

        let untracked = repo.root().join("sources.toml");
        fs::write(&untracked, "[[sources]]\nurl = \"https://example.com\"\n").unwrap();
        assert!(!repo.head_matches_files(&[untracked]).unwrap());
        assert!(
            !repo
                .head_matches_files(&[_tmp.path().join("outside.toml")])
                .unwrap()
        );
        assert_eq!(
            repo.relative_path(&repo.root().join("nested/aggr.toml")),
            Some(PathBuf::from("nested/aggr.toml"))
        );
        assert_eq!(repo.relative_path(&_tmp.path().join("outside.toml")), None);
    }

    #[test]
    fn config_provenance_never_fetches_missing_promisor_blobs() {
        let (tmp, repo) = fixture();
        git(
            &tmp.path().join("origin.git"),
            &["config", "uploadpack.allowFilter", "true"],
        )
        .unwrap();
        git(repo.root(), &["config", "remote.origin.promisor", "true"]).unwrap();
        git(
            repo.root(),
            &["config", "remote.origin.partialclonefilter", "blob:none"],
        )
        .unwrap();
        let oid = sh(repo.root(), &["rev-parse", "HEAD:aggr.toml"]);
        let object = repo
            .root()
            .join(".git/objects")
            .join(&oid[..2])
            .join(&oid[2..]);
        fs::remove_file(object).unwrap();
        assert!(
            !repo
                .head_matches_files(&[repo.root().join("aggr.toml")])
                .unwrap()
        );
        let missing = command(repo.root(), &["cat-file", "-e", &oid])
            .env("GIT_NO_LAZY_FETCH", "1")
            .output()
            .unwrap();
        assert!(
            !missing.status.success(),
            "provenance must leave the missing object absent"
        );
    }

    #[test]
    fn local_snapshot_rejects_paths_that_alias_on_the_host_filesystem() {
        let (_tmp, repo) = fixture();
        let oid = sh(repo.root(), &["rev-parse", "HEAD:aggr.toml"]);
        for name in ["Case", "case"] {
            git(
                repo.root(),
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("100644,{oid},{name}"),
                ],
            )
            .unwrap();
        }
        let tree = sh(repo.root(), &["write-tree"]);
        let probe = tempfile::tempdir().unwrap();
        fs::write(probe.path().join("Case"), "probe").unwrap();
        let snapshot = repo.local_snapshot(&tree, true);
        if probe.path().join("case").exists() {
            assert!(
                snapshot.is_err(),
                "an archive file must not overwrite a case alias"
            );
        } else {
            let snapshot = snapshot.unwrap();
            assert!(snapshot.dir().join("Case").is_file());
            assert!(snapshot.dir().join("case").is_file());
        }
    }

    #[test]
    fn orphan_worktree_is_created_and_reused() {
        let (_tmp, repo) = fixture();
        let dir = Path::new(".aggr/data");
        let wt = repo.ensure_worktree("aggr", dir).unwrap();
        assert_eq!(wt.dir(), repo.root().join(dir));
        assert_eq!(wt.branch(), "aggr");
        assert_eq!(wt.head_sha().unwrap(), None);
        assert!(!wt.is_dirty().unwrap());

        let exclude = repo.root().join(".git/info/exclude");
        let count = |text: &str| text.lines().filter(|l| *l == "/.aggr/data/").count();
        assert_eq!(count(&fs::read_to_string(&exclude).unwrap()), 1);

        let again = repo.ensure_worktree("aggr", dir).unwrap();
        assert_eq!(again.dir(), wt.dir());
        assert_eq!(count(&fs::read_to_string(&exclude).unwrap()), 1);
        assert_eq!(sh(repo.root(), &["status", "--porcelain"]), "");
    }

    #[test]
    fn hand_deleted_worktree_is_recreated() {
        let (_tmp, repo) = fixture();
        let dir = Path::new(".aggr/data");

        // Deleted while the branch is still unborn: bootstrapped again from scratch.
        repo.ensure_worktree("aggr", dir).unwrap();
        fs::remove_dir_all(repo.root().join(".aggr")).unwrap();
        let wt = repo.ensure_worktree("aggr", dir).unwrap();
        assert_eq!(wt.head_sha().unwrap(), None);

        // Deleted after a commit: checked out again from the local branch, history intact.
        fs::write(wt.dir().join("README.md"), "data\n").unwrap();
        let msg = CommitMessage {
            subject: "aggr: init".into(),
            ..Default::default()
        };
        let sha = wt.commit(&msg).unwrap();
        assert!(sha.is_some());
        fs::remove_dir_all(repo.root().join(".aggr")).unwrap();
        let wt = repo.ensure_worktree("aggr", dir).unwrap();
        assert_eq!(wt.head_sha().unwrap(), sha);
        assert!(wt.dir().join("README.md").exists());
    }

    #[test]
    fn exclude_accepts_canonical_paths_under_a_plain_root() {
        let (tmp, _) = fixture();
        // The plain temp path (`/var/folders/…`, `C:\Users\…`) versus its canonical form
        // (`/private/var/…`, `\\?\C:\…`): the mismatch `Project::load` produces.
        let repo = Repo {
            root: tmp.path().join("clone"),
        };
        let canonical = repo.root().canonicalize().unwrap();
        assert!(
            canonical.join("_site").strip_prefix(repo.root()).is_err() || cfg!(target_os = "linux"),
            "the fixture should not be canonical already"
        );
        repo.exclude(&canonical.join("_site")).unwrap();
        repo.exclude(Path::new("/elsewhere/_site")).unwrap();

        let exclude = fs::read_to_string(repo.root().join(".git/info/exclude")).unwrap();
        assert_eq!(
            exclude
                .lines()
                .filter(|l| l.contains("_site"))
                .collect::<Vec<_>>(),
            ["/_site/"]
        );
    }

    #[test]
    fn commit_returns_sha_then_none() {
        let (_tmp, repo) = fixture();
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        let msg = CommitMessage {
            subject: "aggr: init".into(),
            trailers: vec![("Aggr-Version".into(), "0.1.0".into())],
            ..Default::default()
        };
        assert_eq!(wt.commit(&msg).unwrap(), None);

        fs::write(wt.dir().join("README.md"), "hi\n").unwrap();
        assert!(wt.is_dirty().unwrap());
        let sha = wt.commit(&msg).unwrap().expect("a commit");
        assert_eq!(wt.head_sha().unwrap().as_deref(), Some(sha.as_str()));
        assert!(!wt.is_dirty().unwrap());
        assert_eq!(wt.commit(&msg).unwrap(), None);

        let body = sh(wt.dir(), &["log", "-1", "--format=%B"]);
        assert!(body.contains("Aggr-Version: 0.1.0"), "{body}");
        let trailers = sh(
            wt.dir(),
            &[
                "log",
                "-1",
                "--format=%(trailers:key=Aggr-Version,valueonly)",
            ],
        );
        assert_eq!(trailers, "0.1.0");
        // The fallback identity depends on where the test runs: CI is the bot.
        let author = sh(wt.dir(), &["log", "-1", "--format=%an <%ae>"]);
        let expected = if std::env::var_os("GITHUB_ACTIONS").is_some() {
            format!("{} <{}>", ACTIONS_BOT.0, ACTIONS_BOT.1)
        } else {
            format!("{} <{}>", LOCAL_FALLBACK.0, LOCAL_FALLBACK.1)
        };
        assert_eq!(author, expected);
    }

    #[test]
    fn commit_uses_configured_identity() {
        let (_tmp, repo) = fixture();
        git(repo.root(), &["config", "user.name", "Someone"]).unwrap();
        git(repo.root(), &["config", "user.email", "s@example.com"]).unwrap();
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        fs::write(wt.dir().join("README.md"), "hi\n").unwrap();
        wt.commit(&CommitMessage {
            subject: "x".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            sh(wt.dir(), &["log", "-1", "--format=%an <%ae>"]),
            "Someone <s@example.com>"
        );
    }

    #[test]
    fn pushes_then_reports_up_to_date() {
        let (tmp, repo) = fixture();
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        fs::write(wt.dir().join("README.md"), "hi\n").unwrap();
        let sha = wt
            .commit(&CommitMessage {
                subject: "aggr: init".into(),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(wt.push().unwrap(), PushOutcome::Pushed);
        assert_eq!(wt.push().unwrap(), PushOutcome::UpToDate);
        assert!(ls_remote(&tmp).contains(&format!("{sha}\trefs/heads/aggr")));
    }

    #[test]
    fn existing_remote_branch_is_checked_out_and_updated() {
        let (tmp, repo) = fixture();
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        fs::write(wt.dir().join("README.md"), "hi\n").unwrap();
        wt.commit(&CommitMessage {
            subject: "aggr: init".into(),
            ..Default::default()
        })
        .unwrap();
        wt.push().unwrap();

        // A fresh clone (what CI sees) picks up the remote branch.
        let fresh = tmp.path().join("fresh");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                tmp.path().join("origin.git").to_str().unwrap(),
                fresh.to_str().unwrap(),
            ],
        )
        .unwrap();
        let fresh_repo = Repo::discover(&fresh).unwrap();
        let fresh_wt = fresh_repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        assert_eq!(fresh_wt.head_sha().unwrap(), wt.head_sha().unwrap());
        assert!(fresh_wt.dir().join("README.md").exists());

        // Someone else pushes; the persistent local worktree fast-forwards on the next ensure.
        let other = second_clone(&tmp, "aggr");
        fs::write(other.join("more.txt"), "x\n").unwrap();
        commit_all(&other, "more");
        git(&other, &["push", "-q", "origin", "aggr"]).unwrap();
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        assert!(wt.dir().join("more.txt").exists());
    }

    #[test]
    fn push_rebases_on_rejection() {
        let (tmp, repo) = fixture();
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        fs::write(wt.dir().join("README.md"), "hi\n").unwrap();
        wt.commit(&CommitMessage {
            subject: "aggr: init".into(),
            ..Default::default()
        })
        .unwrap();
        wt.push().unwrap();

        let other = second_clone(&tmp, "aggr");
        fs::write(other.join("theirs.txt"), "theirs\n").unwrap();
        commit_all(&other, "theirs");
        git(&other, &["push", "-q", "origin", "aggr"]).unwrap();

        fs::write(wt.dir().join("ours.txt"), "ours\n").unwrap();
        wt.commit(&CommitMessage {
            subject: "ours".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(wt.push().unwrap(), PushOutcome::Pushed);
        assert_eq!(
            origin_file(&tmp, "aggr", "ours.txt").as_deref(),
            Some("ours\n")
        );
        assert_eq!(
            origin_file(&tmp, "aggr", "theirs.txt").as_deref(),
            Some("theirs\n")
        );
        assert_eq!(sh(wt.dir(), &["rev-list", "--count", "HEAD"]), "3");
    }

    #[test]
    fn seen_lines_union_merge_on_rebase() {
        let (tmp, repo) = fixture();
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        fs::write(
            wt.dir().join(".gitattributes"),
            "sources/*/seen.txt merge=union\n",
        )
        .unwrap();
        fs::create_dir_all(wt.dir().join("sources/x")).unwrap();
        fs::write(wt.dir().join("sources/x/seen.txt"), "k0 2026-01-01\n").unwrap();
        wt.commit(&CommitMessage {
            subject: "aggr: init".into(),
            ..Default::default()
        })
        .unwrap();
        wt.push().unwrap();

        let other = second_clone(&tmp, "aggr");
        fs::write(
            other.join("sources/x/seen.txt"),
            "k0 2026-01-01\nk1 2026-09-01\n",
        )
        .unwrap();
        commit_all(&other, "theirs");
        git(&other, &["push", "-q", "origin", "aggr"]).unwrap();

        fs::write(
            wt.dir().join("sources/x/seen.txt"),
            "k0 2026-01-01\nk2 2026-09-02\n",
        )
        .unwrap();
        wt.commit(&CommitMessage {
            subject: "ours".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(wt.push().unwrap(), PushOutcome::Pushed);
        let seen = origin_file(&tmp, "aggr", "sources/x/seen.txt").unwrap();
        assert!(seen.contains("k1 2026-09-01"), "{seen}");
        assert!(seen.contains("k2 2026-09-02"), "{seen}");
        assert_eq!(seen.matches("k0").count(), 1, "{seen}");
    }

    #[test]
    fn conflicting_regenerated_file_keeps_ours() {
        let (tmp, repo) = fixture();
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        fs::write(wt.dir().join("status.toml"), "a = 1\n").unwrap();
        wt.commit(&CommitMessage {
            subject: "aggr: init".into(),
            ..Default::default()
        })
        .unwrap();
        wt.push().unwrap();

        let other = second_clone(&tmp, "aggr");
        fs::write(other.join("status.toml"), "a = 2\n").unwrap();
        commit_all(&other, "theirs");
        git(&other, &["push", "-q", "origin", "aggr"]).unwrap();

        fs::write(wt.dir().join("status.toml"), "a = 3\n").unwrap();
        wt.commit(&CommitMessage {
            subject: "ours".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(wt.push().unwrap(), PushOutcome::Pushed);
        assert_eq!(
            origin_file(&tmp, "aggr", "status.toml").as_deref(),
            Some("a = 3\n")
        );
    }

    #[test]
    fn update_ref_is_pushed() {
        let (tmp, repo) = fixture();
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        fs::write(wt.dir().join("README.md"), "hi\n").unwrap();
        let sha = wt
            .commit(&CommitMessage {
                subject: "aggr: init".into(),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        wt.push().unwrap();
        wt.update_ref("refs/aggr/last-good", &sha).unwrap();
        assert!(ls_remote(&tmp).contains(&format!("{sha}\trefs/aggr/last-good")));
        assert_eq!(
            wt.rev_parse("refs/aggr/last-good").unwrap().as_deref(),
            Some(sha.as_str())
        );
        assert_eq!(wt.rev_parse("refs/aggr/nope").unwrap(), None);

        // Pointers advance but never regress.
        fs::write(wt.dir().join("b.txt"), "b\n").unwrap();
        let sha2 = wt
            .commit(&CommitMessage {
                subject: "b".into(),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        wt.update_ref("refs/aggr/last-good", &sha2).unwrap();
        let err = wt.update_ref("refs/aggr/last-good", &sha).unwrap_err();
        assert!(err.to_string().contains("cannot move backwards"), "{err:#}");
        assert!(ls_remote(&tmp).contains(&format!("{sha2}\trefs/aggr/last-good")));
    }

    #[test]
    fn update_ref_recovers_missing_history_in_a_fresh_shallow_clone() {
        for restore_local_pointer in [false, true] {
            let (tmp, repo) = fixture();
            let wt = repo
                .ensure_worktree("aggr", Path::new(".aggr/data"))
                .unwrap();
            fs::write(wt.dir().join("a"), "a").unwrap();
            commit_all(wt.dir(), "first");
            wt.push().unwrap();
            let first = wt.head_sha().unwrap().unwrap();
            wt.update_ref("refs/aggr/last-good", &first).unwrap();
            fs::write(wt.dir().join("b"), "b").unwrap();
            commit_all(wt.dir(), "second");
            wt.push().unwrap();

            let fresh = tmp.path().join("fresh");
            let origin = url::Url::from_file_path(tmp.path().join("origin.git")).unwrap();
            git(
                tmp.path(),
                &[
                    "clone",
                    "-q",
                    "--depth=1",
                    "--no-single-branch",
                    origin.as_str(),
                    fresh.to_str().unwrap(),
                ],
            )
            .unwrap();
            let fresh_wt = Repo::discover(&fresh)
                .unwrap()
                .ensure_worktree("aggr", Path::new(".aggr/data"))
                .unwrap();
            assert_eq!(
                sh(fresh_wt.dir(), &["rev-parse", "--is-shallow-repository"]),
                "true"
            );
            assert!(
                git_ok(fresh_wt.dir(), &["cat-file", "-e", &first])
                    .unwrap()
                    .is_none()
            );
            if restore_local_pointer {
                git(
                    fresh_wt.dir(),
                    &[
                        "fetch",
                        "--no-tags",
                        "origin",
                        "refs/aggr/last-good:refs/aggr/last-good",
                    ],
                )
                .unwrap();
            }
            fs::write(fresh_wt.dir().join("c"), "c").unwrap();
            commit_all(fresh_wt.dir(), "third");
            fresh_wt.push().unwrap();
            let tip = fresh_wt.head_sha().unwrap().unwrap();
            fresh_wt.update_ref("refs/aggr/last-good", &tip).unwrap();
            assert!(ls_remote(&tmp).contains(&format!("{tip}\trefs/aggr/last-good")));
            assert_eq!(sh(fresh_wt.dir(), &["rev-list", "--count", "HEAD"]), "3");
        }
    }

    #[test]
    fn update_ref_keeps_a_newer_remote_pointer() {
        let (tmp, repo) = fixture();
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        fs::write(wt.dir().join("a"), "a").unwrap();
        commit_all(wt.dir(), "first");
        wt.push().unwrap();
        let first = wt.head_sha().unwrap().unwrap();
        let other = second_clone(&tmp, "aggr");
        fs::write(other.join("b"), "b").unwrap();
        commit_all(&other, "second");
        git(
            &other,
            &["push", "-q", "origin", "aggr", "HEAD:refs/aggr/last-good"],
        )
        .unwrap();
        let newer = sh(&other, &["rev-parse", "HEAD"]);
        wt.update_ref("refs/aggr/last-good", &first).unwrap();
        assert!(ls_remote(&tmp).contains(&format!("{newer}\trefs/aggr/last-good")));
        assert_eq!(wt.rev_parse("refs/aggr/last-good").unwrap(), Some(newer));
        assert_eq!(wt.head_sha().unwrap(), Some(first));
    }

    #[test]
    fn no_remote_is_reported() {
        let (_tmp, repo) = local_fixture(true);
        assert!(!repo.has_remote("origin").unwrap());
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        fs::write(wt.dir().join("README.md"), "hi\n").unwrap();
        let sha = wt
            .commit(&CommitMessage {
                subject: "aggr: init".into(),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        assert_eq!(wt.push().unwrap(), PushOutcome::NoRemote);
        wt.update_ref("refs/aggr/last-good", &sha).unwrap();
        assert_eq!(
            wt.rev_parse("refs/aggr/last-good").unwrap().as_deref(),
            Some(sha.as_str())
        );
    }

    #[test]
    fn unborn_main_still_gets_a_worktree() {
        let (_tmp, repo) = local_fixture(false);
        assert!(repo.local_commit("HEAD").is_err());
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        assert_eq!(wt.head_sha().unwrap(), None);
        fs::write(wt.dir().join("README.md"), "hi\n").unwrap();
        assert!(
            wt.commit(&CommitMessage {
                subject: "aggr: init".into(),
                ..Default::default()
            })
            .unwrap()
            .is_some()
        );
        assert_eq!(
            sh(repo.root(), &["branch", "--list", "aggr"])
                .trim_start_matches('+')
                .trim(),
            "aggr"
        );
    }

    #[test]
    fn absolute_dir_outside_root_is_not_excluded() {
        let (tmp, repo) = local_fixture(true);
        let outside = tmp.path().join("elsewhere");
        let wt = repo.ensure_worktree("aggr", &outside).unwrap();
        assert_eq!(wt.dir(), outside);
        let exclude = fs::read_to_string(repo.root().join(".git/info/exclude")).unwrap_or_default();
        assert!(!exclude.contains("elsewhere"), "{exclude}");
    }

    #[test]
    fn foreign_directory_is_refused() {
        let (_tmp, repo) = local_fixture(true);
        let dir = repo.root().join(".aggr/data");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("stray.txt"), "x").unwrap();
        let err = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap_err();
        assert!(format!("{err:#}").contains("not a worktree"), "{err:#}");
    }

    #[test]
    fn command_pins_the_locale_and_disables_prompts() {
        let cmd = command(Path::new("."), &["status"]);
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for (key, value) in [
            ("LC_ALL", "C"),
            ("LANG", "C"),
            ("LANGUAGE", ""),
            ("GIT_TERMINAL_PROMPT", "0"),
        ] {
            assert!(
                envs.contains(&(key.to_string(), Some(value.to_string()))),
                "{key}={value:?} missing from {envs:?}"
            );
        }
    }

    #[test]
    fn remote_tip_distinguishes_a_missing_branch_from_an_unreachable_remote() {
        let (tmp, repo) = fixture();
        let origin = tmp.path().join("origin.git");
        let url = origin.to_str().unwrap();
        assert_eq!(remote_tip(url, "aggr").unwrap(), None);

        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        fs::write(wt.dir().join("README.md"), "data\n").unwrap();
        let sha = wt
            .commit(&CommitMessage {
                subject: "aggr: init".into(),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        wt.push().unwrap();
        assert_eq!(
            remote_tip(url, "aggr").unwrap().as_deref(),
            Some(sha.as_str())
        );

        let missing = tmp.path().join("nowhere.git");
        let err = remote_tip(missing.to_str().unwrap(), "aggr").unwrap_err();
        assert!(format!("{err:#}").contains("ls-remote"), "{err:#}");
    }

    #[test]
    fn redacted_remote_strips_credentials_query_and_fragment() {
        let cases = [
            // Credentials are the reason this exists: they must never reach `.git/config`.
            (
                "https://user:s3cret@github.com/o/r.git",
                Some("https://github.com/o/r.git"),
            ),
            (
                "https://x-access-token:ghp_abc@github.com/o/r.git",
                Some("https://github.com/o/r.git"),
            ),
            // Query and fragment could also smuggle a token; they are dropped as well.
            (
                "https://github.com/o/r.git?token=abc#frag",
                Some("https://github.com/o/r.git"),
            ),
            // A plain URL is returned unchanged (the parser keeps a trailing path as is).
            (
                "https://github.com/o/r.git",
                Some("https://github.com/o/r.git"),
            ),
            // ssh:// URLs parse; the transport user is stripped like any other username. The
            // mirror still fetches from the effective URL, so this only changes the label.
            (
                "ssh://git@github.com/o/r.git",
                Some("ssh://github.com/o/r.git"),
            ),
            // SCP-style remotes are not URLs for `url::Url`, so nothing is redacted and `mirror`
            // leaves origin exactly as cloned. Such a remote carries a transport user, never a
            // password, so no credential is retained by keeping it.
            ("git@github.com:o/r.git", None),
        ];
        for (raw, expected) in cases {
            assert_eq!(redacted_remote(raw).as_deref(), expected, "{raw}");
        }
    }

    #[test]
    fn interrupted_atomic_writes_are_never_committed() {
        // A process killed between creating tempfile's `.tmpXXXXXX` and persisting it leaves the
        // file under `items/`; the bootstrap `.gitignore` keeps `git add -A` from staging it.
        let (_tmp, repo) = local_fixture(true);
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        let store = crate::store::Store::open(wt.dir());
        assert!(store.bootstrap().unwrap());
        let items = wt.dir().join("items/demo/2026/09");
        fs::create_dir_all(&items).unwrap();
        fs::write(items.join(".tmpAbC123"), "partial").unwrap();
        fs::write(items.join("2026-09-01-hello.md"), "---\ntitle: x\n---\n").unwrap();
        wt.commit(&CommitMessage {
            subject: "aggr: init".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
        let tree = sh(wt.dir(), &["ls-tree", "-r", "--name-only", "HEAD"]);
        assert!(tree.contains(".gitignore"), "{tree}");
        assert!(
            tree.contains("items/demo/2026/09/2026-09-01-hello.md"),
            "{tree}"
        );
        assert!(!tree.contains(".tmpAbC123"), "{tree}");
        assert!(
            !wt.is_dirty().unwrap(),
            "ignored files leave the tree clean"
        );
    }

    #[test]
    fn push_rebases_after_rejection_in_single_branch_shallow_clone() {
        let (tmp, repo) = fixture();
        let wt = repo
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();
        fs::write(wt.dir().join("a"), "a").unwrap();
        commit_all(wt.dir(), "first");
        wt.push().unwrap();

        // Simulate GitHub Actions `actions/checkout`: shallow, single-branch clone of `main`.
        let runner = tmp.path().join("runner");
        let origin = url::Url::from_file_path(tmp.path().join("origin.git")).unwrap();
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--depth=1",
                "--single-branch",
                origin.as_str(),
                runner.to_str().unwrap(),
            ],
        )
        .unwrap();
        let runner_wt = Repo::discover(&runner)
            .unwrap()
            .ensure_worktree("aggr", Path::new(".aggr/data"))
            .unwrap();

        // Advance origin/aggr from the first checkout so runner's push is rejected.
        fs::write(wt.dir().join("b"), "b").unwrap();
        commit_all(wt.dir(), "second");
        wt.push().unwrap();

        fs::write(runner_wt.dir().join("c"), "c").unwrap();
        commit_all(runner_wt.dir(), "third");
        assert_eq!(runner_wt.push().unwrap(), PushOutcome::Pushed);
        assert!(runner_wt.dir().join("b").exists());
        assert!(runner_wt.dir().join("c").exists());
    }
}
