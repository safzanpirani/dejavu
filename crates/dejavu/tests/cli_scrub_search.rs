//! Search must follow the live transcript, not its pre-scrub index or backup.
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

struct Store(PathBuf);
impl Store {
    fn new(kind: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("dejavu-scrub-search-{}-{kind}", std::process::id()));
        fs::create_dir_all(root.join(".claude/projects/demo")).unwrap();
        Self(root)
    }
    fn run(&self, args: &[&str]) -> Value {
        self.run_with_db(args, &self.0.join("./oc.db"))
    }
    fn run_with_db(&self, args: &[&str], db: &Path) -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_dejavu"))
            .env("HOME", &self.0)
            .env("CLAUDE_CONFIG_DIR", self.0.join(".claude"))
            .env("CODEX_HOME", self.0.join(".codex"))
            .env("HERMES_HOME", self.0.join(".hermes"))
            .env("OPENCODE_DB", db)
            .env("DEJAVU_INDEX_PATH", self.0.join("index.db"))
            .env("DEJAVU_NO_UPDATE_CHECK", "1")
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn hits(&self, term: &str, source: &str, flags: &[&str]) -> Vec<Value> {
        let mut args = vec!["search", term, "-s", source];
        args.extend(flags);
        self.run(&args)["matches"].as_array().unwrap().clone()
    }
    fn check_scrub(&self, locator: &str, source: &str) {
        assert_eq!(self.hits("oldmarker", source, &[]).len(), 1);
        let result = self.run(&[
            "scrub",
            locator,
            "--pattern",
            "oldmarker",
            "--placeholder",
            "newreplacementmarker",
        ]);
        assert!(Path::new(result["backup"].as_str().unwrap()).is_file());
        for flags in [&[][..], &["--tools"], &["--no-index"]] {
            assert!(self.hits("oldmarker", source, flags).is_empty());
            let hits = self.hits("newreplacementmarker", source, flags);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0]["count"], 1);
        }
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn scrub_reindexes_jsonl_with_unchanged_head_and_larger_replacement() {
    let store = Store::new("claude");
    let path = store.0.join(".claude/projects/demo/session.jsonl");
    let first =
        json!({"uuid":"a","type":"user","message":{"role":"user","content":"x".repeat(5000)}});
    let last = json!({"uuid":"b","parentUuid":"a","type":"assistant","message":{"role":"assistant","content":"oldmarker"}});
    fs::write(&path, format!("{first}\n{last}\n")).unwrap();
    store.check_scrub(path.to_str().unwrap(), "claude");
}

