//! Implementer worktrees: create, list, capture, remove, attach.

mod common;

use common::*;
use driver_git::*;

#[test]
fn create_list_and_branches() {
    let t = TestRepo::new();
    let first = t.rev("main");
    t.write("second.txt", "2\n");
    t.commit_all("second");

    let dir = t.wt_dir("s1");
    let info = t.repo.create_worktree("s1", "main", &dir).unwrap();
    assert!(same_dir(&info.path, &dir));
    assert_eq!(info.branch.as_deref(), Some("driver/s1"));
    assert_eq!(info.session_id.as_deref(), Some("s1"));
    assert_eq!(info.head.as_ref().unwrap().as_str(), t.rev("main"));
    assert!(!info.is_main);
    assert!(dir.join("README.md").exists() && dir.join("second.txt").exists());

    // At an older base commit, given as an oid.
    let dir2 = t.wt_dir("s2");
    let info2 = t.repo.create_worktree("s2", &first, &dir2).unwrap();
    assert_eq!(info2.head.as_ref().unwrap().as_str(), first);
    assert!(!dir2.join("second.txt").exists());

    let wts = t.repo.list_worktrees().unwrap();
    assert_eq!(wts.len(), 3);
    assert!(wts[0].is_main && same_dir(&wts[0].path, &t.root));
    assert_eq!(wts[0].branch.as_deref(), Some("main"));
    let sids: Vec<_> = wts.iter().filter_map(|w| w.session_id.clone()).collect();
    assert_eq!(sids, vec!["s1".to_string(), "s2".to_string()]);

    let branches = t.repo.list_session_branches().unwrap();
    let names: Vec<_> = branches
        .iter()
        .map(|b| (b.name.as_str(), b.session_id.as_deref()))
        .collect();
    assert_eq!(
        names,
        vec![("driver/s1", Some("s1")), ("driver/s2", Some("s2"))]
    );
    assert_eq!(branches[1].tip.as_str(), first);
    assert_eq!(branches[0].refname, "refs/heads/driver/s1");

    assert!(t.repo.session_worktree("s1").unwrap().is_some());
    assert!(t.repo.session_worktree("zzz").unwrap().is_none());
    // The user's checkout is untouched.
    assert_eq!(t.repo.current_branch().unwrap().as_deref(), Some("main"));
    assert!(t.status_lines(&t.root).is_empty());
}

#[test]
fn create_rejects_bad_input() {
    let t = TestRepo::new();
    assert!(matches!(
        t.repo.create_worktree("bad id", "main", &t.wt_dir("x")),
        Err(Error::InvalidSessionId(_))
    ));
    assert!(matches!(
        t.repo
            .create_worktree("s1", "main", std::path::Path::new("relative/dir")),
        Err(Error::InvalidWorktreePath { .. })
    ));
    assert!(matches!(
        t.repo.create_worktree("s1", "main", &t.root.join("inside")),
        Err(Error::InvalidWorktreePath { .. })
    ));
    assert!(matches!(
        t.repo.create_worktree("s1", "main", t.base.path()),
        Err(Error::InvalidWorktreePath { .. })
    ));
    let full = t.wt_dir("full");
    write_in(&full, "x.txt", "x");
    assert!(matches!(
        t.repo.create_worktree("s1", "main", &full),
        Err(Error::InvalidWorktreePath { .. })
    ));
    // An existing empty directory is fine.
    let empty = t.wt_dir("empty");
    std::fs::create_dir_all(&empty).unwrap();
    t.repo.create_worktree("s1", "main", &empty).unwrap();
    assert!(matches!(
        t.repo.create_worktree("s1", "main", &t.wt_dir("again")),
        Err(Error::BranchExists(b)) if b == "driver/s1"
    ));
    // Nothing half-created by the failures.
    assert_eq!(t.repo.list_session_branches().unwrap().len(), 1);
    assert_eq!(t.repo.list_worktrees().unwrap().len(), 2);
}

