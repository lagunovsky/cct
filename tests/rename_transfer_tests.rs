//! Workflow tests for `cct rename` and `cct transfer`.
//!
//! Both functions normally read `~/.claude/projects/`. The `*_in` variants in
//! `cct::rename` / `cct::transfer` accept an explicit `projects` directory so
//! these tests can drive everything inside a tempdir.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use cct::archive::{archive_path_for_roots, read_zst};
use cct::path_codec::encode_project_dir;
use cct::rename::{rename_project_in, RenameArgs};
use cct::transfer::{locate_session_arg, locate_session_in, transfer_sessions_in, LocatedSession};

struct WorkspaceFixture {
    _tmp: tempfile::TempDir,
    projects: PathBuf,
    archive: PathBuf,
    work: PathBuf,
}

impl WorkspaceFixture {
    fn new() -> Result<Self> {
        let tmp = tempfile::tempdir()?;
        let projects = tmp.path().join("projects");
        fs::create_dir_all(&projects)?;
        let archive = tmp.path().join("archive");
        let work = tmp.path().join("work");
        fs::create_dir_all(&work)?;
        Ok(Self {
            _tmp: tmp,
            projects,
            archive,
            work,
        })
    }

    /// Materialize a real directory at `<work>/<name>` plus the encoded session dir
    /// `<projects>/<encoded>` containing one .jsonl file with `cwd` set to the
    /// project's absolute path. Returns the absolute project path.
    fn make_project(&self, name: &str, sessions: &[(&str, &str)]) -> Result<PathBuf> {
        let project_abs = self.work.join(name);
        fs::create_dir_all(&project_abs)?;
        let encoded = encode_project_dir(&project_abs.to_string_lossy());
        let sess_dir = self.projects.join(encoded);
        fs::create_dir_all(&sess_dir)?;
        for (sess_id, body) in sessions {
            // Each session gets one jsonl line that mentions the abs project path
            // so we can verify cwd-rewrites end-to-end.
            let line = format!(
                r#"{{"type":"user","cwd":"{}","timestamp":"2026-01-15T12:00:00Z","message":{{"content":"{}"}}}}"#,
                project_abs.display(),
                body.replace('"', "\\\"")
            );
            let file = sess_dir.join(format!("{sess_id}.jsonl"));
            fs::write(&file, format!("{line}\n"))?;
        }
        Ok(project_abs)
    }

    fn session_dir_for(&self, project_abs: &Path) -> PathBuf {
        self.projects
            .join(encode_project_dir(&project_abs.to_string_lossy()))
    }
}

fn read_to_string(path: &Path) -> String {
    fs::read_to_string(path).expect("read")
}

#[test]
fn rename_dry_run_changes_nothing() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let old = fx.make_project("old-name", &[("session-A", "first prompt")])?;
    let new = fx.work.join("new-name");
    let old_sess = fx.session_dir_for(&old);

    rename_project_in(
        RenameArgs {
            old_arg: old.to_string_lossy().into_owned(),
            new_arg: new.to_string_lossy().into_owned(),
            move_dir: false,
            dry_run: true,
        },
        &fx.projects,
        &fx.archive,
    )?;

    assert!(
        old.exists(),
        "dry-run must not touch the project dir: {}",
        old.display()
    );
    assert!(
        old_sess.exists(),
        "dry-run must not move the session dir: {}",
        old_sess.display()
    );
    let body = read_to_string(&old_sess.join("session-A.jsonl"));
    assert!(
        body.contains(&old.to_string_lossy().into_owned()),
        "dry-run must not rewrite cwd"
    );
    Ok(())
}

