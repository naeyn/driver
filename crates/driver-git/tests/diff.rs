//! Structured changeset diffs.

mod common;

use std::time::Instant;

use common::*;
use driver_git::*;

fn opts() -> DiffOptions {
    DiffOptions::default()
}

/// Every hunk's line numbers are consistent with its header.
fn check_hunks(f: &FileDiff) {
    for h in &f.hunks {
        let (mut o, mut n) = (h.old_start, h.new_start);
        for l in &h.lines {
            match l.kind {
                LineKind::Context => {
                    assert_eq!((l.old_line, l.new_line), (Some(o), Some(n)), "{}", f.path);
                    o += 1;
                    n += 1;
                }
                LineKind::Remove => {
                    assert_eq!((l.old_line, l.new_line), (Some(o), None), "{}", f.path);
                    o += 1;
                }
                LineKind::Add => {
                    assert_eq!((l.old_line, l.new_line), (None, Some(n)), "{}", f.path);
                    n += 1;
                }
            }
        }
        if !f.truncated {
            assert_eq!(o - h.old_start, h.old_lines, "{}", f.path);
            assert_eq!(n - h.new_start, h.new_lines, "{}", f.path);
        }
    }
    if !f.truncated && !f.binary {
        let adds = f
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter(|l| l.kind == LineKind::Add)
            .count();
        let dels = f
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter(|l| l.kind == LineKind::Remove)
            .count();
        assert_eq!(
            (adds as u32, dels as u32),
            (f.additions, f.deletions),
            "{}",
            f.path
        );
    }
}

#[test]
fn large_diff_is_fast_and_exact() {
    let t = TestRepo::new();
    t.write("big.txt", numbered(5000));
    t.commit_all("big");
    let d = t.session("big");
    // Rewrite every other line of a 5,000-line file and add a new 5,000-line file.
    let changed: String = (1..=5000)
        .map(|i| {
            if i % 2 == 0 {
                format!("changed {i}\n")
            } else {
                format!("line {i}\n")
            }
        })
        .collect();
    write_in(&d, "big.txt", &changed);
    write_in(&d, "new.txt", numbered(5000));
    let start = Instant::now();
    let cs = t.repo.session_changeset("big", "main", &opts()).unwrap();
    let elapsed = start.elapsed();
    eprintln!("session_changeset over 15,000 changed lines took {elapsed:?}");
    assert!(elapsed.as_secs_f64() < 10.0, "too slow: {elapsed:?}");
    let big = cs.diff.file("big.txt").unwrap();
    assert_eq!((big.additions, big.deletions), (2500, 2500));
    let new = cs.diff.file("new.txt").unwrap();
    assert_eq!(new.status, FileStatus::Added);
    assert_eq!((new.additions, new.deletions), (5000, 0));
    assert_eq!(cs.diff.additions, 7500);
    assert_eq!(cs.diff.deletions, 2500);
    check_hunks(big);
    check_hunks(new);
    let last = new.hunks.last().unwrap().lines.last().unwrap();
    assert_eq!(
        (last.content.as_str(), last.new_line),
        ("line 5000", Some(5000))
    );

    // Diffing again (no capture needed) is fast too.
    let start = Instant::now();
    let again = t.repo.changeset("driver/big", "main", &opts()).unwrap();
    eprintln!("changeset (diff only) took {:?}", start.elapsed());
    assert_eq!(again.diff, cs.diff);
}