#[cfg(unix)]
#[test]
fn scrub_through_symlinked_parent_purges_real_path_before_search() {
    let s = Store::new("alias-parent");
    let projects = s.0.join(".claude/projects");
    std::os::unix::fs::symlink(projects.join("demo"), projects.join("alias")).unwrap();
    let path = projects.join("demo/test.jsonl");
    let head =
        json!({"uuid":"a","type":"user","message":{"role":"user","content":"x".repeat(5000)}});
    let row = json!({"uuid":"b","parentUuid":"a","type":"assistant","message":{"role":"assistant","content":"oldmarker"}});
    fs::write(&path, format!("{head}\n{row}\n")).unwrap();
    assert_eq!(s.hits("oldmarker", "claude", &[]).len(), 1);
    let alias = projects.join("alias/test.jsonl");
    s.run(&[
        "scrub",
        alias.to_str().unwrap(),
        "--pattern",
        "oldmarker",
        "--placeholder",
        "replacementmarker",
    ]);
    let cache = Connection::open(s.0.join("index.db")).unwrap();
    assert_eq!(
        cache
            .query_row(
                "SELECT count(*) FROM message_rows WHERE text LIKE '%oldmarker%'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert_eq!(
        cache
            .query_row(
                "SELECT count(*) FROM files WHERE path=?",
                [path.to_str().unwrap()],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert!(s.hits("oldmarker", "claude", &[]).is_empty());
    assert_eq!(s.hits("replacementmarker", "claude", &[]).len(), 1);
}

#[test]
fn scrub_reindexes_opencode_even_with_unchanged_cursors() {
    for version in ["legacy", "v2"] {
        let store = Store::new(version);
        let path = store.0.join("oc.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(if version == "v2" { r#"
            CREATE TABLE session_v2(id TEXT PRIMARY KEY,directory TEXT,title TEXT,time_updated INTEGER);
            CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,seq INTEGER,time_created INTEGER,time_updated INTEGER,data TEXT);
            INSERT INTO session_v2 VALUES('ses','/work','title',1);
            INSERT INTO session_message VALUES('msg','ses','user',1,1,1,'{"text":"oldmarker"}');"#
        } else { r#"
            CREATE TABLE session(id TEXT PRIMARY KEY,directory TEXT,title TEXT,time_updated INTEGER);
            CREATE TABLE message(id TEXT PRIMARY KEY,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
            CREATE TABLE part(id TEXT PRIMARY KEY,session_id TEXT,message_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
            INSERT INTO session VALUES('ses','/work','title',1);
            INSERT INTO message VALUES('msg','ses',1,1,'{"role":"user"}');
            INSERT INTO part VALUES('prt','ses','msg',1,1,'{"type":"text","text":"oldmarker"}');"# }).unwrap();
        drop(db);
        let search = |term| store.run_with_db(&["search", term, "-s", "opencode"], &path);
        let found = search("oldmarker")["matches"].as_array().unwrap().clone();
        assert_eq!(found.len(), 1);
        // Scrub the locator search prints, so a Windows path is encoded the
        // way users receive it (`opencode:///C:%5C...`).
        let locator = found[0]["path"].as_str().unwrap();
        assert!(locator.ends_with("oc.db#ses"), "{locator}");
        store.check_scrub(locator, "opencode");
        assert!(
            search("oldmarker")["matches"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(search("newreplacementmarker")["matches"][0]["count"], 1);
    }
}

#[test]
fn index_status_distinguishes_a_corrupt_database_from_no_index() {
    let store = Store::new("broken-index");
    let path = store.0.join("index.db");
    assert_eq!(store.run(&["index", "status"])["exists"], false);
    fs::write(&path, b"damaged database contents").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_dejavu"))
        .env("HOME", &store.0)
        .env("DEJAVU_INDEX_PATH", &path)
        .env("DEJAVU_NO_UPDATE_CHECK", "1")
        .args(["index", "status", "--json"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a database"));
    assert_eq!(fs::read(path).unwrap(), b"damaged database contents");
}

#[test]
fn unreadable_transcript_store_is_not_reported_as_searched() {
    let store = Store::new("bad-hermes");
    let dir = store.0.join(".hermes");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("state.db"), "not a database").unwrap();
    for args in [
        ["search", "needle", "-s", "hermes", "--tools"],
        ["find", "needle", "-s", "hermes", "--no-index"],
    ] {
        let result = store.run(&args);
        assert_eq!(result["sources"], json!([]), "{args:?}");
        assert_eq!(result["skippedStores"][0]["source"], "hermes");
        assert!(
            result["skippedStores"][0]["error"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
    }
}

#[test]
fn long_codex_session_header_keeps_project_in_tool_search() {
    let store = Store::new("long-header");
    let root = store.0.join(".codex/sessions");
    fs::create_dir_all(&root).unwrap();
    let header = json!({"type":"session_meta","payload":{"cwd":"/work/big-project",
        "base_instructions":{"text":"x".repeat(150_000)}}});
    let event = json!({"type":"response_item","payload":{"type":"function_call",
        "name":"read","arguments":"{\"path\":\"needle.txt\"}","call_id":"call1"}});
    fs::write(root.join("session.jsonl"), format!("{header}\n{event}\n")).unwrap();
    let hits = store.hits("needle.txt", "codex", &["--tools", "-p", "big-project"]);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["project"], "/work/big-project");
}

#[test]
fn tool_search_limits_visible_snippets_not_raw_lines_or_files() {
    let store = Store::new("snippets");
    let dir = store.0.join(".claude/projects/demo");
    let hidden = json!({"type":"api-request-blob","message":{"role":"user","content":"needle"}});
    let visible = json!({"type":"user","message":{"role":"user","content":"needle"}});
    let prefix = format!("{hidden}\n").repeat(21);
    for i in 0..5 {
        fs::write(
            dir.join(format!("hidden{i}.jsonl")),
            format!("{prefix}{prefix}"),
        )
        .unwrap();
    }
    fs::write(dir.join("found.jsonl"), format!("{prefix}{visible}\n")).unwrap();
    for snippets in ["1", "2", "3"] {
        let hits = store.hits(
            "needle",
            "claude",
            &["--tools", "--snippets", snippets, "-n", "1"],
        );
        assert_eq!(hits.len(), 1);
        assert!(hits[0]["path"].as_str().unwrap().ends_with("found.jsonl"));
        assert_eq!(hits[0]["count"], 22);
    }
}

#[test]
fn tool_search_since_counts_and_ranks_only_in_range_lines() {
    let store = Store::new("tool-since");
    let dir = store.0.join(".claude/projects/demo");
    let line = |date| {
        format!(
            "{}\n",
            json!({"type":"assistant","timestamp":date,
        "message":{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"Read",
            "input":{"path":"needle"}}]}})
        )
    };
    let old = line("2025-01-01T00:00:00Z");
    let recent = line("2026-01-01T00:00:00Z");
    for i in 0..5 {
        fs::write(dir.join(format!("old{i}.jsonl")), old.repeat(8) + &recent).unwrap();
    }
    let best = dir.join("best.jsonl");
    fs::write(&best, recent.repeat(2)).unwrap();
    // A restored transcript's mtime need not agree with its messages.
    fs::File::options()
        .write(true)
        .open(&best)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(86400))
        .unwrap();
    for limit in ["1", "10"] {
        let hits = store.hits(
            "needle",
            "claude",
            &[
                "--tools",
                "--since",
                "2025-12-01",
                "--snippets",
                "1",
                "-n",
                limit,
            ],
        );
        assert_eq!(hits[0]["count"], 2);
        assert!(hits[0]["path"].as_str().unwrap().ends_with("best.jsonl"));
        if limit == "10" {
            assert_eq!(hits.len(), 6);
            assert!(hits[1..].iter().all(|hit| hit["count"] == 1));
        }
    }
}

#[test]
fn two_unicode_scalars_do_not_require_an_fts_trigram() {
    let store = Store::new("unicode");
    let path = store.0.join(".claude/projects/demo/unicode.jsonl");
    fs::write(
        &path,
        json!({"type":"user","message":{"role":"user","content":"😀a"}}).to_string(),
    )
    .unwrap();
    for flags in [&[][..], &["--no-index"]] {
        let hits = store.hits("😀a", "claude", flags);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["count"], 1);
    }
}

#[test]
fn direct_search_project_and_ranking_date_do_not_depend_on_snippet_count() {
    let s = Store::new("snippet-metadata");
    let dir = s.0.join(".claude/projects/demo");
    let row = json!({"type":"user","message":{"role":"user","content":"needle"}});
    for (name, date) in [("a", "2025-01-01"), ("b", "2026-01-01")] {
        let mut dated = row.clone();
        dated["cwd"] = json!("/work/actual");
        dated["timestamp"] = json!(date);
        fs::write(
            dir.join(format!("{name}.jsonl")),
            format!("{row}\n{dated}\n"),
        )
        .unwrap();
    }
    for snippets in ["1", "2", "3"] {
        let hits = s.hits(
            "needle",
            "claude",
            &[
                "--no-index",
                "-p",
                "actual",
                "-n",
                "1",
                "--snippets",
                snippets,
            ],
        );
        assert_eq!(hits.len(), 1);
        assert!(hits[0]["path"].as_str().unwrap().ends_with("b.jsonl"));
        assert_eq!(hits[0]["date"], "2026-01-01");
        assert_eq!(hits[0]["project"], "/work/actual");
    }
}
