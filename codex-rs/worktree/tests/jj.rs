#![allow(clippy::expect_used)]

//! Managed checkouts in colocated Jujutsu repositories. Skipped without `jj`.
//!
//! Each test re-runs itself in a child process whose `JJ_CONFIG` names a
//! test-only file, so neither the fixture nor the code under test reads the
//! developer's jj configuration.

use codex_worktree::CreateWorktree;
use codex_worktree::ManagedWorktree;
use codex_worktree::WorktreeManager;
use codex_worktree::WorktreeSettings;
use codex_worktree::manual_removal_instructions;
use pretty_assertions::assert_eq;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use tempfile::TempDir;

const ISOLATED_CHILD: &str = "CODEX_WORKTREE_JJ_TEST_CHILD";
const TEST_CONFIG: &str = "\
user.name = \"Codex Worktree Test\"
user.email = \"codex-worktree-test@example.invalid\"
";

struct JjFixture {
    _temp_dir: TempDir,
    codex_home: PathBuf,
    repository: PathBuf,
}

impl JjFixture {
    /// In the test process, runs `test` in an isolated child process and returns
    /// `None`; in that child, returns the fixture the test body should use.
    /// Also returns `None` when `jj` is not installed.
    fn isolated(test: &str) -> Option<Self> {
        if std::env::var_os(ISOLATED_CHILD).is_none() {
            run_isolated_child(test);
            return None;
        }

        let temp_dir = tempfile::tempdir().expect("create temporary test directory");
        let temp_root = dunce::canonicalize(temp_dir.path()).expect("canonicalize temporary root");
        let codex_home = temp_root.join("codex-home");
        let repository = temp_root.join("project");
        fs::create_dir_all(&codex_home).expect("create Codex home");
        run_jj(&temp_root, &["git", "init", "--colocate", "project"]);
        fs::create_dir_all(repository.join("nested")).expect("create nested directory");
        fs::write(repository.join("README.md"), "initial\n").expect("write tracked file");
        fs::write(repository.join("nested/tracked.txt"), "nested\n").expect("write nested file");
        fs::write(repository.join(".gitignore"), ".env\n").expect("write ignore rules");
        run_jj(&repository, &["commit", "--message", "initial"]);

        Some(Self {
            _temp_dir: temp_dir,
            codex_home,
            repository,
        })
    }

    fn manager(&self) -> WorktreeManager {
        WorktreeManager::new(
            WorktreeSettings::from_desktop_config(&self.codex_home, /*desktop*/ None)
                .expect("load default worktree settings"),
        )
    }

    fn create(&self, source_cwd: &Path, base: Option<&str>) -> anyhow::Result<ManagedWorktree> {
        self.manager().create(&CreateWorktree {
            source_cwd: source_cwd.to_path_buf(),
            base: base.map(str::to_owned),
        })
    }

    fn workspace_names(&self) -> Vec<String> {
        run_jj(
            &self.repository,
            &["workspace", "list", "--template", r#"name ++ "\n""#],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }
}

fn run_isolated_child(test: &str) {
    let available = Command::new("jj")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !available {
        eprintln!("skipping {test}: jj is not installed");
        return;
    }

    let config_dir = tempfile::tempdir().expect("create jj config directory");
    let config = config_dir.path().join("config.toml");
    fs::write(&config, TEST_CONFIG).expect("write test jj config");
    let output = Command::new(std::env::current_exe().expect("locate test binary"))
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(ISOLATED_CHILD, "1")
        .env("JJ_CONFIG", &config)
        .output()
        .unwrap_or_else(|error| panic!("run isolated {test}: {error}"));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "isolated {test} failed\nstdout:\n{stdout}\nstderr:\n{stderr}",
    );
}

fn run_jj(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("jj")
        .current_dir(cwd)
        .args(["--color=never", "--no-pager"])
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("run jj {args:?} in {cwd:?}: {error}"));
    assert!(
        output.status.success(),
        "jj {args:?} failed in {cwd:?}: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).expect("jj output is UTF-8")
}

fn run_git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("run git {args:?} in {cwd:?}: {error}"));
    assert!(
        output.status.success(),
        "git {args:?} failed in {cwd:?}: {}",
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout)
        .expect("git output is UTF-8")
        .trim()
        .to_owned()
}

fn bucket_name(checkout: &ManagedWorktree) -> String {
    checkout
        .root
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .expect("UTF-8 bucket name")
        .to_owned()
}

#[test]
fn creation_registers_a_colocated_jj_workspace_that_listing_and_binding_accept() {
    let Some(fixture) = JjFixture::isolated(
        "creation_registers_a_colocated_jj_workspace_that_listing_and_binding_accept",
    ) else {
        return;
    };
    let manager = fixture.manager();
    let checkout = fixture
        .create(&fixture.repository.join("nested"), /*base*/ None)
        .expect("create jj workspace");

    assert!(checkout.root.join(".jj").is_dir());
    assert!(checkout.root.join(".git").is_file());
    assert_eq!(checkout.cwd, checkout.root.join("nested"));
    assert_eq!(
        fs::read_to_string(checkout.root.join("README.md")).expect("read checked out file"),
        "initial\n",
    );
    assert_eq!(
        checkout.head_sha,
        run_git(&fixture.repository, &["rev-parse", "HEAD"]),
    );
    assert_eq!(
        run_git(&checkout.root, &["rev-parse", "HEAD"]),
        checkout.head_sha
    );
    assert!(
        fixture
            .workspace_names()
            .contains(&format!("codex-{}", bucket_name(&checkout))),
    );
    assert_eq!(
        manager
            .list(&fixture.repository.join("nested"))
            .expect("list managed worktrees"),
        vec![checkout.clone()],
    );
    assert_eq!(
        manual_removal_instructions(&checkout.root),
        "run `jj workspace forget` inside <checkout-path>, then delete <checkout-path>",
    );

    let thread_id = "019f1234-5678-7000-8000-000000000001";
    manager
        .bind_thread(&checkout.root, thread_id)
        .expect("bind jj workspace to thread");
    assert_eq!(
        manager.owner(&checkout.root).expect("read owner"),
        Some(thread_id.to_owned()),
    );
}