#[test]
fn line_numbers_context_and_sections() {
    let t = TestRepo::new();
    t.write("f.txt", numbered(20));
    t.commit_all("f");
    let d = t.session("s");
    let mut lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    lines[9] = "line ten".into(); // line 10 changed
    lines.insert(15, "inserted".into()); // new line 16
    write_in(&d, "f.txt", lines.join("\n") + "\n");
    let cs = t.repo.session_changeset("s", "main", &opts()).unwrap();
    let f = cs.diff.file("f.txt").unwrap();
    assert_eq!(f.status, FileStatus::Modified);
    assert_eq!((f.additions, f.deletions), (2, 1));
    check_hunks(f);
    // Changes 6 lines apart with 3 lines of context merge into one hunk.
    assert_eq!(f.hunks.len(), 1);
    let h = &f.hunks[0];
    assert_eq!(
        (h.old_start, h.old_lines, h.new_start, h.new_lines),
        (7, 12, 7, 13)
    );
    let rm = h.lines.iter().find(|l| l.kind == LineKind::Remove).unwrap();
    assert_eq!((rm.content.as_str(), rm.old_line), ("line 10", Some(10)));
    let adds: Vec<_> = h
        .lines
        .iter()
        .filter(|l| l.kind == LineKind::Add)
        .map(|l| (l.content.as_str(), l.new_line.unwrap()))
        .collect();
    assert_eq!(adds, vec![("line ten", 10), ("inserted", 16)]);

    // Zero context.
    let d0 = t
        .repo
        .changeset(
            "driver/s",
            "main",
            &DiffOptions {
                context_lines: 0,
                ..opts()
            },
        )
        .unwrap();
    let f0 = d0.diff.file("f.txt").unwrap();
    assert_eq!(f0.hunks.len(), 2);
    assert!(f0
        .hunks
        .iter()
        .flat_map(|h| &h.lines)
        .all(|l| l.kind != LineKind::Context));
    check_hunks(f0);
}

#[test]
fn crlf_and_missing_final_newline() {
    let t = TestRepo::new();
    t.write("crlf.txt", "one\r\ntwo\r\nthree\r\n");
    t.write("noeol.txt", "a\nb");
    t.write("addeol.txt", "x\ny");
    t.write("dropeol.txt", "p\nq\n");
    t.commit_all("eol");
    let d = t.session("s");
    write_in(&d, "crlf.txt", "one\r\nTWO\r\nthree\r\n");
    write_in(&d, "noeol.txt", "a\nc");
    write_in(&d, "addeol.txt", "x\ny\n");
    write_in(&d, "dropeol.txt", "p\nq");
    write_in(&d, "mixed.txt", "unix\nwindows\r\nlast");
    let cs = t.repo.session_changeset("s", "main", &opts()).unwrap();
    for f in &cs.diff.files {
        check_hunks(f);
    }

    let f = cs.diff.file("crlf.txt").unwrap();
    let l = &f.hunks[0].lines;
    assert!(l.iter().all(|l| l.crlf), "{l:?}");
    assert!(l.iter().all(|l| !l.content.contains('\r')));
    let rm = l.iter().find(|l| l.kind == LineKind::Remove).unwrap();
    let add = l.iter().find(|l| l.kind == LineKind::Add).unwrap();
    assert_eq!((rm.content.as_str(), add.content.as_str()), ("two", "TWO"));
    assert!(!rm.no_newline_at_eof && !add.no_newline_at_eof);

    let f = cs.diff.file("noeol.txt").unwrap();
    let l = &f.hunks[0].lines;
    let kinds: Vec<_> = l
        .iter()
        .map(|l| (l.kind, l.content.as_str(), l.no_newline_at_eof))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (LineKind::Context, "a", false),
            (LineKind::Remove, "b", true),
            (LineKind::Add, "c", true),
        ]
    );

    let f = cs.diff.file("addeol.txt").unwrap();
    let kinds: Vec<_> = f.hunks[0]
        .lines
        .iter()
        .map(|l| (l.kind, l.content.as_str(), l.no_newline_at_eof))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (LineKind::Context, "x", false),
            (LineKind::Remove, "y", true),
            (LineKind::Add, "y", false),
        ]
    );

    let f = cs.diff.file("dropeol.txt").unwrap();
    let kinds: Vec<_> = f.hunks[0]
        .lines
        .iter()
        .map(|l| (l.kind, l.content.as_str(), l.no_newline_at_eof))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (LineKind::Context, "p", false),
            (LineKind::Remove, "q", false),
            (LineKind::Add, "q", true),
        ]
    );

    let f = cs.diff.file("mixed.txt").unwrap();
    let l: Vec<_> = f.hunks[0]
        .lines
        .iter()
        .map(|l| (l.content.as_str(), l.crlf, l.no_newline_at_eof))
        .collect();
    assert_eq!(
        l,
        vec![
            ("unix", false, false),
            ("windows", true, false),
            ("last", false, true)
        ]
    );
}

