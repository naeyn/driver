//! Mergeability and merging into the target branch without destroying user work.

mod common;

use common::*;
use driver_git::*;

/// A repository with a configured user and a few tracked files on `main`.
fn setup() -> TestRepo {
    let t = TestRepo::new();
    t.set_user("Repo User", "user@example.com");
    t.write(".gitignore", "*.log\nbuild/\n");
    t.write("shared.txt", "one\ntwo\nthree\n");
    t.write("a.txt", "a\n");
    t.write("b.txt", "b\n");
    t.write("src/lib.rs", "fn main() {}\n");
    t.commit_all("base");
    t
}

fn sq(msg: &str) -> MergeOptions {
    MergeOptions::squash(msg)
}

fn count(t: &TestRepo, rev: &str) -> u32 {
    t.git(&["rev-list", "--count", rev]).parse().unwrap()
}

#[test]
fn squash_into_clean_checked_out_target() {
    let t = setup();
    let d = t.session("s");
    t.agent_commit(&d, &[("feature.txt", "feature\n")], "agent 1");
    t.agent_commit(&d, &[("shared.txt", "one\nTWO\nthree\n")], "agent 2");
    let old = t.rev("main");
    let before = count(&t, "main");

    let check = t.repo.check_mergeable("driver/s", "main").unwrap();
    assert!(check.outcome.is_clean(), "{check:?}");
    assert_eq!((check.ahead, check.behind), (2, 0));
    assert_eq!(check.merge_base.as_ref().unwrap().as_str(), old);

    let out = t
        .repo
        .merge("driver/s", "main", &sq("Add feature\n\nDetails here."))
        .unwrap();
    assert_eq!(out.style, MergeStyle::Squash);
    assert_eq!(out.target, "main");
    assert_eq!(out.old_tip.as_str(), old);
    assert_eq!(out.new_tip.as_str(), t.rev("main"));
    assert_eq!(out.created, vec![out.new_tip.clone()]);
    assert!(same_dir(out.updated_checkout.as_ref().unwrap(), &t.root));
    assert_eq!(count(&t, "main"), before + 1);
    assert_eq!(t.rev("main^"), old);
    assert_eq!(
        t.show("main", "%an <%ae>|%cn <%ce>|%s|%b"),
        "Repo User <user@example.com>|Repo User <user@example.com>|Add feature|Details here."
    );
    // The checkout moved along and is clean.
    assert_eq!(t.read_str("feature.txt"), "feature\n");
    assert_eq!(t.read_str("shared.txt"), "one\nTWO\nthree\n");
    assert!(
        t.status_lines(&t.root).is_empty(),
        "{:?}",
        t.status_lines(&t.root)
    );
    // The branch now counts as integrated.
    assert!(t.repo.is_integrated("driver/s", "main").unwrap());
    assert_eq!(
        t.repo.check_mergeable("driver/s", "main").unwrap().outcome,
        MergeCheckOutcome::AlreadyMerged
    );
    assert!(matches!(
        t.repo.merge("driver/s", "main", &sq("again")),
        Err(Error::NothingToMerge { .. })
    ));
    let ab = t.repo.ahead_behind("driver/s", "main").unwrap();
    assert_eq!((ab.ahead, ab.behind), (2, 1));
}

#[test]
fn default_message_and_explicit_identities() {
    let t = setup();
    let d = t.session("s");
    t.agent_commit(&d, &[("x.txt", "x\n")], "agent");
    let mut o = sq("  ");
    o.author = Some(Identity::new("Author A", "a@example.com"));
    o.committer = Some(Identity::new("Committer C", "c@example.com"));
    t.repo.merge("driver/s", "main", &o).unwrap();
    assert_eq!(
        t.show("main", "%an <%ae>|%cn <%ce>|%s"),
        "Author A <a@example.com>|Committer C <c@example.com>|Merge driver/s into main"
    );
}

