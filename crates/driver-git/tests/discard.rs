//! Discarding a changeset, keeping it recoverable, restoring and pruning it.

mod common;

use std::time::Duration;

use common::*;
use driver_git::*;

#[test]
fn discard_keeps_everything_and_restore_brings_it_back() {
    let t = TestRepo::new();
    t.write(".gitignore", "*.tmp\n");
    t.commit_all("ignore");
    let d = t.session("s");
    let committed = t.agent_commit(&d, &[("done.txt", "committed\n")], "agent");
    write_in(&d, "wip.txt", "uncommitted\n");
    write_in(&d, "README.md", "edited\n");
    write_in(&d, "scratch.tmp", "ignored\n");

    let dc = t.repo.discard("s").unwrap();
    assert_eq!(dc.session_id, "s");
    assert_eq!(
        dc.refname,
        format!("refs/driver/discarded/s/{}", dc.discarded_at)
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!((now - dc.discarded_at).abs() < 60, "{dc:?}");
    // The uncommitted work was captured on top of the agent's commit.
    assert_eq!(t.rev(&format!("{}^", dc.tip)), committed);
    assert_eq!(
        t.show(dc.tip.as_str(), "%an <%ae>"),
        "Agentic Driver <driver@localhost>"
    );
    assert_eq!(
        t.git(&["show", &format!("{}:wip.txt", dc.tip)]),
        "uncommitted"
    );
    assert_eq!(t.git(&["show", &format!("{}:README.md", dc.tip)]), "edited");
    // Worktree and branch are gone, the ref keeps the tip.
    assert!(!d.exists());
    assert!(!t.ref_exists("refs/heads/driver/s"));
    assert_eq!(t.rev(&dc.refname), dc.tip.as_str());
    assert!(t.repo.session_worktree("s").unwrap().is_none());
    assert!(t.repo.list_session_branches().unwrap().is_empty());
    assert_eq!(t.repo.list_discarded(None).unwrap(), vec![dc.clone()]);
    assert_eq!(t.repo.list_discarded(Some("s")).unwrap(), vec![dc.clone()]);
    assert!(t.repo.list_discarded(Some("other")).unwrap().is_empty());
    // The user's checkout is untouched.
    assert!(t.status_lines(&t.root).is_empty());

    // Restore: branch back, discard ref gone; attach a fresh worktree.
    let b = t.repo.restore_discarded("s", None).unwrap();
    assert_eq!(b.name, "driver/s");
    assert_eq!(b.refname, "refs/heads/driver/s");
    assert_eq!(b.tip, dc.tip);
    assert_eq!(b.session_id.as_deref(), Some("s"));
    assert!(!t.ref_exists(&dc.refname));
    assert!(t.repo.list_discarded(None).unwrap().is_empty());
    let d2 = t.wt_dir("s-again");
    let w = t.repo.attach_worktree("s", &d2).unwrap();
    assert!(same_dir(&w.path, &d2));
    assert_eq!(w.branch.as_deref(), Some("driver/s"));
    assert_eq!(
        std::fs::read_to_string(d2.join("wip.txt")).unwrap(),
        "uncommitted\n"
    );
    assert_eq!(
        std::fs::read_to_string(d2.join("done.txt")).unwrap(),
        "committed\n"
    );
    assert!(t.status_lines(&d2).is_empty());
    // The restored session merges like any other.
    t.repo
        .merge("driver/s", "main", &MergeOptions::squash("restored"))
        .unwrap();
    assert_eq!(t.read_str("wip.txt"), "uncommitted\n");
}

#[test]
fn several_discards_restore_by_timestamp_and_conflicts() {
    let t = TestRepo::new();
    let d = t.session("s");
    let first = t.agent_commit(&d, &[("v.txt", "first\n")], "first");
    let a = t.repo.discard("s").unwrap();
    // Same session id again, discarded again (possibly within the same second).
    let d = t.session("s");
    let second = t.agent_commit(&d, &[("v.txt", "second\n")], "second");
    let b = t.repo.discard("s").unwrap();
    // A collision within the same second bumps the timestamp.
    assert!(b.discarded_at > a.discarded_at, "{a:?} {b:?}");
    assert_eq!(
        (a.tip.as_str(), b.tip.as_str()),
        (first.as_str(), second.as_str())
    );
    let listed = t.repo.list_discarded(Some("s")).unwrap();
    assert_eq!(listed, vec![a.clone(), b.clone()]);

    // Restore the older one explicitly.
    let restored = t.repo.restore_discarded("s", Some(a.discarded_at)).unwrap();
    assert_eq!(restored.tip, a.tip);
    assert_eq!(t.repo.list_discarded(Some("s")).unwrap(), vec![b.clone()]);
    // The branch exists now: restoring again is refused and changes nothing.
    assert!(matches!(
        t.repo.restore_discarded("s", None),
        Err(Error::BranchExists(_))
    ));
    assert_eq!(t.repo.list_discarded(Some("s")).unwrap(), vec![b.clone()]);
    assert_eq!(t.rev("driver/s"), first);
    // Unknown timestamp / session.
    assert!(matches!(
        t.repo.restore_discarded("s", Some(1)),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        t.repo.restore_discarded("nobody", None),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        t.repo.restore_discarded("../x", None),
        Err(Error::InvalidSessionId(_))
    ));
    // Discarding a branch without a worktree works too.
    let c = t.repo.discard("s").unwrap();
    assert_eq!(c.tip.as_str(), first);
    assert_eq!(t.repo.list_discarded(Some("s")).unwrap().len(), 2);
    assert!(matches!(t.repo.discard("s"), Err(Error::NotFound(_))));
}

#[test]
fn prune_by_age() {
    let t = TestRepo::new();
    let d = t.session("new");
    t.agent_commit(&d, &[("n.txt", "n\n")], "n");
    let fresh = t.repo.discard("new").unwrap();
    // A changeset discarded long ago (created by hand: same ref layout).
    let d = t.session("old");
    let old_tip = t.agent_commit(&d, &[("o.txt", "o\n")], "o");
    t.repo.remove_session("old", "main", true).unwrap();
    t.git(&[
        "update-ref",
        "refs/driver/discarded/old/1000000000",
        &old_tip,
    ]);
    // Refs that do not follow the layout are ignored.
    t.git(&[
        "update-ref",
        "refs/driver/discarded/old/not-a-time",
        &old_tip,
    ]);

    let all = t.repo.list_discarded(None).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].session_id, "old");
    assert_eq!(all[0].discarded_at, 1_000_000_000);
    assert_eq!(all[1], fresh);

    assert!(t
        .repo
        .prune_discarded_before(1_000_000_000)
        .unwrap()
        .is_empty());
    let pruned = t
        .repo
        .prune_discarded(Duration::from_secs(24 * 3600))
        .unwrap();
    assert_eq!(pruned.len(), 1);
    assert_eq!(pruned[0].refname, "refs/driver/discarded/old/1000000000");
    assert!(!t.ref_exists("refs/driver/discarded/old/1000000000"));
    assert_eq!(t.repo.list_discarded(None).unwrap(), vec![fresh.clone()]);
    // Pruning everything up to now + 1s drops the fresh one too.
    let pruned = t
        .repo
        .prune_discarded_before(fresh.discarded_at + 1)
        .unwrap();
    assert_eq!(pruned, vec![fresh]);
    assert!(t.repo.list_discarded(None).unwrap().is_empty());
    assert!(t.ref_exists("refs/driver/discarded/old/not-a-time"));
}