#[test]
fn awkward_file_names() {
    let t = TestRepo::new();
    let names = [
        "with space.txt",
        "ünïcødé/файл 名前.txt",
        "[brackets] and (parens).txt",
        "-leading-dash.txt",
        "it's 100% #1; ok=&~.txt",
        "dir with space/sub dir/x.txt",
        "emoji 🎉.md",
    ];
    t.write("old name ä.txt", numbered(30));
    t.commit_all("base");
    let d = t.session("names");
    for n in names {
        write_in(&d, n, format!("content of {n}\n"));
    }
    // A rename with a non-ASCII target and a small edit.
    let mut renamed = numbered(30);
    renamed.push_str("one more\n");
    std::fs::remove_file(d.join("old name ä.txt")).unwrap();
    write_in(&d, "new name é.txt", &renamed);
    let cs = t.repo.session_changeset("names", "main", &opts()).unwrap();
    for n in names {
        let f = cs.diff.file(n).unwrap_or_else(|| {
            panic!(
                "{n} missing: {:?}",
                cs.diff.files.iter().map(|f| &f.path).collect::<Vec<_>>()
            )
        });
        assert_eq!(f.status, FileStatus::Added);
        assert_eq!(f.hunks[0].lines[0].content, format!("content of {n}"));
        check_hunks(f);
    }
    let r = cs.diff.file("new name é.txt").unwrap();
    assert_eq!(r.status, FileStatus::Renamed);
    assert_eq!(r.old_path.as_deref(), Some("old name ä.txt"));
    assert!(r.similarity.unwrap() >= 90, "{:?}", r.similarity);
    assert_eq!((r.additions, r.deletions), (1, 0));
    check_hunks(r);
    assert_eq!(cs.diff.files.len(), names.len() + 1);

    // Without rename detection: a delete and an add.
    let cs2 = t
        .repo
        .changeset(
            "driver/names",
            "main",
            &DiffOptions {
                detect_renames: false,
                ..opts()
            },
        )
        .unwrap();
    assert_eq!(
        cs2.diff.file("old name ä.txt").unwrap().status,
        FileStatus::Deleted
    );
    assert_eq!(
        cs2.diff.file("new name é.txt").unwrap().status,
        FileStatus::Added
    );
}