#[test]
fn merge_commit_style_after_target_moved() {
    let t = setup();
    let d = t.session("s");
    let tip = t.agent_commit(&d, &[("feature.txt", "feature\n")], "agent");
    t.write("main.txt", "main moved\n");
    let moved = t.commit_all("main moves");
    let out = t
        .repo
        .merge(
            "driver/s",
            "main",
            &MergeOptions::with_style(MergeStyle::MergeCommit, "Merge session s"),
        )
        .unwrap();
    assert_eq!(out.created.len(), 1);
    let parents = t.show("main", "%P");
    assert_eq!(parents, format!("{moved} {tip}"));
    assert_eq!(t.show("main", "%s"), "Merge session s");
    assert!(t.path("feature.txt").exists() && t.path("main.txt").exists());
    assert!(t.status_lines(&t.root).is_empty());
    assert!(t.repo.is_integrated("driver/s", "main").unwrap());
    assert_eq!(t.repo.ahead_behind("driver/s", "main").unwrap().ahead, 0);
}

#[test]
fn rebase_style_keeps_authors_and_messages() {
    let t = setup();
    let d = t.session("s");
    let c1 = t.agent_commit(&d, &[("one.txt", "1\n")], "first agent commit\n\nwith body");
    t.repo
        .capture_worktree("s", "unused", &Identity::driver())
        .unwrap();
    write_in(&d, "two.txt", "2\n");
    t.repo
        .capture_worktree(
            "s",
            "captured",
            &Identity::new("Agent Bot", "bot@example.com"),
        )
        .unwrap()
        .unwrap();
    // An agent commit that main also has (cherry-picked): it becomes empty and is dropped.
    t.agent_commit(&d, &[("dup.txt", "same\n")], "duplicate");
    t.write("dup.txt", "same\n");
    t.write("main.txt", "m\n");
    let moved = t.commit_all("main moves");

    let out = t
        .repo
        .merge(
            "driver/s",
            "main",
            &MergeOptions::with_style(MergeStyle::Rebase, "ignored"),
        )
        .unwrap();
    assert_eq!(out.created.len(), 2, "{out:?}");
    assert_eq!(out.new_tip, out.created[1]);
    assert_eq!(t.rev("main~2"), moved);
    let log = t.git(&["log", "--format=%an|%ae|%cn|%s|%b", "-2", "main"]);
    let lines: Vec<&str> = log.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
        lines,
        vec![
            "Agent Bot|bot@example.com|Repo User|captured|",
            "Test Setup|setup@example.com|Repo User|first agent commit|with body",
        ]
    );
    // Author dates are kept.
    assert_eq!(t.show("main~1", "%at"), t.show(&c1, "%at"));
    assert!(t.path("one.txt").exists() && t.path("two.txt").exists());
    assert!(t.status_lines(&t.root).is_empty());
    assert!(t.repo.is_integrated("driver/s", "main").unwrap());
}

#[test]
fn rebase_fast_forwards_and_refuses_merge_commits() {
    let t = setup();
    let d = t.session("s");
    let tip = t.agent_commit(&d, &[("x.txt", "x\n")], "agent");
    let out = t
        .repo
        .merge(
            "driver/s",
            "main",
            &MergeOptions::with_style(MergeStyle::Rebase, ""),
        )
        .unwrap();
    assert!(out.created.is_empty());
    assert_eq!(out.new_tip.as_str(), tip);
    assert_eq!(t.rev("main"), tip);

    let d2 = t.session("m");
    t.git_in(&d2, &["checkout", "-q", "-b", "side"]);
    t.agent_commit(&d2, &[("side.txt", "s\n")], "side");
    t.git_in(&d2, &["checkout", "-q", "driver/m"]);
    t.agent_commit(&d2, &[("own.txt", "o\n")], "own");
    t.git_in(&d2, &["merge", "-q", "--no-ff", "--no-edit", "side"]);
    t.write("main.txt", "m\n");
    t.commit_all("main moves");
    let before = t.rev("main");
    assert!(matches!(
        t.repo.merge(
            "driver/m",
            "main",
            &MergeOptions::with_style(MergeStyle::Rebase, "")
        ),
        Err(Error::MergeCommitsInHistory { .. })
    ));
    assert_eq!(t.rev("main"), before);
    // Squash handles such a history fine.
    t.repo.merge("driver/m", "main", &sq("squash it")).unwrap();
    assert!(t.path("side.txt").exists() && t.path("own.txt").exists());
}

