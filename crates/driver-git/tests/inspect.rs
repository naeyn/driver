//! Repository inspection, identity, exclude file, process hygiene.

mod common;

use common::*;
use driver_git::*;

#[test]
fn opens_and_reports_basic_state() {
    let t = TestRepo::new();
    assert!(Repo::is_repo_with(&t.root, &t.opts));
    assert!(same_dir(t.repo.root(), &t.root));
    assert!(t.repo.git_version().major >= 2);
    assert_eq!(t.repo.current_branch().unwrap().as_deref(), Some("main"));
    assert_eq!(t.repo.default_target_branch().unwrap(), "main");
    assert_eq!(t.repo.head().unwrap().unwrap().as_str(), t.rev("HEAD"));
    assert_eq!(
        t.repo.branch_tip("main").unwrap().unwrap().as_str(),
        t.rev("main")
    );
    assert_eq!(
        t.repo
            .branch_tip("refs/heads/main")
            .unwrap()
            .unwrap()
            .as_str(),
        t.rev("main")
    );
    assert_eq!(t.repo.branch_tip("nope").unwrap(), None);
    assert_eq!(
        t.repo.resolve_commit("HEAD").unwrap().as_str(),
        t.rev("HEAD")
    );
    assert!(matches!(
        t.repo.resolve_commit("no-such-rev"),
        Err(Error::InvalidRevision(_))
    ));
    assert!(matches!(
        t.repo.resolve_commit("--output=x"),
        Err(Error::InvalidRevision(_))
    ));
    assert!(!t.repo.is_dirty().unwrap());

    // Opening from a subdirectory finds the top level.
    t.write("sub/dir/f.txt", "x\n");
    let r = Repo::open_with(t.root.join("sub").join("dir"), t.opts.clone()).unwrap();
    assert!(same_dir(r.root(), &t.root));
}

#[test]
fn not_a_repository() {
    let t = TestRepo::new();
    let plain = t.base.path().join("plain dir");
    std::fs::create_dir_all(&plain).unwrap();
    assert!(!Repo::is_repo_with(&plain, &t.opts));
    assert!(!Repo::is_repo_with(plain.join("missing"), &t.opts));
    match Repo::open_with(&plain, t.opts.clone()) {
        Err(e @ Error::NotARepository { .. }) => assert_eq!(e.kind(), ErrorKind::NotARepository),
        other => panic!("expected NotARepository, got {other:?}"),
    }
    assert!(matches!(
        Repo::open_with(plain.join("missing"), t.opts.clone()),
        Err(Error::NotARepository { .. })
    ));
}

#[test]
fn missing_git_executable_is_a_spawn_error() {
    let t = TestRepo::new();
    let opts = GitOptions {
        program: t.base.path().join("no-such-git.exe"),
        ..t.opts.clone()
    };
    assert!(matches!(
        Repo::open_with(&t.root, opts.clone()),
        Err(Error::Spawn { .. })
    ));
    assert!(!Repo::is_repo_with(&t.root, &opts));
}

#[test]
fn status_reports_staged_unstaged_untracked_but_not_ignored() {
    let t = TestRepo::new();
    t.write(".gitignore", "*.log\n");
    t.write("a.txt", "a\n");
    t.write("b.txt", "b\n");
    t.commit_all("files");
    t.write("a.txt", "a changed\n");
    t.write("b.txt", "b staged\n");
    t.git(&["add", "b.txt"]);
    t.write("new file ä.txt", "new\n");
    t.write("debug.log", "ignored\n");
    let mut st = t.repo.status().unwrap();
    st.sort_by(|a, b| a.path.cmp(&b.path));
    let got: Vec<(&str, &str)> = st
        .iter()
        .map(|e| (e.path.as_str(), e.code.as_str()))
        .collect();
    assert_eq!(
        got,
        vec![("a.txt", " M"), ("b.txt", "M "), ("new file ä.txt", "??")]
    );
    assert!(st[1].is_staged() && !st[0].is_staged());
    assert!(st[2].is_untracked());
    assert!(t.repo.is_dirty().unwrap());
}

#[test]
fn detached_and_unborn_heads() {
    let t = TestRepo::new();
    t.git(&["checkout", "-q", "--detach"]);
    assert_eq!(t.repo.current_branch().unwrap(), None);
    assert!(matches!(
        t.repo.default_target_branch(),
        Err(Error::DetachedHead)
    ));

    let e = TestRepo::empty();
    assert_eq!(e.repo.current_branch().unwrap().as_deref(), Some("main"));
    assert_eq!(e.repo.head().unwrap(), None);
    assert_eq!(e.repo.default_target_branch().unwrap(), "main");
}