#[test]
fn binary_empty_deleted_and_mode_changes() {
    let t = TestRepo::new();
    t.write("img.bin", [0u8, 1, 2, 3, 0, 255, 254]);
    t.write("doomed.txt", "x\ny\nz\n");
    t.write("script.sh", "#!/bin/sh\necho hi\n");
    t.commit_all("base");
    let d = t.session("s");
    write_in(&d, "img.bin", [0u8, 9, 9, 9, 0, 255]);
    write_in(&d, "new.bin", [0u8; 64]);
    write_in(&d, "empty.txt", "");
    std::fs::remove_file(d.join("doomed.txt")).unwrap();
    t.git_in(&d, &["update-index", "--chmod=+x", "script.sh"]);
    t.commit_all_in(&d, "changes");
    let cs = t.repo.changeset("driver/s", "main", &opts()).unwrap();

    let f = cs.diff.file("img.bin").unwrap();
    assert!(f.binary && f.hunks.is_empty());
    assert_eq!(
        (f.status, f.additions, f.deletions),
        (FileStatus::Modified, 0, 0)
    );
    assert!(f.old_oid.is_some() && f.new_oid.is_some() && f.old_oid != f.new_oid);

    let f = cs.diff.file("new.bin").unwrap();
    assert!(
        f.binary && f.status == FileStatus::Added && f.old_oid.is_none() && f.old_mode.is_none()
    );
    assert_eq!(f.new_mode.as_deref(), Some("100644"));

    let f = cs.diff.file("empty.txt").unwrap();
    assert!(!f.binary && f.hunks.is_empty() && f.status == FileStatus::Added);
    assert_eq!((f.additions, f.deletions), (0, 0));

    let f = cs.diff.file("doomed.txt").unwrap();
    assert_eq!(f.status, FileStatus::Deleted);
    assert!(f.new_oid.is_none() && f.new_mode.is_none());
    let rm: Vec<_> = f.hunks[0]
        .lines
        .iter()
        .map(|l| (l.kind, l.old_line, l.content.as_str()))
        .collect();
    assert_eq!(
        rm,
        vec![
            (LineKind::Remove, Some(1), "x"),
            (LineKind::Remove, Some(2), "y"),
            (LineKind::Remove, Some(3), "z"),
        ]
    );

    let f = cs.diff.file("script.sh").unwrap();
    assert_eq!(f.status, FileStatus::Modified);
    assert_eq!(
        (f.old_mode.as_deref(), f.new_mode.as_deref()),
        (Some("100644"), Some("100755"))
    );
    assert!(f.hunks.is_empty() && f.old_oid == f.new_oid);
}

/// File content that looks like diff syntax must not confuse the parser.
#[test]
fn content_resembling_diff_syntax() {
    let t = TestRepo::new();
    let tricky = "diff --git a/x b/x\n@@ -1,2 +1,2 @@\n\\ No newline at end of file\n--- a/x\n+++ b/x\n\n-\n+\n \n";
    t.write("tricky.txt", tricky);
    t.commit_all("tricky");
    let d = t.session("s");
    let changed = tricky.replace("--- a/x", "--- a/y") + "diff --git a/z b/z\n";
    write_in(&d, "tricky.txt", &changed);
    write_in(&d, "second.txt", tricky);
    let cs = t.repo.session_changeset("s", "main", &opts()).unwrap();
    assert_eq!(cs.diff.files.len(), 2);
    let f = cs.diff.file("tricky.txt").unwrap();
    check_hunks(f);
    assert_eq!((f.additions, f.deletions), (2, 1));
    let s = cs.diff.file("second.txt").unwrap();
    check_hunks(s);
    let contents: Vec<&str> = s.hunks[0]
        .lines
        .iter()
        .map(|l| l.content.as_str())
        .collect();
    let expected: Vec<&str> = tricky.lines().collect();
    assert_eq!(contents, expected);
    assert!(s.hunks[0].lines.iter().all(|l| !l.no_newline_at_eof));
}

#[test]
fn truncation_keeps_exact_counts() {
    let t = TestRepo::new();
    let d = t.session("s");
    write_in(&d, "a.txt", numbered(100));
    write_in(&d, "b.txt", "a\nb");
    let o = DiffOptions {
        max_lines_per_file: Some(10),
        ..opts()
    };
    let cs = t.repo.session_changeset("s", "main", &o).unwrap();
    let f = cs.diff.file("a.txt").unwrap();
    assert!(f.truncated);
    assert_eq!(f.additions, 100);
    assert_eq!(f.hunks.iter().map(|h| h.lines.len()).sum::<usize>(), 10);
    assert!(f.hunks[0].lines.iter().all(|l| !l.no_newline_at_eof));
    check_hunks(f);
    let b = cs.diff.file("b.txt").unwrap();
    assert!(!b.truncated);
    assert!(b.hunks[0].lines[1].no_newline_at_eof);
}