#[test]
fn fast_forward_only() {
    let t = setup();
    let d = t.session("s");
    let tip = t.agent_commit(&d, &[("x.txt", "x\n")], "agent");
    let ff = MergeOptions::with_style(MergeStyle::FastForwardOnly, "");
    t.write("main.txt", "m\n");
    let moved = t.commit_all("main moves");
    assert!(matches!(
        t.repo.merge("driver/s", "main", &ff),
        Err(Error::NotFastForward { .. })
    ));
    assert_eq!(t.rev("main"), moved);
    t.git(&["reset", "-q", "--hard", "HEAD~1"]);
    let out = t.repo.merge("driver/s", "main", &ff).unwrap();
    assert_eq!(out.new_tip.as_str(), tip);
    assert!(out.created.is_empty());
    assert_eq!(t.rev("HEAD"), tip);
    assert!(t.status_lines(&t.root).is_empty());
}

/// Staged, unstaged, untracked and ignored changes in files the merge does not touch are
/// carried along unchanged.
#[test]
fn dirty_checkout_in_unrelated_files() {
    let t = setup();
    let d = t.session("s");
    t.agent_commit(
        &d,
        &[
            ("feature.txt", "feature\n"),
            ("shared.txt", "one\nTWO\nthree\n"),
            ("src/new.rs", "// new\n"),
        ],
        "agent",
    );
    // The user's uncommitted work.
    t.write("a.txt", "a staged\n");
    t.git(&["add", "a.txt"]);
    t.write("a.txt", "a staged then edited\n");
    t.write("b.txt", "b unstaged\n");
    t.write("src/lib.rs", "fn main() { edited(); }\n"); // same directory as an added file
    t.write("untracked.txt", "u\n");
    t.write("staged-new.txt", "n\n");
    t.git(&["add", "staged-new.txt"]);
    t.write("debug.log", "ignored\n");
    t.write("build/out.bin", "ignored\n");
    let status_before = t.status_lines(&t.root);
    let staged_a = t.git(&["show", ":a.txt"]);

    let out = t.repo.merge("driver/s", "main", &sq("feature")).unwrap();
    assert!(out.updated_checkout.is_some());
    assert_eq!(t.rev("HEAD"), out.new_tip.as_str());
    assert_eq!(t.read_str("feature.txt"), "feature\n");
    assert_eq!(t.read_str("shared.txt"), "one\nTWO\nthree\n");
    assert_eq!(t.read_str("src/new.rs"), "// new\n");
    // User work intact, staged state included.
    assert_eq!(t.status_lines(&t.root), status_before);
    assert_eq!(t.read_str("a.txt"), "a staged then edited\n");
    assert_eq!(t.git(&["show", ":a.txt"]), staged_a);
    assert_eq!(t.read_str("b.txt"), "b unstaged\n");
    assert_eq!(t.read_str("src/lib.rs"), "fn main() { edited(); }\n");
    assert_eq!(t.read_str("untracked.txt"), "u\n");
    assert_eq!(t.read_str("debug.log"), "ignored\n");
    assert_eq!(t.read_str("build/out.bin"), "ignored\n");
    assert_eq!(
        t.git(&["diff", "--cached", "--name-only"]),
        "a.txt\nstaged-new.txt"
    );
}

