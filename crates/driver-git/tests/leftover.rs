//! Crash-recovery scan and cleanup of everything the app left behind.

mod common;

use std::path::PathBuf;

use common::*;
use driver_git::*;

fn by_id<'a>(scan: &'a LeftoverScan, sid: &str) -> &'a SessionLeftover {
    scan.sessions
        .iter()
        .find(|s| s.session_id == sid)
        .unwrap_or_else(|| panic!("no session {sid} in {scan:#?}"))
}

#[test]
fn scan_reports_what_is_at_risk_and_cleanup_works() {
    let t = TestRepo::new();
    t.write("shared.txt", "base\n");
    t.commit_all("base");

    // dirty: uncommitted work in the worktree, no commits.
    let dirty = t.session("dirty");
    write_in(&dirty, "wip.txt", "wip\n");
    // unmerged: one commit not in main.
    let unmerged = t.session("unmerged");
    t.agent_commit(&unmerged, &[("u.txt", "u\n")], "u");
    // merged: squash-merged into main (its commits are not ancestors of main).
    let merged = t.session("merged");
    t.agent_commit(&merged, &[("m.txt", "m\n")], "m");
    t.repo
        .merge("driver/merged", "main", &MergeOptions::squash("m"))
        .unwrap();
    // kept: unmerged, but a discard ref keeps the tip.
    let kept = t.session("kept");
    let kept_tip = t.agent_commit(&kept, &[("k.txt", "k\n")], "k");
    t.git(&[
        "update-ref",
        "refs/driver/discarded/kept/1700000000",
        &kept_tip,
    ]);
    // gone: the worktree directory was deleted behind git's back.
    let gone = t.session("gone");
    std::fs::remove_dir_all(&gone).unwrap();
    // nowt: a branch with commits whose worktree was removed.
    let nowt = t.session("nowt");
    t.agent_commit(&nowt, &[("n.txt", "n\n")], "n");
    t.git(&["worktree", "remove", nowt.to_str().unwrap()]);
    // switched: the worktree was switched to another branch with its own commit.
    let switched = t.session("switched");
    t.git_in(&switched, &["checkout", "-q", "-b", "other"]);
    t.agent_commit(&switched, &[("o.txt", "o\n")], "o");
    // rebasing: the agent crashed in the middle of a conflicted rebase.
    let rebasing = t.session("rebasing");
    t.agent_commit(&rebasing, &[("shared.txt", "agent\n")], "agent");
    t.write("shared.txt", "user\n");
    t.commit_all("user");
    let (code, _, _) = t.git_try(&rebasing, &["rebase", "main"]);
    assert_ne!(code, 0, "the rebase should stop on a conflict");
    // A directory git does not know, a discarded changeset and a snapshot.
    let stray = t.wt_dir("stray");
    write_in(&stray, "leftover.txt", "?\n");
    let thrown = t.session("thrown");
    t.agent_commit(&thrown, &[("th.txt", "t\n")], "t");
    let dc = t.repo.discard("thrown").unwrap();
    let snap = t.repo.snapshot("pair").unwrap();

    let scan = t.repo.scan_leftovers("main", Some(&t.wt_root)).unwrap();
    let ids: Vec<&str> = scan
        .sessions
        .iter()
        .map(|s| s.session_id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["dirty", "gone", "kept", "merged", "nowt", "rebasing", "switched", "unmerged"]
    );

    let s = by_id(&scan, "dirty");
    assert!(s.has_uncommitted_changes && !s.has_unmerged_commits && !s.is_harmless());
    let w = s.worktree.as_ref().unwrap();
    assert!(w.exists_on_disk && same_dir(&w.path, &dirty));
    assert_eq!(
        w.uncommitted
            .iter()
            .map(|e| e.path.as_str())
            .collect::<Vec<_>>(),
        vec!["wip.txt"]
    );
    assert_eq!(s.branch.as_ref().unwrap().ahead, 0);

    let s = by_id(&scan, "unmerged");
    assert!(s.has_unmerged_commits && !s.has_uncommitted_changes);
    let b = s.branch.as_ref().unwrap();
    assert_eq!(
        (b.ahead, b.integrated, b.preserved_by_discard),
        (1, false, false)
    );
    assert!(
        s.reasons.iter().any(|r| r.contains("not merged into main")),
        "{:?}",
        s.reasons
    );

    let s = by_id(&scan, "merged");
    let b = s.branch.as_ref().unwrap();
    assert_eq!((b.ahead, b.integrated), (1, true));
    assert!(s.is_harmless(), "{s:?}");

    let s = by_id(&scan, "kept");
    let b = s.branch.as_ref().unwrap();
    assert_eq!((b.integrated, b.preserved_by_discard), (false, true));
    assert!(s.is_harmless(), "{s:?}");

    let s = by_id(&scan, "gone");
    let w = s.worktree.as_ref().unwrap();
    assert!(!w.exists_on_disk);
    assert!(s.is_harmless(), "{s:?}");

    let s = by_id(&scan, "nowt");
    assert!(s.worktree.is_none());
    assert!(s.has_unmerged_commits);

    let s = by_id(&scan, "switched");
    let w = s.worktree.as_ref().unwrap();
    assert_eq!(w.branch.as_deref(), Some("other"));
    assert!(s.has_uncommitted_changes, "{s:?}");
    assert!(
        s.reasons
            .iter()
            .any(|r| r.contains("instead of driver/switched")),
        "{:?}",
        s.reasons
    );
    assert_eq!(s.branch.as_ref().unwrap().ahead, 0);

    let s = by_id(&scan, "rebasing");
    let w = s.worktree.as_ref().unwrap();
    assert_eq!(w.operation_in_progress.as_deref(), Some("rebase"));
    assert_eq!(w.branch.as_deref(), Some("driver/rebasing"));
    assert!(s.has_uncommitted_changes && s.has_unmerged_commits, "{s:?}");

    assert_eq!(scan.orphan_dirs, vec![PathBuf::from(&stray)]);
    assert_eq!(scan.discarded.len(), 2);
    assert_eq!(
        scan.discarded[0].refname,
        "refs/driver/discarded/kept/1700000000"
    );
    assert_eq!(scan.discarded[1], dc);
    assert_eq!(scan.snapshots, vec![snap.clone()]);
    // Serializable for the UI.
    let json = serde_json::to_value(&scan).unwrap();
    assert!(json["sessions"].as_array().unwrap().len() == 8);

    // Without a worktrees root: no orphan dirs, and the switched worktree cannot be
    // attributed to its session.
    let scan2 = t.repo.scan_leftovers("main", None).unwrap();
    assert!(scan2.orphan_dirs.is_empty());
    assert!(by_id(&scan2, "switched").worktree.is_none());
    assert!(matches!(
        t.repo.scan_leftovers("nope", None),
        Err(Error::NotFound(_))
    ));
    // The scan is read-only.
    assert_eq!(
        t.repo.scan_leftovers("main", Some(&t.wt_root)).unwrap(),
        scan
    );

    // ---- cleanup ----
    // Harmless sessions go without force.
    for sid in ["merged", "kept", "gone"] {
        t.repo.remove_session(sid, "main", false).unwrap();
    }
    // At-risk ones need force.
    for sid in ["dirty", "unmerged", "nowt", "rebasing"] {
        match t.repo.remove_session(sid, "main", false) {
            Err(Error::UnmergedWork { details, .. }) => assert!(!details.is_empty()),
            other => panic!("{sid}: {other:?}"),
        }
    }
    assert!(dirty.join("wip.txt").exists());
    for sid in ["dirty", "unmerged", "nowt", "rebasing"] {
        t.repo.remove_session(sid, "main", true).unwrap();
    }
    assert!(!dirty.exists() && !rebasing.exists());
    // The switched worktree is removed by path; its branch `other` survives.
    t.repo.remove_session("switched", "main", false).unwrap();
    assert!(switched.exists());
    write_in(&switched, "dirty.txt", "x\n");
    assert!(matches!(
        t.repo.remove_worktree(&switched, false),
        Err(Error::UnmergedWork { .. })
    ));
    std::fs::remove_file(switched.join("dirty.txt")).unwrap();
    t.repo.remove_worktree(&switched, false).unwrap();
    assert!(!switched.exists());
    assert!(t.ref_exists("refs/heads/other"));
    assert!(matches!(
        t.repo.remove_worktree(&switched, false),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        t.repo.remove_worktree(&t.root, true),
        Err(Error::InvalidWorktreePath { .. })
    ));

    // Orphan directories: refuses non-empty without force, refuses registered worktrees
    // and paths in the repository.
    assert!(matches!(
        t.repo.remove_orphan_dir(&stray, false),
        Err(Error::UnmergedWork { .. })
    ));
    assert!(stray.join("leftover.txt").exists());
    t.repo.remove_orphan_dir(&stray, true).unwrap();
    assert!(!stray.exists());
    t.repo.remove_orphan_dir(&stray, false).unwrap(); // already gone
    let empty = t.wt_dir("empty");
    std::fs::create_dir_all(&empty).unwrap();
    t.repo.remove_orphan_dir(&empty, false).unwrap();
    assert!(!empty.exists());
    let live = t.session("live");
    assert!(matches!(
        t.repo.remove_orphan_dir(&live, true),
        Err(Error::InvalidWorktreePath { .. })
    ));
    assert!(matches!(
        t.repo.remove_orphan_dir(&t.root.join("sub"), true),
        Err(Error::InvalidWorktreePath { .. })
    ));
    assert!(matches!(
        t.repo
            .remove_orphan_dir(std::path::Path::new("relative"), true),
        Err(Error::InvalidWorktreePath { .. })
    ));

    let scan = t.repo.scan_leftovers("main", Some(&t.wt_root)).unwrap();
    let ids: Vec<&str> = scan
        .sessions
        .iter()
        .map(|s| s.session_id.as_str())
        .collect();
    assert_eq!(ids, vec!["live"]);
    assert!(by_id(&scan, "live").is_harmless());
    assert!(scan.orphan_dirs.is_empty());
    // Retention-managed refs are left alone by cleanup.
    assert_eq!(scan.discarded.len(), 2);
    assert_eq!(scan.snapshots.len(), 1);
    // The user's checkout never changed during all this (apart from the merge and the
    // user's own commit).
    assert!(t.status_lines(&t.root).is_empty());
}

/// A detached worktree with commits on no branch is protected.
#[test]
fn remove_worktree_protects_detached_commits() {
    let t = TestRepo::new();
    let d = t.wt_dir("detached");
    t.git(&[
        "worktree",
        "add",
        "-q",
        "--detach",
        d.to_str().unwrap(),
        "main",
    ]);
    t.agent_commit(&d, &[("x.txt", "x\n")], "only here");
    match t.repo.remove_worktree(&d, false) {
        Err(Error::UnmergedWork { details, .. }) => {
            assert!(
                details.iter().any(|d| d.contains("on no ref")),
                "{details:?}"
            )
        }
        other => panic!("{other:?}"),
    }
    // Once a ref keeps the commit, removal is allowed.
    let tip = t.git_in(&d, &["rev-parse", "HEAD"]);
    t.git(&["update-ref", "refs/driver/discarded/x/1", &tip]);
    t.repo.remove_worktree(&d, false).unwrap();
    assert!(!d.exists());
}