#[test]
fn changeset_is_measured_from_the_merge_base() {
    let t = TestRepo::new();
    t.set_user("U", "u@example.com");
    let d = t.session("s");
    let base = t.rev("main");
    t.agent_commit(&d, &[("feature.txt", "f\n")], "agent: feature");
    // The target moves on independently.
    t.write("main-only.txt", "m\n");
    t.commit_all("main moves");
    // Untracked + ignored files in the worktree.
    write_in(&d, ".gitignore", "*.log\n");
    write_in(&d, "debug.log", "noise\n");
    write_in(&d, "wip.txt", "wip\n");

    let cs = t.repo.session_changeset("s", "main", &opts()).unwrap();
    assert_eq!(cs.branch, "driver/s");
    assert_eq!(cs.target, "main");
    assert_eq!(cs.merge_base.as_ref().unwrap().as_str(), base);
    assert_eq!(cs.target_tip.as_str(), t.rev("main"));
    assert_eq!(cs.tip.as_str(), t.rev("driver/s"));
    let paths: Vec<&str> = cs.diff.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec![".gitignore", "feature.txt", "wip.txt"]);
    let summaries: Vec<&str> = cs.commits.iter().map(|c| c.summary.as_str()).collect();
    assert_eq!(
        summaries,
        vec!["agent: feature", "Uncommitted agent changes"]
    );
    assert_eq!(cs.commits[1].author, Identity::driver());
    assert_eq!(cs.commits[0].author.email, "setup@example.com");
    assert_eq!(cs.commits[1].parents, vec![cs.commits[0].oid.clone()]);
    assert!(cs.commits[0].authored_at > 1_600_000_000);

    // JSON round trip.
    let json = serde_json::to_string(&cs).unwrap();
    let back: Changeset = serde_json::from_str(&json).unwrap();
    assert_eq!(back, cs);
}

#[test]
fn diff_sides() {
    let t = TestRepo::new();
    let d = t.session("s");
    write_in(&d, "wip.txt", "wip\n");
    t.git_in(&d, &["add", "wip.txt"]);
    write_in(&d, "untracked.txt", "u\n");
    let tip_before = t.rev("driver/s");
    let status_before = t.status_lines(&d);

    // A session worktree as it is on disk, without committing anything.
    let diff = t
        .repo
        .diff(
            &DiffSide::Rev("main".into()),
            &DiffSide::SessionWorktree("s".into()),
            &opts(),
        )
        .unwrap();
    let paths: Vec<&str> = diff.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["untracked.txt", "wip.txt"]);
    assert_eq!(t.rev("driver/s"), tip_before);
    assert_eq!(t.status_lines(&d), status_before);

    // The checkout, against the empty tree and HEAD.
    t.write("local.txt", "l\n");
    let idx = t.index_bytes();
    let diff = t
        .repo
        .diff(
            &DiffSide::Rev("HEAD".into()),
            &DiffSide::WorkingTree,
            &opts(),
        )
        .unwrap();
    assert_eq!(diff.files.len(), 1);
    assert_eq!(diff.files[0].path, "local.txt");
    assert_eq!(t.index_bytes(), idx, "the index must not change");
    let all = t
        .repo
        .diff(&DiffSide::EmptyTree, &DiffSide::Rev("main".into()), &opts())
        .unwrap();
    assert_eq!(all.files.len(), 1);
    assert_eq!(all.files[0].status, FileStatus::Added);
    assert!(t
        .repo
        .diff(
            &DiffSide::Rev("nope".into()),
            &DiffSide::WorkingTree,
            &opts()
        )
        .is_err());
    assert!(matches!(
        t.repo.diff(
            &DiffSide::Snapshot(SnapshotId::new("x", 1)),
            &DiffSide::WorkingTree,
            &opts()
        ),
        Err(Error::NotFound(_))
    ));

    // diff_trees accepts commits as well as trees.
    let a = t.repo.resolve_commit("main").unwrap();
    let same = t.repo.diff_trees(&a, &a, &opts()).unwrap();
    assert!(same.files.is_empty() && same.additions == 0);
}