/// Any uncommitted change touching a path the merge rewrites refuses the merge, and
/// nothing changes: not the ref, not the files, not the index.
#[test]
fn dirty_checkout_overlapping_is_refused() {
    struct Case {
        name: &'static str,
        agent: &'static [(&'static str, &'static str)],
        delete_in_session: &'static [&'static str],
        user: fn(&TestRepo),
        expect: &'static [&'static str],
    }
    let cases = [
        Case {
            name: "unstaged edit of a modified file",
            agent: &[("shared.txt", "one\nTWO\nthree\n"), ("other.txt", "o\n")],
            delete_in_session: &[],
            user: |t| t.write("shared.txt", "one\ntwo\nthree\nuser line\n"),
            expect: &["shared.txt"],
        },
        Case {
            name: "staged edit, identical on disk to HEAD",
            agent: &[("shared.txt", "one\nTWO\nthree\n")],
            delete_in_session: &[],
            user: |t| {
                t.write("shared.txt", "staged\n");
                t.git(&["add", "shared.txt"]);
                t.write("shared.txt", "one\ntwo\nthree\n");
            },
            expect: &["shared.txt"],
        },
        Case {
            name: "untracked file where the merge adds one",
            agent: &[("feature.txt", "agent version\n")],
            delete_in_session: &[],
            user: |t| t.write("feature.txt", "user's own untracked file\n"),
            expect: &["feature.txt"],
        },
        Case {
            name: "ignored file where the merge adds one",
            agent: &[("notes.log", "agent log\n")],
            delete_in_session: &[],
            user: |t| t.write("notes.log", "user's ignored file\n"),
            expect: &["notes.log"],
        },
        Case {
            name: "edit of a file the session deletes",
            agent: &[],
            delete_in_session: &["b.txt"],
            user: |t| t.write("b.txt", "user edit\n"),
            expect: &["b.txt"],
        },
        Case {
            name: "untracked file inside a path the merge turns into a file",
            agent: &[("newdir", "now a file\n")],
            delete_in_session: &[],
            user: |t| t.write("newdir/user.txt", "user\n"),
            expect: &["newdir", "newdir/user.txt"],
        },
        Case {
            name: "deleted file the merge modifies",
            agent: &[("a.txt", "agent a\n")],
            delete_in_session: &[],
            user: |t| std::fs::remove_file(t.path("a.txt")).unwrap(),
            expect: &["a.txt"],
        },
    ];
    for c in cases {
        let t = setup();
        let d = t.session("s");
        for p in c.delete_in_session {
            std::fs::remove_file(d.join(p)).unwrap();
        }
        // Force-add so that the agent can also commit a file the repository ignores.
        for (p, content) in c.agent {
            write_in(&d, p, content);
            t.git_in(&d, &["add", "-f", "--", p]);
        }
        t.commit_all_in(&d, "agent");
        (c.user)(&t);
        let old = t.rev("main");
        let status = t.status_lines(&t.root);
        let index = t.git(&["ls-files", "-s"]);
        let files: Vec<(String, Option<Vec<u8>>)> = [
            "shared.txt",
            "a.txt",
            "b.txt",
            "feature.txt",
            "notes.log",
            "newdir/user.txt",
        ]
        .iter()
        .map(|p| (p.to_string(), std::fs::read(t.path(p)).ok()))
        .collect();

        let err = t.repo.merge("driver/s", "main", &sq("m")).unwrap_err();
        match &err {
            Error::DirtyOverlap { paths, worktree } => {
                assert_eq!(
                    paths,
                    &c.expect.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                    "{}",
                    c.name
                );
                assert!(same_dir(worktree, &t.root));
            }
            other => panic!("{}: expected DirtyOverlap, got {other:?}", c.name),
        }
        assert_eq!(err.kind(), ErrorKind::DirtyOverlap);
        assert_eq!(t.rev("main"), old, "{}", c.name);
        assert_eq!(t.status_lines(&t.root), status, "{}", c.name);
        assert_eq!(t.git(&["ls-files", "-s"]), index, "{}", c.name);
        for (p, content) in files {
            assert_eq!(std::fs::read(t.path(&p)).ok(), content, "{}: {p}", c.name);
        }
        // The check alone still says the branch merges cleanly (it ignores the checkout).
        assert!(t
            .repo
            .check_mergeable("driver/s", "main")
            .unwrap()
            .outcome
            .is_clean());
    }
}

