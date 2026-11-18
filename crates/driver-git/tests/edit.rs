//! The user's inline edits during review.

mod common;

use common::*;
use driver_git::*;

fn lines(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn edits_are_one_commit_authored_by_the_user() {
    let t = TestRepo::new();
    t.set_user("Real User", "real@example.com");
    let d = t.session("s");
    t.agent_commit(
        &d,
        &[
            ("crlf.txt", "one\r\ntwo\r\nthree\r\n"),
            ("noeol.txt", "a\nb\nc"),
            ("gone.txt", "bye\n"),
        ],
        "agent",
    );
    let agent_tip = t.rev("driver/s");
    let c = t
        .repo
        .commit_user_edits(
            "s",
            &[
                FileEdit::ReplaceLines {
                    path: "crlf.txt".into(),
                    start_line: 2,
                    old_line_count: 1,
                    new_lines: lines(&["TWO", "two and a half"]),
                    expected_old_lines: Some(lines(&["two"])),
                },
                FileEdit::ReplaceLines {
                    path: "noeol.txt".into(),
                    start_line: 3,
                    old_line_count: 1,
                    new_lines: lines(&["C"]),
                    expected_old_lines: None,
                },
                // Append to a file edited earlier in the same batch.
                FileEdit::ReplaceLines {
                    path: "noeol.txt".into(),
                    start_line: 4,
                    old_line_count: 0,
                    new_lines: lines(&["d"]),
                    expected_old_lines: None,
                },
                FileEdit::ReplaceFile {
                    path: "new dir/ünï.txt".into(),
                    content: "fresh\n".into(),
                },
                FileEdit::DeleteFile {
                    path: "gone.txt".into(),
                },
            ],
            "Review edits",
            None,
        )
        .unwrap()
        .expect("a commit");
    assert_eq!(t.rev("driver/s"), c.as_str());
    assert_eq!(t.rev("driver/s^"), agent_tip);
    assert_eq!(
        t.show("driver/s", "%an <%ae>|%cn <%ce>|%s"),
        "Real User <real@example.com>|Real User <real@example.com>|Review edits"
    );
    assert_eq!(
        std::fs::read(d.join("crlf.txt")).unwrap(),
        b"one\r\nTWO\r\ntwo and a half\r\nthree\r\n"
    );
    assert_eq!(
        std::fs::read_to_string(d.join("noeol.txt")).unwrap(),
        "a\nb\nC\nd"
    );
    assert_eq!(
        std::fs::read_to_string(d.join("new dir/ünï.txt")).unwrap(),
        "fresh\n"
    );
    assert!(!d.join("gone.txt").exists());
    // Committed exactly; the worktree is clean.
    assert!(t.status_lines(&d).is_empty(), "{:?}", t.status_lines(&d));
    assert_eq!(t.git(&["show", "driver/s:noeol.txt"]), "a\nb\nC\nd");
    let files = t.git(&["show", "--name-status", "--format=", "driver/s"]);
    let mut got: Vec<&str> = files.lines().collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            "A\tnew dir/ünï.txt",
            "D\tgone.txt",
            "M\tcrlf.txt",
            "M\tnoeol.txt"
        ]
    );
    // The commit shows up as a separate commit in the changeset.
    let cs = t
        .repo
        .changeset("driver/s", "main", &DiffOptions::default())
        .unwrap();
    assert_eq!(cs.commits.len(), 2);
    assert_eq!(
        cs.commits[1].author,
        Identity::new("Real User", "real@example.com")
    );
}

#[test]
fn explicit_author_and_whole_file_eol_adaptation() {
    let t = TestRepo::new();
    let d = t.session("s");
    t.agent_commit(&d, &[("w.txt", "a\r\nb\r\n")], "agent");
    let who = Identity::new("Explicit Person", "explicit@example.com");
    t.repo
        .commit_user_edits(
            "s",
            &[FileEdit::ReplaceFile {
                path: "w.txt".into(),
                content: "a\nB\n".into(),
            }],
            "edit",
            Some(&who),
        )
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(d.join("w.txt")).unwrap(), b"a\r\nB\r\n");
    assert_eq!(
        t.show("driver/s", "%an <%ae>"),
        "Explicit Person <explicit@example.com>"
    );
    // Explicit CRLF content is kept as given; a no-op edit makes no commit.
    let tip = t.rev("driver/s");
    let none = t
        .repo
        .commit_user_edits(
            "s",
            &[FileEdit::ReplaceFile {
                path: "w.txt".into(),
                content: "a\r\nB\r\n".into(),
            }],
            "noop",
            Some(&who),
        )
        .unwrap();
    assert_eq!(none, None);
    assert_eq!(t.rev("driver/s"), tip);
    assert_eq!(
        t.repo.commit_user_edits("s", &[], "empty", None).unwrap(),
        None
    );
}