#[test]
fn rename_moves_sessions_and_rewrites_cwd() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let old = fx.make_project("project-a", &[("session-1", "hi from a")])?;
    let new = fx.work.join("project-b");

    rename_project_in(
        RenameArgs {
            old_arg: old.to_string_lossy().into_owned(),
            new_arg: new.to_string_lossy().into_owned(),
            move_dir: false,
            dry_run: false,
        },
        &fx.projects,
        &fx.archive,
    )?;

    let old_sess = fx.session_dir_for(&old);
    let new_sess = fx.session_dir_for(&new);
    assert!(
        !old_sess.exists(),
        "old session dir should be gone: {}",
        old_sess.display()
    );
    assert!(
        new_sess.exists(),
        "new session dir must exist: {}",
        new_sess.display()
    );

    let body = read_to_string(&new_sess.join("session-1.jsonl"));
    assert!(
        body.contains(&new.to_string_lossy().into_owned()),
        "new cwd missing in jsonl: {body}"
    );
    assert!(
        !body.contains(&old.to_string_lossy().into_owned()),
        "old cwd must be rewritten away: {body}"
    );
    // --move-dir was false so the on-disk project stays put.
    assert!(old.exists());
    assert!(!new.exists());
    Ok(())
}

#[test]
fn rename_cleans_dot_and_parent_components_without_resolving_symlinks() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let old = fx.make_project("project-dot", &[("session-dot", "hi")])?;
    let new = fx.work.join("renamed-dot");

    rename_project_in(
        RenameArgs {
            old_arg: old.join(".").to_string_lossy().into_owned(),
            new_arg: old
                .join("..")
                .join("renamed-dot")
                .to_string_lossy()
                .into_owned(),
            move_dir: false,
            dry_run: false,
        },
        &fx.projects,
        &fx.archive,
    )?;

    let new_sess = fx.session_dir_for(&new);
    assert!(new_sess.join("session-dot.jsonl").exists());
    let body = read_to_string(&new_sess.join("session-dot.jsonl"));
    assert!(body.contains(&new.to_string_lossy().into_owned()));
    assert!(!body.contains("/../"));
    Ok(())
}

#[test]
fn rename_with_move_dir_renames_project_dir_too() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let old = fx.make_project("alpha", &[("session-x", "hello alpha")])?;
    let new = fx.work.join("beta");

    rename_project_in(
        RenameArgs {
            old_arg: old.to_string_lossy().into_owned(),
            new_arg: new.to_string_lossy().into_owned(),
            move_dir: true,
            dry_run: false,
        },
        &fx.projects,
        &fx.archive,
    )?;

    assert!(!old.exists(), "old dir should be moved away");
    assert!(new.exists(), "new dir must exist");
    assert!(fx.session_dir_for(&new).exists());
    Ok(())
}

#[test]
fn rename_does_not_touch_sibling_paths_sharing_a_prefix() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let old = fx.make_project("proj", &[("session-p", "main project")])?;
    let sibling = fx.work.join("proj2");
    let sibling_str = sibling.to_string_lossy().into_owned();
    let new = fx.work.join("renamed");

    // The session log also references the sibling project `proj2` and a path
    // INSIDE the renamed project; only the latter may be rewritten.
    let old_sess = fx.session_dir_for(&old);
    let file = old_sess.join("session-p.jsonl");
    let mut content = read_to_string(&file);
    content.push_str(&format!(
        r#"{{"type":"user","cwd":"{sibling_str}","message":{{"content":"see {inner}"}}}}"#,
        inner = old.join("src/main.rs").display()
    ));
    content.push('\n');
    fs::write(&file, content)?;

    rename_project_in(
        RenameArgs {
            old_arg: old.to_string_lossy().into_owned(),
            new_arg: new.to_string_lossy().into_owned(),
            move_dir: false,
            dry_run: false,
        },
        &fx.projects,
        &fx.archive,
    )?;

    let body = read_to_string(&fx.session_dir_for(&new).join("session-p.jsonl"));
    assert!(
        body.contains(&sibling_str),
        "sibling path proj2 must stay untouched: {body}"
    );
    assert!(
        body.contains(&new.join("src/main.rs").to_string_lossy().into_owned()),
        "path inside the project must be rewritten: {body}"
    );
    Ok(())
}