#[test]
fn target_not_checked_out_updates_only_the_ref() {
    let t = setup();
    t.git(&["branch", "release"]);
    let d = t.session("s");
    t.agent_commit(&d, &[("shared.txt", "one\nTWO\nthree\n")], "agent");
    // The user's checkout is on main and dirty in the very file: irrelevant for release.
    t.write("shared.txt", "user edit\n");
    t.write("untracked.txt", "u\n");
    let status = t.status_lines(&t.root);
    let main = t.rev("main");
    let out = t
        .repo
        .merge("driver/s", "release", &sq("to release"))
        .unwrap();
    assert_eq!(out.updated_checkout, None);
    assert_eq!(out.target, "release");
    assert_eq!(t.rev("release"), out.new_tip.as_str());
    assert_eq!(t.git(&["show", "release:shared.txt"]), "one\nTWO\nthree");
    assert_eq!(t.rev("main"), main);
    assert_eq!(t.status_lines(&t.root), status);
    assert_eq!(t.read_str("shared.txt"), "user edit\n");

    // Also when the user's checkout is detached at the target's tip.
    t.git(&["checkout", "-q", "-f", "--detach", "main"]);
    let d2 = t.session("s2");
    t.agent_commit(&d2, &[("x.txt", "x\n")], "agent");
    let out = t.repo.merge("driver/s2", "main", &sq("detached")).unwrap();
    assert_eq!(out.updated_checkout, None);
    assert_eq!(t.rev("HEAD"), main);
    assert!(!t.path("x.txt").exists());
}

#[test]
fn target_checked_out_in_another_worktree() {
    let t = setup();
    let release_dir = t.wt_dir("release-checkout");
    t.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "release",
        release_dir.to_str().unwrap(),
        "main",
    ]);
    let d = t.session("s");
    t.agent_commit(&d, &[("feature.txt", "f\n")], "agent");
    write_in(&release_dir, "local.txt", "user's\n");
    let out = t
        .repo
        .merge("driver/s", "release", &sq("to release"))
        .unwrap();
    assert!(same_dir(
        out.updated_checkout.as_ref().unwrap(),
        &release_dir
    ));
    assert_eq!(
        std::fs::read_to_string(release_dir.join("feature.txt")).unwrap(),
        "f\n"
    );
    assert_eq!(
        std::fs::read_to_string(release_dir.join("local.txt")).unwrap(),
        "user's\n"
    );
    assert_eq!(
        t.status_lines(&release_dir),
        vec!["?? local.txt".to_string()]
    );
    assert!(!t.path("feature.txt").exists());
}

#[test]
fn conflicts_change_nothing() {
    let t = setup();
    let d = t.session("s");
    t.agent_commit(
        &d,
        &[("shared.txt", "one\nagent\nthree\n"), ("ok.txt", "ok\n")],
        "agent",
    );
    t.write("shared.txt", "one\nuser\nthree\n");
    let moved = t.commit_all("user commits a conflicting change");
    let check = t.repo.check_mergeable("driver/s", "main").unwrap();
    assert_eq!(
        check.outcome,
        MergeCheckOutcome::Conflicts {
            paths: vec!["shared.txt".into()]
        }
    );
    assert_eq!((check.ahead, check.behind), (1, 1));
    for style in [
        MergeStyle::Squash,
        MergeStyle::MergeCommit,
        MergeStyle::Rebase,
    ] {
        match t
            .repo
            .merge("driver/s", "main", &MergeOptions::with_style(style, "m"))
        {
            Err(Error::Conflicts {
                paths,
                branch,
                target,
            }) => {
                assert_eq!(paths, vec!["shared.txt".to_string()]);
                assert_eq!((branch.as_str(), target.as_str()), ("driver/s", "main"));
            }
            other => panic!("{style:?}: {other:?}"),
        }
        assert_eq!(t.rev("main"), moved);
        assert!(t.status_lines(&t.root).is_empty());
        assert!(!t.path("ok.txt").exists());
    }
    assert!(!t.repo.is_integrated("driver/s", "main").unwrap());
}