#[test]
fn capture_commits_everything_but_ignored_files() {
    let t = TestRepo::new();
    t.write(".gitignore", "target/\n");
    t.write("keep.txt", "keep\n");
    t.write("gone.txt", "gone\n");
    t.commit_all("base");
    let dir = t.session("s1");
    let base = t.rev("main");

    assert_eq!(
        t.repo
            .capture_worktree("s1", "nothing", &Identity::driver())
            .unwrap(),
        None
    );

    write_in(&dir, "keep.txt", "changed\n");
    std::fs::remove_file(dir.join("gone.txt")).unwrap();
    write_in(&dir, "new dir/new ü.txt", "new\n");
    write_in(&dir, "target/build.bin", "ignored");
    t.git_in(&dir, &["add", "keep.txt"]); // partially staged state is fine
    let c = t
        .repo
        .capture_worktree(
            "s1",
            "Uncommitted agent changes",
            &Identity::new("Agent", "agent@x"),
        )
        .unwrap()
        .expect("a commit");
    assert_eq!(t.rev("driver/s1"), c.as_str());
    assert_eq!(t.rev("driver/s1^"), base);
    assert_eq!(
        t.show("driver/s1", "%an <%ae>|%cn|%s"),
        "Agent <agent@x>|Agent|Uncommitted agent changes"
    );
    let files = t.git(&["ls-tree", "-r", "--name-only", "driver/s1"]);
    assert!(files.contains("new dir/new ü.txt"));
    assert!(!files.contains("gone.txt"));
    assert!(!files.contains("target/"));
    // The worktree is clean afterwards (ignored file still on disk, still ignored).
    assert!(
        t.status_lines(&dir).is_empty(),
        "{:?}",
        t.status_lines(&dir)
    );
    assert!(dir.join("target").join("build.bin").exists());
    // Idempotent.
    assert_eq!(
        t.repo
            .capture_worktree("s1", "again", &Identity::driver())
            .unwrap(),
        None
    );
}

#[test]
fn capture_refuses_during_operation_and_without_worktree() {
    let t = TestRepo::new();
    assert!(matches!(
        t.repo.capture_worktree("nosuch", "m", &Identity::driver()),
        Err(Error::NotFound(_))
    ));
    let dir = t.session("s1");
    // A conflicted merge inside the worktree.
    t.write("README.md", "main side\n");
    t.commit_all("main change");
    write_in(&dir, "README.md", "session side\n");
    t.commit_all_in(&dir, "session change");
    let (code, _, _) = t.git_try(&dir, &["merge", "--no-edit", "main"]);
    assert_ne!(code, 0);
    assert!(matches!(
        t.repo.capture_worktree("s1", "m", &Identity::driver()),
        Err(Error::OperationInProgress { operation, .. }) if operation == "merge"
    ));
}