#[test]
fn rename_refuses_when_target_session_dir_exists() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let a = fx.make_project("a", &[("s1", "x")])?;
    let b = fx.make_project("b", &[("s2", "y")])?;

    let res = rename_project_in(
        RenameArgs {
            old_arg: a.to_string_lossy().into_owned(),
            new_arg: b.to_string_lossy().into_owned(),
            move_dir: false,
            dry_run: false,
        },
        &fx.projects,
        &fx.archive,
    );
    assert!(res.is_err(), "rename into existing target must fail");
    // Both still exist
    assert!(fx.session_dir_for(&a).exists());
    assert!(fx.session_dir_for(&b).exists());
    Ok(())
}

fn archive_file(fx: &WorkspaceFixture, live: &Path, mtime: std::time::SystemTime) -> Result<()> {
    let zst = archive_path_for_roots(live, &fx.projects, &fx.archive).unwrap();
    fs::create_dir_all(zst.parent().unwrap())?;
    fs::write(&zst, zstd::encode_all(&fs::read(live)?[..], 3)?)?;
    fs::File::options().write(true).open(&zst)?.set_modified(mtime)?;
    fs::remove_file(live)?;
    Ok(())
}

fn rename_args(old: &Path, new: &Path, move_dir: bool, dry_run: bool) -> RenameArgs {
    RenameArgs {
        old_arg: old.to_string_lossy().into_owned(),
        new_arg: new.to_string_lossy().into_owned(),
        move_dir,
        dry_run,
    }
}

#[test]
fn rename_moves_archived_sessions_and_rewrites_cwd() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let old = fx.make_project("app", &[("live", "a"), ("cold", "b")])?;
    let new = fx.work.join("renamed");
    let sess = fx.session_dir_for(&old);
    let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let tool = sess.join("cold/tool-results/t.txt");
    fs::create_dir_all(tool.parent().unwrap())?;
    fs::write(&tool, format!("{0}/src {0}2", old.display()))?;
    archive_file(&fx, &tool, mtime)?;
    archive_file(&fx, &sess.join("cold.jsonl"), mtime)?;
    let old_archive = fx.archive.join(encode_project_dir(&old.to_string_lossy()));
    let new_archive = fx.archive.join(encode_project_dir(&new.to_string_lossy()));

    rename_project_in(rename_args(&old, &new, true, true), &fx.projects, &fx.archive)?;
    assert!(old_archive.exists() && !new_archive.exists(), "dry run");

    rename_project_in(rename_args(&old, &new, true, false), &fx.projects, &fx.archive)?;
    assert!(!old_archive.exists());
    assert!(fx.session_dir_for(&new).join("live.jsonl").exists());
    let log = new_archive.join("cold.jsonl.zst");
    let body = String::from_utf8(read_zst(&log)?)?;
    assert!(body.contains(&format!("\"cwd\":\"{}\"", new.display())), "{body}");
    assert_eq!(fs::metadata(&log)?.modified()?, mtime, "mtime is the last activity");
    assert_eq!(
        String::from_utf8(read_zst(&new_archive.join("cold/tool-results/t.txt.zst"))?)?,
        format!("{}/src {}2", new.display(), old.display())
    );
    Ok(())
}

#[test]
fn rename_works_when_every_session_is_archived() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let old = fx.make_project("app", &[("cold", "b")])?;
    let new = fx.work.join("renamed");
    let sess = fx.session_dir_for(&old);
    archive_file(&fx, &sess.join("cold.jsonl"), std::time::SystemTime::now())?;
    fs::remove_dir(&sess)?;

    rename_project_in(rename_args(&old, &new, true, false), &fx.projects, &fx.archive)?;
    assert!(new.exists() && !old.exists());
    let new_archive = fx.archive.join(encode_project_dir(&new.to_string_lossy()));
    assert!(new_archive.join("cold.jsonl.zst").exists());
    Ok(())
}

#[test]
fn rename_refuses_when_target_has_archived_sessions() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let old = fx.make_project("app", &[("live", "a"), ("cold", "b")])?;
    let new = fx.work.join("renamed");
    let sess = fx.session_dir_for(&old);
    archive_file(&fx, &sess.join("cold.jsonl"), std::time::SystemTime::now())?;
    fs::create_dir_all(fx.archive.join(encode_project_dir(&new.to_string_lossy())))?;

    let res = rename_project_in(rename_args(&old, &new, true, false), &fx.projects, &fx.archive);
    assert!(res.is_err());
    assert!(old.exists() && sess.join("live.jsonl").exists(), "nothing moved");
    Ok(())
}