#[test]
fn refusals_before_anything_happens() {
    let t = setup();
    let d = t.session("s");
    // No commits on the session yet.
    assert!(matches!(
        t.repo.merge("driver/s", "main", &sq("m")),
        Err(Error::NothingToMerge { .. })
    ));
    // Uncommitted work in the source worktree.
    write_in(&d, "wip.txt", "wip\n");
    match t.repo.merge("driver/s", "main", &sq("m")) {
        Err(Error::WorktreeDirty { paths, .. }) => assert_eq!(paths, vec!["wip.txt".to_string()]),
        other => panic!("{other:?}"),
    }
    t.repo
        .capture_worktree("s", "capture", &Identity::driver())
        .unwrap();
    // Same branch, unknown branches.
    assert!(matches!(
        t.repo.merge("main", "main", &sq("m")),
        Err(Error::NothingToMerge { .. })
    ));
    assert!(matches!(
        t.repo.merge("driver/s", "nope", &sq("m")),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        t.repo.merge("driver/s", "-x", &sq("m")),
        Err(Error::InvalidRevision(_))
    ));
    // Changes the target already has (a squash would be empty).
    t.write("wip.txt", "wip\n");
    t.commit_all("same change on main");
    assert!(t.repo.is_integrated("driver/s", "main").unwrap());
    assert!(matches!(
        t.repo.merge("driver/s", "main", &sq("m")),
        Err(Error::NothingToMerge { .. })
    ));
    t.repo.remove_session("s", "main", false).unwrap();
}

#[test]
fn operation_in_progress_in_target_checkout() {
    let t = setup();
    t.git(&["checkout", "-q", "-b", "topic"]);
    t.write("shared.txt", "topic\n");
    t.commit_all("topic");
    t.git(&["checkout", "-q", "main"]);
    t.write("shared.txt", "main\n");
    t.commit_all("main");
    let d = t.session("s");
    t.agent_commit(&d, &[("feature.txt", "f\n")], "agent");
    let (code, _, _) = t.git_try(&t.root, &["merge", "--no-edit", "topic"]);
    assert_ne!(code, 0, "expected a conflicted merge");
    let main = t.rev("main");
    match t.repo.merge("driver/s", "main", &sq("m")) {
        Err(Error::OperationInProgress { operation, .. }) => assert_eq!(operation, "merge"),
        other => panic!("{other:?}"),
    }
    assert_eq!(t.rev("main"), main);
    assert!(!t.path("feature.txt").exists());
    t.git(&["merge", "--abort"]);
    t.repo.merge("driver/s", "main", &sq("m")).unwrap();
}

/// Sessions A, B and C start from the same commit. A is merged; B touched the same lines
/// and now conflicts ("needs update"); C is independent and still merges.
#[test]
fn parallel_sessions() {
    let t = setup();
    let da = t.session("a");
    let db = t.session("b");
    let dc = t.session("c");
    t.agent_commit(&da, &[("shared.txt", "one\nA\nthree\n")], "A");
    t.agent_commit(&db, &[("shared.txt", "one\nB\nthree\n")], "B");
    t.agent_commit(&dc, &[("c.txt", "c\n")], "C");
    for s in ["driver/a", "driver/b", "driver/c"] {
        assert!(
            t.repo
                .check_mergeable(s, "main")
                .unwrap()
                .outcome
                .is_clean(),
            "{s}"
        );
    }
    // The user keeps working in the checkout meanwhile.
    t.write("a.txt", "user wip\n");

    t.repo.merge("driver/a", "main", &sq("A")).unwrap();
    let check_b = t.repo.check_mergeable("driver/b", "main").unwrap();
    assert_eq!(
        check_b.outcome,
        MergeCheckOutcome::Conflicts {
            paths: vec!["shared.txt".into()]
        }
    );
    assert_eq!((check_b.ahead, check_b.behind), (1, 1));
    assert!(matches!(
        t.repo.merge("driver/b", "main", &sq("B")),
        Err(Error::Conflicts { .. })
    ));
    assert!(t
        .repo
        .check_mergeable("driver/c", "main")
        .unwrap()
        .outcome
        .is_clean());
    t.repo.merge("driver/c", "main", &sq("C")).unwrap();
    let ab = t.repo.ahead_behind("driver/b", "main").unwrap();
    assert_eq!((ab.ahead, ab.behind), (1, 2));
    assert_eq!(t.read_str("shared.txt"), "one\nA\nthree\n");
    assert_eq!(t.read_str("c.txt"), "c\n");
    assert_eq!(t.read_str("a.txt"), "user wip\n");

    // B updates itself in its worktree (merging main), resolves, then merges.
    let (code, _, _) = t.git_try(&db, &["merge", "--no-edit", "main"]);
    assert_ne!(code, 0);
    write_in(&db, "shared.txt", "one\nA and B\nthree\n");
    // Mid-merge: capturing and merging B are refused.
    assert!(matches!(
        t.repo.capture_worktree("b", "m", &Identity::driver()),
        Err(Error::OperationInProgress { .. })
    ));
    t.git_in(&db, &["add", "shared.txt"]);
    t.git_in(&db, &["commit", "-q", "--no-edit", "--no-verify"]);
    assert!(t
        .repo
        .check_mergeable("driver/b", "main")
        .unwrap()
        .outcome
        .is_clean());
    t.repo.merge("driver/b", "main", &sq("B")).unwrap();
    assert_eq!(t.read_str("shared.txt"), "one\nA and B\nthree\n");
    for s in ["a", "b", "c"] {
        t.repo.remove_session(s, "main", false).unwrap();
    }
    assert_eq!(t.status_lines(&t.root), vec![" M a.txt".to_string()]);
}