#[test]
fn remove_session_respects_discard_refs() {
    let t = TestRepo::new();
    let d = t.session("s");
    let tip = t.agent_commit(&d, &[("x.txt", "x\n")], "agent");
    // Unmerged and not discarded: removal needs force.
    match t.repo.remove_session("s", "main", false) {
        Err(Error::UnmergedWork { details, .. }) => {
            assert!(
                details.iter().any(|d| d.contains("not merged")),
                "{details:?}"
            )
        }
        other => panic!("{other:?}"),
    }
    assert!(d.exists());
    // Keep the tip under a discard ref by hand (as an earlier discard of the same
    // commits would): now plain removal is allowed.
    t.git(&["update-ref", "refs/driver/discarded/s/1700000000", &tip]);
    let removed = t.repo.remove_session("s", "main", false).unwrap();
    assert_eq!(removed.branch.as_deref(), Some("driver/s"));
    assert_eq!(
        removed.branch_tip.as_ref().map(|o| o.as_str()),
        Some(tip.as_str())
    );
    assert!(same_dir(
        &t.wt_root,
        removed.worktree.as_ref().unwrap().parent().unwrap()
    ));
    assert!(!d.exists());
    assert!(matches!(
        t.repo.remove_session("s", "main", false),
        Err(Error::NotFound(_))
    ));
}