#[test]
fn search_finds_archived_sessions_after_rename() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let home = fs::canonicalize(tmp.path())?;
    let (old, new) = (home.join("app"), home.join("renamed"));
    fs::create_dir_all(&old)?;
    let sess = home.join(".claude/projects").join(encode_project_dir(&old.to_string_lossy()));
    fs::create_dir_all(&sess)?;
    for (id, word) in [("live-1", "walrus"), ("cold-1", "narwhal")] {
        let ts = if id == "cold-1" { "2020-01-15T12:00:00Z".to_string() } else { chrono::Utc::now().to_rfc3339() };
        fs::write(
            sess.join(format!("{id}.jsonl")),
            format!(
                "{{\"type\":\"user\",\"cwd\":\"{}\",\"timestamp\":\"{ts}\",\"message\":{{\"role\":\"user\",\"content\":\"about the {word}\"}}}}\n",
                old.display()
            ),
        )?;
    }
    let cct = |args: &[&str]| -> Result<String> {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_cct"))
            .args(args)
            .env("HOME", &home)
            .current_dir(&home)
            .output()?;
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        Ok(String::from_utf8(out.stdout)?)
    };
    let (old_s, new_s) = (old.to_string_lossy(), new.to_string_lossy());
    assert!(cct(&["search", "--json", "-g", "narwhal"])?.contains("cold-1"));
    cct(&["archive", "--older-than", "90d", "-y"])?;
    assert!(!sess.join("cold-1.jsonl").exists() && sess.join("live-1.jsonl").exists());

    cct(&["rename", &old_s, &new_s])?;
    assert!(cct(&["search", "--json", "-p", &new_s, "narwhal"])?.contains("cold-1"));
    for _ in 0..2 {
        let found = cct(&["search", "--json", "-g", "narwhal"])?;
        assert_eq!(found.lines().count(), 1, "{found}");
        assert!(found.contains("renamed"), "{found}");
    }
    assert!(cct(&["search", "--json", "-p", &new_s, "walrus"])?.contains("live-1"));
    Ok(())
}

#[test]
fn transfer_relocates_jsonl_and_rewrites_cwd() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let src = fx.make_project(
        "src",
        &[("aaaa1111", "moved prompt"), ("bbbb2222", "stays")],
    )?;
    let dst = fx.work.join("dst");
    fs::create_dir_all(&dst)?;

    transfer_sessions_in(&["aaaa1111".to_string()], &src, &dst, false, &fx.projects)?;

    let src_sess = fx.session_dir_for(&src);
    let dst_sess = fx.session_dir_for(&dst);
    assert!(!src_sess.join("aaaa1111.jsonl").exists());
    assert!(dst_sess.join("aaaa1111.jsonl").exists());
    assert!(
        src_sess.join("bbbb2222.jsonl").exists(),
        "untouched session must stay"
    );

    let moved = read_to_string(&dst_sess.join("aaaa1111.jsonl"));
    assert!(
        moved.contains(&dst.to_string_lossy().into_owned()),
        "cwd must be rewritten to dst: {moved}"
    );
    assert!(
        !moved.contains(&src.to_string_lossy().into_owned()),
        "old cwd must be gone: {moved}"
    );
    Ok(())
}

#[test]
fn transfer_resolves_session_by_title() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let src = fx.make_project("srctitle", &[("dddd4444", "named session")])?;
    let dst = fx.work.join("dsttitle");
    fs::create_dir_all(&dst)?;

    // Append a `/rename` custom-title record to the session log.
    let src_sess = fx.session_dir_for(&src);
    let file = src_sess.join("dddd4444.jsonl");
    let mut content = read_to_string(&file);
    content.push_str(r#"{"type":"custom-title","customTitle":"my-cool-name","sessionId":"dddd4444"}"#);
    content.push('\n');
    fs::write(&file, content)?;

    // Transfer by the human name rather than the id.
    transfer_sessions_in(&["my-cool-name".to_string()], &src, &dst, false, &fx.projects)?;

    let dst_sess = fx.session_dir_for(&dst);
    assert!(
        dst_sess.join("dddd4444.jsonl").exists(),
        "session should move when resolved by title"
    );
    assert!(!src_sess.join("dddd4444.jsonl").exists());
    Ok(())
}

