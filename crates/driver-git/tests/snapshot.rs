//! Pair-mode snapshots of the user's checkout.

mod common;

use std::time::Duration;

use common::*;
use driver_git::*;

fn tree_files(t: &TestRepo, tree: &Oid) -> Vec<String> {
    t.git(&["ls-tree", "-r", "--name-only", tree.as_str()])
        .lines()
        .map(|s| s.to_string())
        .collect()
}

fn blob(t: &TestRepo, tree: &Oid, path: &str) -> String {
    t.git(&["cat-file", "-p", &format!("{tree}:{path}")])
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn snapshot_captures_disk_state_without_touching_anything() {
    let t = TestRepo::new();
    t.write(".gitignore", "*.log\n");
    t.write("gone.txt", "will be deleted\n");
    t.write("staged.txt", "base\n");
    let head = t.commit_all("base");
    // The user's in-progress state: unstaged, staged-then-edited, untracked, ignored,
    // deleted.
    t.write("README.md", "edited\n");
    t.write("staged.txt", "staged\n");
    t.git(&["add", "staged.txt"]);
    t.write("staged.txt", "staged and edited on disk\n");
    t.write("new dir/ünï cödé.txt", "untracked\n");
    t.write("x.log", "ignored\n");
    std::fs::remove_file(t.path("gone.txt")).unwrap();
    let index = t.index_bytes();
    let status = t.status_lines(&t.root);

    let s1 = t.repo.snapshot("pair").unwrap();
    assert_eq!(s1.id, SnapshotId::new("pair", 1));
    assert_eq!(s1.id.refname(), "refs/driver/snapshots/pair/1");
    assert_eq!(t.rev("refs/driver/snapshots/pair/1"), s1.commit.as_str());
    assert_eq!(s1.head.as_ref().map(|h| h.as_str()), Some(head.as_str()));
    assert_eq!(t.show(s1.commit.as_str(), "%P"), head);
    assert!((now() - s1.created_at).abs() < 60);
    assert_eq!(
        tree_files(&t, &s1.tree),
        strings(&[
            ".gitignore",
            "README.md",
            "new dir/ünï cödé.txt",
            "staged.txt"
        ])
    );
    assert_eq!(blob(&t, &s1.tree, "README.md"), "edited");
    assert_eq!(
        blob(&t, &s1.tree, "staged.txt"),
        "staged and edited on disk"
    );
    // Nothing about the checkout changed: index bytes, status, staged content, files.
    assert_eq!(t.index_bytes(), index);
    assert_eq!(t.status_lines(&t.root), status);
    assert_eq!(t.git(&["show", ":staged.txt"]), "staged");
    assert_eq!(t.read_str("x.log"), "ignored\n");
    assert_eq!(t.rev("HEAD"), head);
    assert!(t.git(&["stash", "list"]).is_empty());

    // Numbering continues per session; other sessions are separate.
    let s2 = t.repo.snapshot("pair").unwrap();
    let o1 = t.repo.snapshot("other").unwrap();
    let s3 = t.repo.snapshot("pair").unwrap();
    assert_eq!((s2.id.seq, s3.id.seq, o1.id.seq), (2, 3, 1));
    // Unchanged state: same tree.
    assert_eq!(s2.tree, s1.tree);
    let listed = t.repo.list_snapshots(Some("pair")).unwrap();
    assert_eq!(
        listed.iter().map(|s| s.id.seq).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(listed[0].commit, s1.commit);
    assert_eq!(listed[0].tree, s1.tree);
    assert_eq!(listed[0].head, s1.head);
    assert_eq!(t.repo.list_snapshots(None).unwrap().len(), 4);
    assert_eq!(
        t.repo
            .get_snapshot(&SnapshotId::new("pair", 2))
            .unwrap()
            .commit,
        s2.commit
    );
    assert!(matches!(
        t.repo.get_snapshot(&SnapshotId::new("pair", 9)),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        t.repo.snapshot("bad/id"),
        Err(Error::InvalidSessionId(_))
    ));
    // Snapshot refs do not show up as branches.
    assert!(t.repo.list_session_branches().unwrap().is_empty());
    assert_eq!(t.git(&["branch", "--format=%(refname:short)"]), "main");
}

#[test]
fn diff_between_snapshots_and_working_tree() {
    let t = TestRepo::new();
    t.write("a.txt", "1\n2\n3\n");
    t.commit_all("a");
    t.write("a.txt", "1\nTWO\n3\n");
    let s1 = t.repo.snapshot("p").unwrap();
    t.write("a.txt", "1\nTWO\n3\n4\n");
    t.write("b.txt", "new\n");
    let s2 = t.repo.snapshot("p").unwrap();
    let opts = DiffOptions::default();

    let d = t
        .repo
        .diff(
            &DiffSide::Snapshot(s1.id.clone()),
            &DiffSide::Snapshot(s2.id.clone()),
            &opts,
        )
        .unwrap();
    assert_eq!(d.files.len(), 2);
    let a = d.file("a.txt").unwrap();
    assert_eq!(
        (a.status, a.additions, a.deletions),
        (FileStatus::Modified, 1, 0)
    );
    let added: Vec<_> = a.hunks[0]
        .lines
        .iter()
        .filter(|l| l.kind == LineKind::Add)
        .collect();
    assert_eq!(
        (added[0].content.as_str(), added[0].new_line),
        ("4", Some(4))
    );
    assert_eq!(d.file("b.txt").unwrap().status, FileStatus::Added);

    // Snapshot vs the working tree: nothing changed since s2.
    let index = t.index_bytes();
    let d = t
        .repo
        .diff(
            &DiffSide::Snapshot(s2.id.clone()),
            &DiffSide::WorkingTree,
            &opts,
        )
        .unwrap();
    assert!(d.files.is_empty(), "{d:?}");
    std::fs::remove_file(t.path("b.txt")).unwrap();
    t.write("c.txt", "c\n");
    let d = t
        .repo
        .diff(
            &DiffSide::Snapshot(s2.id.clone()),
            &DiffSide::WorkingTree,
            &opts,
        )
        .unwrap();
    let got: Vec<(&str, FileStatus)> = d
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.status))
        .collect();
    assert_eq!(
        got,
        vec![("b.txt", FileStatus::Deleted), ("c.txt", FileStatus::Added)]
    );
    assert_eq!(t.index_bytes(), index);
    // HEAD vs a snapshot.
    let d = t
        .repo
        .diff(
            &DiffSide::Rev("HEAD".into()),
            &DiffSide::Snapshot(s1.id.clone()),
            &opts,
        )
        .unwrap();
    assert_eq!(d.files.len(), 1);
    assert_eq!((d.additions, d.deletions), (1, 1));
    assert!(matches!(
        t.repo.diff(
            &DiffSide::Snapshot(SnapshotId::new("p", 7)),
            &DiffSide::WorkingTree,
            &opts
        ),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn restore_one_file_everything_and_undo() {
    let t = TestRepo::new();
    t.write("a.txt", "a0\n");
    t.write("dir/b.txt", "b\n");
    let head = t.commit_all("base");
    // State 1.
    t.write("a.txt", "a1\n");
    t.write("u.txt", "untracked 1\n");
    let s1 = t.repo.snapshot("p").unwrap();
    // State 2.
    t.write("a.txt", "a2\n");
    t.write("README.md", "changed\n");
    std::fs::remove_file(t.path("u.txt")).unwrap();
    std::fs::remove_file(t.path("dir/b.txt")).unwrap();
    t.write("dir/c.txt", "c\n");
    t.write("newdir/deep/x.txt", "x\n");
    let index = t.index_bytes();

    // One file.
    let r = t
        .repo
        .restore_snapshot(&s1.id, Some(&strings(&["a.txt"])))
        .unwrap();
    assert_eq!(r.written, strings(&["a.txt"]));
    assert!(r.removed.is_empty());
    assert_eq!(r.safety_snapshot.id.seq, 2);
    assert_eq!(t.read_str("a.txt"), "a1\n");
    assert_eq!(t.read_str("README.md"), "changed\n");
    assert!(t.path("newdir/deep/x.txt").exists());
    // A directory restores everything below it (here: deletes dir/c.txt, brings back b).
    let r = t
        .repo
        .restore_snapshot(&s1.id, Some(&strings(&["dir"])))
        .unwrap();
    assert_eq!(
        (r.written.clone(), r.removed.clone()),
        (strings(&["dir/b.txt"]), strings(&["dir/c.txt"]))
    );
    assert_eq!(r.safety_snapshot.id.seq, 3);
    // Nothing selected: nothing happens (beyond the safety snapshot).
    let r = t.repo.restore_snapshot(&s1.id, Some(&[])).unwrap();
    assert!(r.written.is_empty() && r.removed.is_empty());
    assert!(matches!(
        t.repo
            .restore_snapshot(&s1.id, Some(&strings(&["../outside"]))),
        Err(Error::InvalidPath(_))
    ));

    // Re-create the state-2 extras, then restore everything.
    t.write("dir/c.txt", "c\n");
    std::fs::remove_file(t.path("dir/b.txt")).unwrap();
    t.write("a.txt", "a2\n");
    let state2 = t.repo.snapshot("p").unwrap();
    let r = t.repo.restore_snapshot(&s1.id, None).unwrap();
    assert_eq!(
        r.written,
        strings(&["README.md", "a.txt", "dir/b.txt", "u.txt"])
    );
    assert_eq!(r.removed, strings(&["dir/c.txt", "newdir/deep/x.txt"]));
    assert_eq!(r.safety_snapshot.tree, state2.tree);
    assert_eq!(t.read_str("a.txt"), "a1\n");
    assert_eq!(t.read_str("README.md"), "hello\n");
    assert_eq!(t.read_str("u.txt"), "untracked 1\n");
    assert_eq!(t.read_str("dir/b.txt"), "b\n");
    assert!(!t.path("dir/c.txt").exists());
    assert!(!t.path("newdir").exists(), "empty directories are pruned");
    // Restored changes are unstaged; the index and HEAD are untouched.
    assert_eq!(t.index_bytes(), index);
    assert_eq!(t.rev("HEAD"), head);
    assert_eq!(t.status_lines(&t.root), strings(&[" M a.txt", "?? u.txt"]));
    let d = t
        .repo
        .diff(
            &DiffSide::Snapshot(s1.id.clone()),
            &DiffSide::WorkingTree,
            &DiffOptions::default(),
        )
        .unwrap();
    assert!(d.files.is_empty(), "{d:?}");

    // Undo the restore with its safety snapshot.
    t.repo
        .restore_snapshot(&r.safety_snapshot.id, None)
        .unwrap();
    assert_eq!(t.read_str("a.txt"), "a2\n");
    assert_eq!(t.read_str("README.md"), "changed\n");
    assert_eq!(t.read_str("newdir/deep/x.txt"), "x\n");
    assert_eq!(t.read_str("dir/c.txt"), "c\n");
    assert!(!t.path("u.txt").exists() && !t.path("dir/b.txt").exists());
}

#[test]
fn restore_file_directory_swaps() {
    let t = TestRepo::new();
    t.write("thing", "a file\n");
    let s1 = t.repo.snapshot("p").unwrap();
    std::fs::remove_file(t.path("thing")).unwrap();
    t.write("thing/inner.txt", "now a directory\n");
    let s2 = t.repo.snapshot("p").unwrap();
    t.repo.restore_snapshot(&s1.id, None).unwrap();
    assert_eq!(t.read_str("thing"), "a file\n");
    t.repo.restore_snapshot(&s2.id, None).unwrap();
    assert_eq!(t.read_str("thing/inner.txt"), "now a directory\n");
}

#[test]
fn restore_never_overwrites_ignored_files() {
    let t = TestRepo::new();
    t.write("notes.txt", "from the snapshot\n");
    t.write("other.txt", "o1\n");
    let s1 = t.repo.snapshot("p").unwrap();
    // notes.txt becomes ignored and gets different content; other.txt changes.
    let exclude = t.root.join(".git").join("info").join("exclude");
    let mut ex = std::fs::read_to_string(&exclude).unwrap_or_default();
    ex.push_str("\nnotes.txt\n");
    std::fs::write(&exclude, ex).unwrap();
    t.write("notes.txt", "precious ignored content\n");
    t.write("other.txt", "o2\n");
    match t.repo.restore_snapshot(&s1.id, None) {
        Err(Error::DirtyOverlap { paths, .. }) => assert_eq!(paths, strings(&["notes.txt"])),
        other => panic!("{other:?}"),
    }
    assert_eq!(t.read_str("notes.txt"), "precious ignored content\n");
    assert_eq!(
        t.read_str("other.txt"),
        "o2\n",
        "nothing is restored when refused"
    );
    // Restoring only the other file works.
    t.repo
        .restore_snapshot(&s1.id, Some(&strings(&["other.txt"])))
        .unwrap();
    assert_eq!(t.read_str("other.txt"), "o1\n");
    assert_eq!(t.read_str("notes.txt"), "precious ignored content\n");
}

#[test]
fn snapshots_in_an_unborn_repository() {
    let t = TestRepo::empty();
    t.write("first.txt", "1\n");
    let s1 = t.repo.snapshot("p").unwrap();
    assert_eq!(s1.head, None);
    assert_eq!(t.show(s1.commit.as_str(), "%P"), "");
    assert_eq!(tree_files(&t, &s1.tree), strings(&["first.txt"]));
    std::fs::remove_file(t.path("first.txt")).unwrap();
    t.write("second.txt", "2\n");
    let r = t.repo.restore_snapshot(&s1.id, None).unwrap();
    assert_eq!(
        (r.written, r.removed),
        (strings(&["first.txt"]), strings(&["second.txt"]))
    );
    assert_eq!(t.read_str("first.txt"), "1\n");
    assert!(!t.path("second.txt").exists());
    assert_eq!(t.repo.list_snapshots(None).unwrap()[0].head, None);
    // An empty working tree snapshots to the empty tree.
    std::fs::remove_file(t.path("first.txt")).unwrap();
    let s = t.repo.snapshot("p").unwrap();
    assert!(tree_files(&t, &s.tree).is_empty());
}

#[test]
fn delete_and_prune_snapshots() {
    let t = TestRepo::new();
    t.repo.snapshot("a").unwrap();
    t.repo.snapshot("a").unwrap();
    let b = t.repo.snapshot("b").unwrap();
    // A snapshot taken long ago (committer date in 2001).
    let mut env = t.opts.extra_env.clone();
    env.push(("GIT_COMMITTER_DATE".into(), "1000000000 +0000".into()));
    let old_repo = Repo::open_with(
        &t.root,
        GitOptions {
            extra_env: env,
            ..GitOptions::default()
        },
    )
    .unwrap();
    let old = old_repo.snapshot("old").unwrap();
    assert_eq!(old.created_at, 1_000_000_000);
    let all = t.repo.list_snapshots(None).unwrap();
    assert_eq!(all.len(), 4);
    assert!(all.contains(&old) && all.contains(&b));

    assert!(t
        .repo
        .prune_snapshots_before(1_000_000_000)
        .unwrap()
        .is_empty());
    let pruned = t.repo.prune_snapshots(Duration::from_secs(3600)).unwrap();
    assert_eq!(
        pruned.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
        vec![SnapshotId::new("old", 1)]
    );
    assert!(!t.ref_exists("refs/driver/snapshots/old/1"));

    assert_eq!(t.repo.delete_snapshots("a").unwrap(), 2);
    assert_eq!(t.repo.delete_snapshots("a").unwrap(), 0);
    assert_eq!(t.repo.list_snapshots(None).unwrap(), vec![b.clone()]);
    // Numbering restarts after all of a session's snapshots are gone.
    assert_eq!(t.repo.snapshot("a").unwrap().id.seq, 1);
    let pruned = t.repo.prune_snapshots_before(now() + 10).unwrap();
    assert_eq!(pruned.len(), 2);
    assert!(t.repo.list_snapshots(None).unwrap().is_empty());
}