#[test]
fn identity_falls_back_without_config() {
    let t = TestRepo::new();
    let d = t.session("s");
    t.agent_commit(&d, &[("x.txt", "x\n")], "agent");
    t.repo.merge("driver/s", "main", &sq("m")).unwrap();
    let who = t.repo.user_identity();
    assert_eq!(
        t.show("main", "%an <%ae>"),
        format!("{} <{}>", who.name, who.email)
    );
}

/// Paths longer than Windows' legacy 260-character limit work end to end: capture,
/// diff, merge into the checked-out target, snapshot and restore.
#[test]
fn long_paths_round_trip() {
    let t = setup();
    let d = t.session("long");
    let seg = "a-rather-long-directory-name-0123456789";
    let rel = format!("{}/file with spaces ü.txt", [seg; 8].join("/"));
    assert!(d.join(&rel).as_os_str().len() > 300);
    write_in(&d, &rel, "deep\r\n");
    let cs = t
        .repo
        .session_changeset("long", "main", &DiffOptions::default())
        .unwrap();
    let f = cs
        .diff
        .file(&rel)
        .unwrap_or_else(|| panic!("{:?}", cs.diff));
    assert_eq!(f.status, FileStatus::Added);
    assert!(f.hunks[0].lines[0].crlf);
    t.repo.merge("driver/long", "main", &sq("long")).unwrap();
    assert_eq!(t.read_str(&rel), "deep\r\n");
    assert!(t.status_lines(&t.root).is_empty());

    let snap = t.repo.snapshot("pair").unwrap();
    t.write(&rel, "changed\n");
    let out = t
        .repo
        .restore_snapshot(&snap.id, Some(std::slice::from_ref(&rel)))
        .unwrap();
    assert_eq!(out.written, vec![rel.clone()]);
    assert_eq!(t.read_str(&rel), "deep\r\n");
    // Removing the session (and its long-path worktree) works too.
    t.repo.remove_session("long", "main", false).unwrap();
    assert!(!d.exists());
}

