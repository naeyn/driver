//! Committing applied files in the checkout and updating session branches.

mod common;

use common::*;
use driver_git::*;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

#[test]
fn commits_only_the_named_paths_and_keeps_other_staging() {
    let t = TestRepo::new();
    t.set_user("Real User", "real@example.com");
    t.write("old.md", "old\n");
    t.write(".gitignore", "secret/\n");
    t.commit_all("setup");
    let before = t.rev("HEAD");
    // Unrelated user work: one staged file, one unstaged change.
    t.write("staged.txt", "mine\n");
    t.git(&["add", "staged.txt"]);
    t.write("README.md", "hello, edited\n");
    // What the proposal wrote: a new file in a directory, a change, a removal, an ignored file.
    t.write(".claude/skills/x/SKILL.md", "skill\n");
    t.write("CLAUDE.md", "rules\n");
    std::fs::remove_file(t.path("old.md")).unwrap();
    t.write("secret/key.txt", "k\n");
    let me = t.repo.user_identity();
    let c = t
        .repo
        .commit_paths(
            &s(&[".claude/skills/x", "CLAUDE.md", "old.md", "secret/key.txt", "never/was.txt"]),
            "Driver: apply proposal \"x\"",
            &me,
        )
        .unwrap()
        .expect("a commit");
    assert_eq!(c.branch, "main");
    assert_eq!(c.files, s(&[".claude/skills/x/SKILL.md", "CLAUDE.md", "old.md"]));
    assert_eq!(t.rev("HEAD"), c.commit.to_string());
    assert_eq!(t.rev("HEAD^"), before);
    assert_eq!(t.show("HEAD", "%an <%ae>|%s"), "Real User <real@example.com>|Driver: apply proposal \"x\"");
    let names = t.git(&["show", "--name-only", "--format=", "HEAD"]);
    let mut names: Vec<&str> = names.lines().collect();
    names.sort();
    assert_eq!(names, vec![".claude/skills/x/SKILL.md", "CLAUDE.md", "old.md"]);
    // The committed paths are clean; the user's own work is as it was.
    assert_eq!(
        t.status_lines(&t.root),
        vec![" M README.md".to_string(), "A  staged.txt".to_string()]
    );
}

#[test]
fn nothing_to_commit_and_detached_head() {
    let t = TestRepo::new();
    let me = t.repo.user_identity();
    assert_eq!(t.repo.commit_paths(&s(&["README.md"]), "m", &me).unwrap(), None);
    assert_eq!(t.repo.commit_paths(&s(&["missing.txt"]), "m", &me).unwrap(), None);
    let head = t.rev("HEAD");
    t.git(&["checkout", "-q", "--detach", &head]);
    t.write("README.md", "x\n");
    let err = t.repo.commit_paths(&s(&["README.md"]), "m", &me).unwrap_err();
    assert!(matches!(err, Error::DetachedHead), "{err:?}");
}

#[test]
fn session_branch_fast_forwards_merges_or_reports_conflicts() {
    let t = TestRepo::new();
    let me = Identity::driver();
    // No own commits: fast-forward.
    let a = t.session("a");
    t.write("CLAUDE.md", "rules\n");
    let tip = t.commit_all("proposal");
    assert_eq!(
        t.repo.update_session_branch("a", "main", "merge", &me).unwrap(),
        BranchUpdate::Updated(Oid::parse(&tip).unwrap())
    );
    assert_eq!(t.git_in(&a, &["rev-parse", "HEAD"]), tip);
    assert_eq!(std::fs::read_to_string(a.join("CLAUDE.md")).unwrap(), "rules\n");
    assert_eq!(t.repo.update_session_branch("a", "main", "merge", &me).unwrap(), BranchUpdate::UpToDate);

    // Own commits: a merge commit with both parents.
    let b = t.session("b");
    let own = t.agent_commit(&b, &[("work.txt", "w\n")], "agent");
    t.write("CLAUDE.md", "rules 2\n");
    let tip2 = t.commit_all("proposal 2");
    let BranchUpdate::Updated(m) = t.repo.update_session_branch("b", "main", "Merge main", &me).unwrap() else {
        panic!("expected an update")
    };
    assert_eq!(t.git_in(&b, &["rev-parse", "HEAD"]), m.to_string());
    assert_eq!(t.git(&["rev-parse", &format!("{m}^1")]), own);
    assert_eq!(t.git(&["rev-parse", &format!("{m}^2")]), tip2);
    assert_eq!(std::fs::read_to_string(b.join("CLAUDE.md")).unwrap(), "rules 2\n");
    assert!(t.status_lines(&b).is_empty());

    // A conflict changes nothing.
    let c = t.session("c");
    let own_c = t.agent_commit(&c, &[("CLAUDE.md", "session rules\n")], "agent");
    t.write("CLAUDE.md", "rules 3\n");
    t.commit_all("proposal 3");
    assert_eq!(
        t.repo.update_session_branch("c", "main", "merge", &me).unwrap(),
        BranchUpdate::Conflicts(s(&["CLAUDE.md"]))
    );
    assert_eq!(t.git_in(&c, &["rev-parse", "HEAD"]), own_c);
    assert!(t.status_lines(&c).is_empty());

    // A dirty worktree is refused.
    write_in(&a, "wip.txt", "x\n");
    let err = t.repo.update_session_branch("a", "main", "merge", &me).unwrap_err();
    assert!(matches!(err, Error::WorktreeDirty { .. }), "{err:?}");
}
