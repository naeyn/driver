//! Per-turn checkpoints of session worktrees.

mod common;

use common::*;
use driver_git::*;

fn read_in(dir: &std::path::Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(rel)).ok()
}

#[test]
fn checkpoint_records_the_worktree_without_touching_index_or_branch() {
    let t = TestRepo::new();
    t.write(".gitignore", "*.log\n");
    t.commit_all("ignore logs");
    let d = t.session("s");
    let head = t.agent_commit(&d, &[("a.txt", "committed\n")], "agent");
    write_in(&d, "a.txt", "edited\n");
    write_in(&d, "new.txt", "untracked\n");
    write_in(&d, "x.log", "ignored\n");
    let status_before = t.status_lines(&d);
    let index_before = t.git_in(&d, &["ls-files", "-s"]);

    let cp = t.repo.checkpoint("s", 1, Some("uuid-1")).unwrap();
    assert_eq!(cp.turn, 1);
    assert_eq!(cp.head.as_ref().map(|o| o.to_string()), Some(head.clone()));
    assert_eq!(t.rev(&format!("{}^", cp.commit)), head);
    assert_eq!(t.rev("refs/heads/driver/s"), head);
    assert_eq!(t.status_lines(&d), status_before);
    assert_eq!(t.git_in(&d, &["ls-files", "-s"]), index_before);
    let files = t.git(&["ls-tree", "-r", "--name-only", cp.tree.as_str()]);
    assert!(files.lines().any(|l| l == "new.txt"));
    assert!(!files.lines().any(|l| l == "x.log"));
    assert_eq!(t.git(&["cat-file", "-p", &format!("{}:a.txt", cp.tree)]), "edited");

    // The same turn can be written again; listing reads the resume point back.
    write_in(&d, "a.txt", "edited again\n");
    let again = t.repo.checkpoint("s", 1, None).unwrap();
    assert_ne!(again.commit, cp.commit);
    t.repo.checkpoint("s", 2, Some("uuid-2")).unwrap();
    let all = t.repo.list_checkpoints(Some("s")).unwrap();
    assert_eq!(all.iter().map(|c| c.turn).collect::<Vec<_>>(), vec![1, 2]);
    assert_eq!(all[0].commit, again.commit);
    assert_eq!(all[0].resume_at, None);
    assert_eq!(all[1].resume_at.as_deref(), Some("uuid-2"));
    assert_eq!(t.repo.get_checkpoint("s", 2).unwrap().turn, 2);
    assert!(matches!(t.repo.get_checkpoint("s", 9), Err(Error::NotFound(_))));
}

#[test]
fn restore_brings_back_the_files_of_a_turn() {
    let t = TestRepo::new();
    t.write(".gitignore", "*.log\n");
    t.write("keep.txt", "base\n");
    let base = t.commit_all("base");
    let d = t.session("s");
    write_in(&d, "keep.txt", "turn 1\n");
    write_in(&d, "one.txt", "one\n");
    t.repo.checkpoint("s", 1, None).unwrap();
    // Turn 2 is committed by the capture, then turn 3 leaves uncommitted work.
    write_in(&d, "keep.txt", "turn 2\n");
    std::fs::remove_file(d.join("one.txt")).unwrap();
    write_in(&d, "two/deep.txt", "two\n");
    let head = t.commit_all_in(&d, "capture");
    write_in(&d, "three.txt", "three\n");
    write_in(&d, "build.log", "ignored\n");
    let index_before = t.git_in(&d, &["ls-files", "-s"]);

    let cp = t.repo.get_checkpoint("s", 1).unwrap();
    let (written, removed) = t.repo.restore_worktree_to("s", cp.commit.as_str()).unwrap();
    assert_eq!(read_in(&d, "keep.txt").as_deref(), Some("turn 1\n"));
    assert_eq!(read_in(&d, "one.txt").as_deref(), Some("one\n"));
    assert_eq!(read_in(&d, "three.txt"), None);
    assert!(!d.join("two").exists());
    assert_eq!(read_in(&d, "build.log").as_deref(), Some("ignored\n"));
    assert!(written.contains(&"one.txt".to_string()));
    assert!(removed.contains(&"three.txt".to_string()));
    // Branch and index stay; the difference shows as uncommitted changes.
    assert_eq!(t.rev("refs/heads/driver/s"), head);
    assert_eq!(t.git_in(&d, &["ls-files", "-s"]), index_before);
    assert!(!t.status_lines(&d).is_empty());

    // Back to the session's base: everything the agent did is gone from disk.
    t.repo.restore_worktree_to("s", &base).unwrap();
    assert_eq!(read_in(&d, "keep.txt").as_deref(), Some("base\n"));
    assert_eq!(read_in(&d, "one.txt"), None);
    assert!(matches!(
        t.repo.restore_worktree_to("s", "refs/driver/checkpoints/s/turn/7"),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn checkpoints_go_with_the_session() {
    let t = TestRepo::new();
    let d = t.session("gone");
    write_in(&d, "a.txt", "a\n");
    t.repo.checkpoint("gone", 1, None).unwrap();
    t.repo.checkpoint("gone", 2, None).unwrap();
    t.repo.remove_session("gone", "main", true).unwrap();
    assert!(t.repo.list_checkpoints(Some("gone")).unwrap().is_empty());

    let d = t.session("tossed");
    t.agent_commit(&d, &[("b.txt", "b\n")], "b");
    t.repo.checkpoint("tossed", 1, None).unwrap();
    t.repo.discard("tossed").unwrap();
    assert!(t.repo.list_checkpoints(Some("tossed")).unwrap().is_empty());

    // Orphans (a crash between removing a session and its checkpoints) are pruned;
    // checkpoints of live sessions stay.
    let d = t.session("live");
    write_in(&d, "c.txt", "c\n");
    let live = t.repo.checkpoint("live", 1, None).unwrap();
    t.git(&["update-ref", "refs/driver/checkpoints/orphan/turn/1", live.commit.as_str()]);
    let pruned = t.repo.prune_orphan_checkpoints().unwrap();
    assert_eq!(pruned.iter().map(|c| c.session_id.as_str()).collect::<Vec<_>>(), vec!["orphan"]);
    assert_eq!(t.repo.list_checkpoints(None).unwrap().len(), 1);
    // Leftover scanning does not report checkpoint refs.
    assert!(t.repo.scan_leftovers("main", None).is_ok());
}