#[test]
fn remove_session_protects_unmerged_and_uncommitted_work() {
    let t = TestRepo::new();
    // A session without own commits is removable without force.
    let d0 = t.session("s0");
    let r = t.repo.remove_session("s0", "main", false).unwrap();
    assert_eq!(r.branch.as_deref(), Some("driver/s0"));
    assert!(!d0.exists());
    assert!(!t.ref_exists("refs/heads/driver/s0"));

    // Unmerged commits.
    let d1 = t.session("s1");
    t.agent_commit(&d1, &[("a.txt", "a\n")], "agent");
    match t.repo.remove_session("s1", "main", false) {
        Err(Error::UnmergedWork { details, .. }) => {
            assert!(
                details.iter().any(|d| d.contains("not merged")),
                "{details:?}"
            )
        }
        other => panic!("expected UnmergedWork, got {other:?}"),
    }
    assert!(d1.exists() && t.ref_exists("refs/heads/driver/s1"));

    // Uncommitted changes (branch itself has nothing new).
    let d2 = t.session("s2");
    write_in(&d2, "wip.txt", "wip\n");
    match t.repo.remove_session("s2", "main", false) {
        Err(Error::UnmergedWork { details, .. }) => {
            assert!(details.iter().any(|d| d.contains("wip.txt")), "{details:?}")
        }
        other => panic!("expected UnmergedWork, got {other:?}"),
    }
    assert!(d2.join("wip.txt").exists());

    // Locked worktree.
    let d3 = t.session("s3");
    t.git(&["worktree", "lock", d3.to_str().unwrap()]);
    assert!(matches!(
        t.repo.remove_session("s3", "main", false),
        Err(Error::UnmergedWork { .. })
    ));

    // Force deletes everything.
    for (sid, dir) in [("s1", &d1), ("s2", &d2), ("s3", &d3)] {
        let r = t.repo.remove_session(sid, "main", true).unwrap();
        assert!(r.worktree.is_some() && r.branch.is_some() && r.branch_tip.is_some());
        assert!(!dir.exists(), "{}", dir.display());
    }
    assert!(t.repo.list_session_branches().unwrap().is_empty());
    assert_eq!(t.repo.list_worktrees().unwrap().len(), 1);
    assert!(matches!(
        t.repo.remove_session("s1", "main", true),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn remove_after_squash_merge_needs_no_force() {
    let t = TestRepo::new();
    t.set_user("U", "u@example.com");
    let d = t.session("s1");
    t.agent_commit(&d, &[("a.txt", "a\n")], "one");
    t.agent_commit(&d, &[("b.txt", "b\n")], "two");
    t.repo
        .merge("driver/s1", "main", &MergeOptions::squash("squashed"))
        .unwrap();
    assert!(t.repo.is_integrated("driver/s1", "main").unwrap());
    t.repo.remove_session("s1", "main", false).unwrap();
}

#[test]
fn branch_without_worktree_and_worktree_dir_deleted() {
    let t = TestRepo::new();
    let d = t.session("s1");
    t.agent_commit(&d, &[("a.txt", "a\n")], "agent");
    // The directory disappears (crash, user deleted it).
    std::fs::remove_dir_all(&d).unwrap();
    let w = t.repo.session_worktree("s1").unwrap().unwrap();
    assert!(w.prunable);
    // Capturing needs the directory.
    assert!(matches!(
        t.repo.capture_worktree("s1", "m", &Identity::driver()),
        Err(Error::NotFound(_))
    ));
    // Reattach somewhere else: the stale registration is cleared.
    let d2 = t.wt_dir("s1-again");
    let info = t.repo.attach_worktree("s1", &d2).unwrap();
    assert!(same_dir(&info.path, &d2));
    assert_eq!(std::fs::read_to_string(d2.join("a.txt")).unwrap(), "a\n");
    // Attaching while it is checked out elsewhere is refused.
    assert!(matches!(
        t.repo.attach_worktree("s1", &t.wt_dir("third")),
        Err(Error::InvalidWorktreePath { .. })
    ));
    assert!(matches!(
        t.repo.attach_worktree("nobranch", &t.wt_dir("fourth")),
        Err(Error::NotFound(_))
    ));
}

/// Paths beyond Windows' 260-character MAX_PATH limit.
#[test]
fn long_paths_capture_diff_and_merge() {
    let t = TestRepo::new();
    t.set_user("U", "u@example.com");
    let d = t.session("long");
    let mut rel = String::from("deep");
    while rel.len() < 300 {
        rel.push_str("/directory_component_0123456789");
    }
    rel.push_str("/file name.txt");
    write_in(&d, &rel, "deep content\n");
    let full_len = d.join(&rel).to_string_lossy().len();
    assert!(full_len > 260, "{full_len}");
    let cs = t
        .repo
        .session_changeset("long", "main", &DiffOptions::default())
        .unwrap();
    assert_eq!(cs.diff.files.len(), 1);
    assert_eq!(cs.diff.files[0].path, rel);
    t.repo
        .merge("driver/long", "main", &MergeOptions::squash("deep"))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(t.root.join(&rel)).unwrap(),
        "deep content\n"
    );
    t.repo.remove_session("long", "main", false).unwrap();
    assert!(!d.exists());
}