#[test]
fn removal_snapshots_and_forgets_the_jj_workspace_after_refusing_ignored_files() {
    let Some(fixture) = JjFixture::isolated(
        "removal_snapshots_and_forgets_the_jj_workspace_after_refusing_ignored_files",
    ) else {
        return;
    };
    let manager = fixture.manager();
    let checkout = fixture
        .create(&fixture.repository, /*base*/ None)
        .expect("create jj workspace");
    let bucket = checkout.root.parent().expect("bucket").to_path_buf();

    fs::write(checkout.root.join(".env"), "secret\n").expect("write ignored file");
    assert!(
        manager
            .remove(&fixture.repository, &checkout.root)
            .expect_err("refuse ignored local files")
            .to_string()
            .contains("ignored local files")
    );
    fs::remove_file(checkout.root.join(".env")).expect("remove ignored file");

    // Never seen by a jj command before removal, so only the removal snapshot records it.
    fs::write(checkout.root.join("unsaved.txt"), "local work\n").expect("write new file");
    manager
        .remove(&fixture.repository, &checkout.root)
        .expect("remove jj workspace");

    assert!(!checkout.root.exists());
    assert!(!bucket.exists());
    assert_eq!(fixture.workspace_names(), vec!["default".to_owned()]);
    assert_eq!(
        manager
            .list(&fixture.repository)
            .expect("list managed worktrees"),
        Vec::new(),
    );
    assert_eq!(
        run_jj(
            &fixture.repository,
            &[
                "file",
                "show",
                "--revision",
                r#"latest(files("unsaved.txt"))"#,
                "unsaved.txt",
            ],
        ),
        "local work\n",
    );
}

#[test]
fn creation_rolls_back_the_jj_workspace_when_the_base_lacks_the_source_subdirectory() {
    let Some(fixture) = JjFixture::isolated(
        "creation_rolls_back_the_jj_workspace_when_the_base_lacks_the_source_subdirectory",
    ) else {
        return;
    };
    let initial = run_git(&fixture.repository, &["rev-parse", "HEAD"]);
    fs::create_dir_all(fixture.repository.join("later")).expect("create later directory");
    fs::write(fixture.repository.join("later/file.txt"), "later\n").expect("write later file");
    run_jj(&fixture.repository, &["commit", "--message", "later"]);

    let error = fixture
        .create(&fixture.repository.join("later"), Some(&initial))
        .expect_err("reject a base without the source directory");

    assert!(error.to_string().contains("safe working directory"));
    assert_eq!(fixture.workspace_names(), vec!["default".to_owned()]);
    let pool = fixture.manager().settings().root.clone();
    assert_eq!(
        fs::read_dir(&pool)
            .expect("read managed root")
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .count(),
        0,
    );
}

#[test]
fn failed_jj_creation_rolls_back_only_its_own_workspace() {
    let Some(fixture) = JjFixture::isolated("failed_jj_creation_rolls_back_only_its_own_workspace")
    else {
        return;
    };
    let unrelated = fixture
        .repository
        .parent()
        .expect("temporary root")
        .join("unrelated");
    run_jj(
        &fixture.repository,
        &[
            "workspace",
            "add",
            "--name",
            "unrelated",
            unrelated.to_str().expect("UTF-8 workspace path"),
        ],
    );
    // Git resolves this commit, but jj does not import refs outside heads,
    // tags, and remotes, so the workspace cannot be created on it.
    let tree = run_git(&fixture.repository, &["rev-parse", "HEAD^{tree}"]);
    let hidden = run_git(
        &fixture.repository,
        &[
            "-c",
            "user.name=Codex Worktree Test",
            "-c",
            "user.email=codex-worktree-test@example.invalid",
            "commit-tree",
            &tree,
            "-m",
            "hidden",
        ],
    );
    run_git(
        &fixture.repository,
        &["update-ref", "refs/codex-test/hidden", &hidden],
    );

    let error = fixture
        .create(&fixture.repository, Some(&hidden))
        .expect_err("reject a base jj cannot resolve");

    assert!(
        format!("{error:#}").contains("cannot create managed jj workspace"),
        "{error:#}",
    );
    let mut names = fixture.workspace_names();
    names.sort();
    assert_eq!(names, vec!["default".to_owned(), "unrelated".to_owned()]);
    assert!(unrelated.join(".jj").is_dir());
    assert_eq!(
        fs::read_dir(&fixture.manager().settings().root)
            .expect("read managed root")
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .count(),
        0,
    );
}

#[test]
fn manual_removal_instructions_use_git_for_a_checkout_without_jj_metadata() {
    let checkout = tempfile::tempdir().expect("create checkout directory");
    assert_eq!(
        manual_removal_instructions(checkout.path()),
        "run `git worktree remove <checkout-path>` without --force from the source repository",
    );
}