#[test]
fn transfer_resolves_title_containing_comma() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let src = fx.make_project("srccomma", &[("eeee5555", "comma titled")])?;
    let dst = fx.work.join("dstcomma");
    fs::create_dir_all(&dst)?;

    let src_sess = fx.session_dir_for(&src);
    let file = src_sess.join("eeee5555.jsonl");
    let mut content = read_to_string(&file);
    content.push_str(
        r#"{"type":"custom-title","customTitle":"fix auth, cleanup","sessionId":"eeee5555"}"#,
    );
    content.push('\n');
    fs::write(&file, content)?;

    transfer_sessions_in(
        &["fix auth, cleanup".to_string()],
        &src,
        &dst,
        false,
        &fx.projects,
    )?;

    assert!(fx
        .session_dir_for(&dst)
        .join("eeee5555.jsonl")
        .exists());
    Ok(())
}

#[test]
fn transfer_duplicate_refs_to_same_session_succeed_once() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let src = fx.make_project("srcdup", &[("ffff6666", "dup refs")])?;
    let dst = fx.work.join("dstdup");
    fs::create_dir_all(&dst)?;

    // Two prefixes of the same id must not produce a phantom failure.
    transfer_sessions_in(
        &["ffff".to_string(), "ffff66".to_string()],
        &src,
        &dst,
        false,
        &fx.projects,
    )?;

    assert!(fx
        .session_dir_for(&dst)
        .join("ffff6666.jsonl")
        .exists());
    Ok(())
}

#[test]
fn transfer_carries_subdirs_and_rewrites_their_files() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let src = fx.make_project("src2", &[("ccc33333", "with subdir")])?;
    let dst = fx.work.join("dst2");
    fs::create_dir_all(&dst)?;

    let src_sess = fx.session_dir_for(&src);
    let subdir = src_sess.join("ccc33333").join("tool-results");
    fs::create_dir_all(&subdir)?;
    let tool_payload = format!(
        "log line referring to old cwd {}\nsecond line\n",
        src.display()
    );
    fs::write(subdir.join("trace.log"), &tool_payload)?;

    transfer_sessions_in(&["ccc33333".to_string()], &src, &dst, false, &fx.projects)?;

    let dst_sess = fx.session_dir_for(&dst);
    let new_log = dst_sess
        .join("ccc33333")
        .join("tool-results")
        .join("trace.log");
    assert!(
        new_log.exists(),
        "subdir must follow: {}",
        new_log.display()
    );
    let body = read_to_string(&new_log);
    assert!(
        body.contains(&dst.to_string_lossy().into_owned()),
        "subdir file must have rewritten cwd: {body}"
    );
    assert!(
        !body.contains(&src.to_string_lossy().into_owned()),
        "old cwd in subdir file must be gone: {body}"
    );
    Ok(())
}

#[test]
fn transfer_dry_run_changes_nothing() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let src = fx.make_project("dryrun-src", &[("ddd44444", "dry run target")])?;
    let dst = fx.work.join("dryrun-dst");
    fs::create_dir_all(&dst)?;

    transfer_sessions_in(&["ddd44444".to_string()], &src, &dst, true, &fx.projects)?;

    let src_sess = fx.session_dir_for(&src);
    let dst_sess = fx.session_dir_for(&dst);
    assert!(
        src_sess.join("ddd44444.jsonl").exists(),
        "src jsonl must remain"
    );
    assert!(
        !dst_sess.exists(),
        "dst session dir must not be created on dry-run"
    );
    Ok(())
}