#[test]
fn stale_and_invalid_edits_change_nothing() {
    let t = TestRepo::new();
    let d = t.session("s");
    t.agent_commit(&d, &[("f.txt", "1\n2\n3\n")], "agent");
    let tip = t.rev("driver/s");
    type Expect = fn(&Error) -> bool;
    let cases: Vec<(FileEdit, Expect)> = vec![
        (
            FileEdit::ReplaceLines {
                path: "f.txt".into(),
                start_line: 2,
                old_line_count: 1,
                new_lines: lines(&["x"]),
                expected_old_lines: Some(lines(&["not two"])),
            },
            |e| matches!(e, Error::StaleEdit { .. }),
        ),
        (
            FileEdit::ReplaceLines {
                path: "f.txt".into(),
                start_line: 3,
                old_line_count: 5,
                new_lines: vec![],
                expected_old_lines: None,
            },
            |e| matches!(e, Error::StaleEdit { .. }),
        ),
        (
            FileEdit::ReplaceLines {
                path: "missing.txt".into(),
                start_line: 1,
                old_line_count: 0,
                new_lines: lines(&["x"]),
                expected_old_lines: None,
            },
            |e| matches!(e, Error::StaleEdit { .. }),
        ),
        (
            FileEdit::DeleteFile {
                path: "missing.txt".into(),
            },
            |e| matches!(e, Error::StaleEdit { .. }),
        ),
        (
            FileEdit::ReplaceFile {
                path: "../escape.txt".into(),
                content: "x".into(),
            },
            |e| matches!(e, Error::InvalidPath(_)),
        ),
        (
            FileEdit::ReplaceFile {
                path: ".git/config".into(),
                content: "x".into(),
            },
            |e| matches!(e, Error::InvalidPath(_)),
        ),
        (
            FileEdit::ReplaceFile {
                path: "/abs.txt".into(),
                content: "x".into(),
            },
            |e| matches!(e, Error::InvalidPath(_)),
        ),
    ];
    for (edit, ok) in cases {
        // A valid edit first: the batch must be rejected as a whole.
        let batch = [
            FileEdit::ReplaceFile {
                path: "f.txt".into(),
                content: "changed\n".into(),
            },
            edit.clone(),
        ];
        let err = t
            .repo
            .commit_user_edits("s", &batch, "m", None)
            .unwrap_err();
        assert!(ok(&err), "{edit:?} -> {err:?}");
        assert_eq!(
            std::fs::read_to_string(d.join("f.txt")).unwrap(),
            "1\n2\n3\n"
        );
        assert!(t.status_lines(&d).is_empty());
        assert_eq!(t.rev("driver/s"), tip);
    }
    assert!(!t.base.path().join("escape.txt").exists());
}

#[test]
fn requires_a_clean_worktree() {
    let t = TestRepo::new();
    let d = t.session("s");
    write_in(&d, "agent-wip.txt", "uncommitted\n");
    let err = t
        .repo
        .commit_user_edits(
            "s",
            &[FileEdit::ReplaceFile {
                path: "README.md".into(),
                content: "x\n".into(),
            }],
            "m",
            None,
        )
        .unwrap_err();
    match err {
        Error::WorktreeDirty { paths, .. } => assert_eq!(paths, vec!["agent-wip.txt".to_string()]),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(d.join("README.md")).unwrap(),
        "hello\n"
    );
    // After capturing, editing works.
    t.repo
        .capture_worktree("s", "capture", &Identity::driver())
        .unwrap()
        .unwrap();
    t.repo
        .commit_user_edits(
            "s",
            &[FileEdit::ReplaceFile {
                path: "README.md".into(),
                content: "x\n".into(),
            }],
            "m",
            None,
        )
        .unwrap()
        .unwrap();
    assert!(matches!(
        t.repo.commit_user_edits("nosuch", &[], "m", None),
        Err(Error::NotFound(_))
    ));
}