/// A file the merge must rewrite is locked by another process (Windows): the merge
/// reports `CheckoutBlocked`, the target ref does not move, and the files git managed to
/// write before hitting the locked one (`a.txt`, the new `added/n.txt`; git checks out in
/// path order) are put back.
#[cfg(windows)]
#[test]
fn locked_file_blocks_checkout() {
    use std::os::windows::fs::OpenOptionsExt;
    let t = setup();
    let d = t.session("s");
    t.agent_commit(
        &d,
        &[
            ("a.txt", "agent a\n"),
            ("added/n.txt", "new\n"),
            ("shared.txt", "one\nTWO\nthree\n"),
        ],
        "agent",
    );
    std::fs::remove_file(d.join("b.txt")).unwrap();
    t.git_in(&d, &["commit", "-qam", "drop b"]);
    let a_before = t.read_str("a.txt");
    let b_before = t.read_str("b.txt");
    let main = t.rev("main");
    // Others may read the file (so `git status` works) but not delete or replace it.
    const FILE_SHARE_READ: u32 = 1;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(t.path("shared.txt"))
        .unwrap();
    let res = t.repo.merge("driver/s", "main", &sq("m"));
    drop(lock);
    match res {
        Err(Error::CheckoutBlocked { stderr, .. }) => {
            assert_eq!(t.rev("main"), main);
            eprintln!("blocked as expected: {stderr}");
            assert_eq!(t.read_str("shared.txt"), "one\ntwo\nthree\n");
            assert_eq!(t.read_str("a.txt"), a_before);
            assert_eq!(t.read_str("b.txt"), b_before);
            assert!(!t.path("added").exists());
            assert!(
                t.status_lines(&t.root).is_empty(),
                "{:?}",
                t.status_lines(&t.root)
            );
        }
        other => panic!("expected CheckoutBlocked, got {other:?}"),
    }
    // Once the lock is gone the merge goes through.
    t.repo.merge("driver/s", "main", &sq("m")).unwrap();
    assert_eq!(t.read_str("shared.txt"), "one\nTWO\nthree\n");
    assert_eq!(t.read_str("a.txt"), "agent a\n");
    assert!(!t.path("b.txt").exists());
    assert!(t.status_lines(&t.root).is_empty());
}

/// The user's uncommitted edits that block a merge are stashed, the merge goes
/// through, and the edits come back; on conflicts the stash is kept.
#[test]
fn stash_merge_restore_around_dirty_overlap() {
    let t = setup();
    let d = t.session("s");
    t.agent_commit(&d, &[("shared.txt", "one\ntwo\nTHREE\n")], "agent");
    t.write("shared.txt", "ONE\ntwo\nthree\n");
    t.write("notes.txt", "mine\n");
    let paths = match t.repo.merge("driver/s", "main", &sq("m")).unwrap_err() {
        Error::DirtyOverlap { paths, .. } => paths,
        other => panic!("expected DirtyOverlap, got {other:?}"),
    };
    assert_eq!(paths, vec!["shared.txt".to_string()]);
    let stash = t.repo.stash_paths(&t.root, &paths, "before merge").unwrap().expect("stashed");
    assert_eq!(t.read_str("shared.txt"), "one\ntwo\nthree\n");
    assert_eq!(t.read_str("notes.txt"), "mine\n", "other edits stay");
    t.repo.merge("driver/s", "main", &sq("m")).unwrap();
    assert_eq!(t.repo.stash_restore(&t.root, &stash).unwrap(), StashRestore::Restored);
    assert_eq!(t.read_str("shared.txt"), "ONE\ntwo\nTHREE\n");
    assert_eq!(t.git(&["stash", "list"]), "", "the stash is dropped");

    // Nothing to stash.
    assert_eq!(t.repo.stash_paths(&t.root, &["b.txt".to_string()], "x").unwrap(), None);

    // Same line on both sides: conflict markers, the stash stays.
    let d = t.session("s2");
    t.agent_commit(&d, &[("a.txt", "agent\n")], "agent");
    t.write("a.txt", "user\n");
    let stash = t.repo.stash_paths(&t.root, &["a.txt".to_string()], "before merge").unwrap().expect("stashed");
    t.repo.merge("driver/s2", "main", &sq("m2")).unwrap();
    assert_eq!(
        t.repo.stash_restore(&t.root, &stash).unwrap(),
        StashRestore::Conflicts { paths: vec!["a.txt".into()] }
    );
    assert!(t.read_str("a.txt").contains("<<<<<<<"));
    assert_ne!(t.git(&["stash", "list"]), "", "the stash is kept");

}