#[test]
fn transfer_into_same_project_is_an_error() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let p = fx.make_project("same", &[("eee55555", "x")])?;

    let res = transfer_sessions_in(
        &["eee55555".to_string()],
        &p,
        &p.join("."),
        false,
        &fx.projects,
    );
    assert!(res.is_err(), "src == dst must fail");
    Ok(())
}

fn no_titles(_: &str) -> Vec<PathBuf> {
    Vec::new()
}

fn add_title(fx: &WorkspaceFixture, project: &Path, id: &str, title: &str) -> PathBuf {
    let file = fx.session_dir_for(project).join(format!("{id}.jsonl"));
    let mut content = read_to_string(&file);
    content.push_str(&format!(
        r#"{{"type":"custom-title","customTitle":"{title}","sessionId":"{id}"}}"#
    ));
    content.push('\n');
    fs::write(&file, content).unwrap();
    file
}

#[test]
fn locate_finds_an_id_in_any_project() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let a = fx.make_project("loc-a", &[("aaaa1111", "x")])?;
    let b = fx.make_project("loc-b", &[("bbbb2222", "y"), ("bbbb3333", "z")])?;

    let found = locate_session_in(&fx.projects, None, "aaaa1111", &no_titles)?;
    assert_eq!(found, LocatedSession { project: a, id: "aaaa1111".into() });
    // The project path comes from the session's cwd, not from decoding the
    // lossy directory name.
    let found = locate_session_in(&fx.projects, None, "bbbb3", &no_titles)?;
    assert_eq!(found, LocatedSession { project: b.clone(), id: "bbbb3333".into() });

    let err = locate_session_in(&fx.projects, None, "bbbb", &no_titles).unwrap_err();
    assert!(err.to_string().contains("ambiguous"), "{err}");
    assert!(locate_session_in(&fx.projects, None, "../loc-b", &no_titles).is_err());

    let both = locate_session_arg(&fx.projects, None, "aaaa1111,bbbb2222", &no_titles)?;
    assert_eq!(both.len(), 2);
    assert_eq!(both[1].project, b);
    Ok(())
}

#[test]
fn locate_finds_a_title_in_cwd_then_everywhere_and_asks_when_shared() -> Result<()> {
    let fx = WorkspaceFixture::new()?;
    let a = fx.make_project("title-a", &[("aaaa1111", "x")])?;
    let b = fx.make_project("title-b", &[("bbbb2222", "y")])?;
    let a_file = add_title(&fx, &a, "aaaa1111", "shared-name");
    let b_file = add_title(&fx, &b, "bbbb2222", "shared-name");
    add_title(&fx, &b, "bbbb2222", "only-in-b");

    // cwd's project settles a title shared with other projects.
    let found = locate_session_in(&fx.projects, Some(&a), "shared-name", &no_titles)?;
    assert_eq!(found.id, "aaaa1111");

    // Outside its project a title is looked up everywhere; the file's last
    // rename wins over a stale catalog entry.
    let catalog = |t: &str| -> Vec<PathBuf> {
        match t {
            "shared-name" => vec![a_file.clone(), b_file.clone()],
            "only-in-b" => vec![b_file.clone()],
            _ => Vec::new(),
        }
    };
    let elsewhere = fx.work.join("elsewhere");
    let found = locate_session_in(&fx.projects, Some(&elsewhere), "only-in-b", &catalog)?;
    assert_eq!(found, LocatedSession { project: b, id: "bbbb2222".into() });
    let found = locate_session_in(&fx.projects, Some(&elsewhere), "shared-name", &catalog)?;
    assert_eq!(found.id, "aaaa1111", "b was renamed again, so only a still holds the name");

    add_title(&fx, &a, "aaaa1111", "twice");
    add_title(&fx, &fx.work.join("title-b"), "bbbb2222", "twice");
    let twice = |t: &str| -> Vec<PathBuf> {
        if t == "twice" { vec![a_file.clone(), b_file.clone()] } else { Vec::new() }
    };
    let err = locate_session_in(&fx.projects, Some(&elsewhere), "twice", &twice).unwrap_err();
    assert!(err.to_string().contains("--from"), "{err}");
    Ok(())
}