#[test]
fn user_identity_from_config_and_fallback() {
    let t = TestRepo::new();
    // No identity configured anywhere (isolated config): fall back to the OS user.
    let fb = t.repo.user_identity();
    assert!(!fb.name.is_empty() && !fb.email.is_empty());
    let os_user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok();
    if let Some(u) = os_user.filter(|u| !u.trim().is_empty()) {
        assert_eq!(fb.name, u.trim());
    }
    if std::env::var("EMAIL").is_err() {
        assert!(fb.email.ends_with("@localhost"), "{}", fb.email);
    }

    t.set_user("Repo User", "repo@example.com");
    assert_eq!(
        t.repo.user_identity(),
        Identity::new("Repo User", "repo@example.com")
    );
    t.git(&["config", "author.name", "Author Override"]);
    assert_eq!(
        t.repo.user_identity(),
        Identity::new("Author Override", "repo@example.com")
    );
}

#[test]
fn ensure_excluded_is_idempotent() {
    let t = TestRepo::new();
    let exclude = t.root.join(".git").join("info").join("exclude");
    // Existing content without a trailing newline.
    std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    std::fs::write(&exclude, "# user rules\n*.tmp").unwrap();
    assert!(t.repo.ensure_driver_excluded().unwrap());
    assert!(!t.repo.ensure_driver_excluded().unwrap());
    assert!(!t.repo.ensure_excluded(".driver/").unwrap());
    let text = std::fs::read_to_string(&exclude).unwrap();
    assert_eq!(text, "# user rules\n*.tmp\n.driver/\n");
    t.write(".driver/state.json", "{}");
    assert!(!t.repo.is_dirty().unwrap());
    assert!(t.repo.ensure_excluded("*.cache").unwrap());
    assert!(matches!(
        t.repo.ensure_excluded("a\nb"),
        Err(Error::InvalidPath(_))
    ));

    // Missing info directory is created; works from a linked worktree too (common dir).
    let t2 = TestRepo::new();
    std::fs::remove_dir_all(t2.root.join(".git").join("info")).ok();
    let wt = t2.session("s1");
    let in_wt = Repo::open_with(&wt, t2.opts.clone()).unwrap();
    assert!(in_wt.ensure_driver_excluded().unwrap());
    assert!(!t2.repo.ensure_driver_excluded().unwrap());
}

#[test]
fn errors_serialize_and_carry_stderr() {
    let t = TestRepo::new();
    let err = t
        .repo
        .merge("no-such-branch", "main", &MergeOptions::squash("x"))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
    let json = serde_json::to_string(&err.kind()).unwrap();
    assert_eq!(json, "\"not_found\"");

    // A failing git command keeps git's stderr.
    let dir = t.wt_dir("s1");
    t.repo.create_worktree("s1", "main", &dir).unwrap();
    let err = t
        .repo
        .create_worktree("s1", "main", &t.wt_dir("s1b"))
        .unwrap_err();
    assert!(matches!(err, Error::BranchExists(_)));
    let err = t
        .repo
        .create_worktree("s2", "no-such-base", &t.wt_dir("s2"))
        .unwrap_err();
    assert!(matches!(err, Error::InvalidRevision(_)), "{err:?}");
}

/// Hooks in the repository must never run for the engine's git commands.
#[test]
fn user_hooks_never_run() {
    let t = TestRepo::new();
    let marker = t.base.path().join("hook-ran");
    let marker_posix = marker.to_string_lossy().replace('\\', "/");
    let hooks = t.root.join(".git").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    for name in [
        "post-checkout",
        "post-merge",
        "pre-commit",
        "commit-msg",
        "reference-transaction",
    ] {
        let script = format!("#!/bin/sh\necho {name} >> \"{marker_posix}\"\nexit 0\n");
        let p = hooks.join(name);
        std::fs::write(&p, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    // Sanity check: plain git does run them.
    t.git(&["checkout", "-q", "-b", "probe"]);
    assert!(
        marker.exists(),
        "test hooks are not runnable on this system"
    );
    t.git(&["checkout", "-q", "main"]);
    std::fs::remove_file(&marker).unwrap();

    // The engine: worktree creation (post-checkout), commits, ref updates, a merge into
    // the checked-out target (post-merge).
    t.set_user("U", "u@example.com");
    let dir = t.wt_dir("s1");
    t.repo.create_worktree("s1", "main", &dir).unwrap();
    write_in(&dir, "feature.txt", "feature\n");
    let c = t
        .repo
        .capture_worktree("s1", "agent work", &Identity::driver())
        .unwrap();
    assert!(c.is_some());
    t.repo
        .commit_user_edits(
            "s1",
            &[FileEdit::ReplaceFile {
                path: "feature.txt".into(),
                content: "edited\n".into(),
            }],
            "user edit",
            None,
        )
        .unwrap();
    t.repo.snapshot("pair").unwrap();
    let out = t
        .repo
        .merge("driver/s1", "main", &MergeOptions::squash("merge"))
        .unwrap();
    assert!(out.updated_checkout.is_some());
    t.repo.remove_session("s1", "main", false).unwrap();
    assert!(
        !marker.exists(),
        "a hook ran: {}",
        std::fs::read_to_string(&marker).unwrap_or_default()
    );
}
