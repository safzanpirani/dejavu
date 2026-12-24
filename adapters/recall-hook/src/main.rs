//! `UserPromptSubmit` adapter: prints bounded project memory and transcript
//! pointers for the prompt in the JSON payload on stdin.
//!
//! Contract:
//! - Fail open. Bad input, a missing binary, a timeout or invalid JSON yields no
//!   context, and the exit code is always 0.
//! - Never writes memory.
//! - Output and run time are bounded.
//! - Stateless: repeated prompts may repeat context.

use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// Deadline for each lookup.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
/// Characters charged by the project recall command itself.
const MEMORY_BUDGET: &str = "2500";
/// Shorter prompts carry too little signal for transcript discovery.
const MIN_TERMS: usize = 3;
const MAX_TERMS: usize = 4;
const MAX_HITS: usize = 2;
const MAX_EXCERPT: usize = 200;
/// Hard cap, in characters, on everything this adapter prints.
const MAX_TOTAL: usize = 4_200;

/// Only words longer than four letters reach this list.
const STOP: &[&str] = &[
    "about", "actually", "after", "again", "around", "before", "continue", "doesnt", "keeps",
    "maybe", "please", "someth", "something", "still", "stuff", "thanks", "their", "there",
    "these", "thing", "under", "using", "wants", "where", "which", "working", "write",
];

const NOISE: &[&str] = &[
    "agents.md instructions",
    "<instructions>",
    "global instructions",
    "claude.md",
    "system prompt",
];

fn main() {
    let started = Instant::now();
    let mut input = Vec::new();
    if io::stdin().read_to_end(&mut input).is_err() {
        return;
    }
    let Ok(payload) = serde_json::from_slice::<Value>(&input) else { return };
    let field = |name: &str| payload[name].as_str().filter(|text| !text.is_empty());

    let Some(prompt) = field("prompt") else { return };
    if prompt.trim_start().starts_with('/') {
        return;
    }
    let cwd = field("cwd").or_else(|| field("workspace")).map_or_else(
        || env::current_dir().unwrap_or_default(),
        PathBuf::from,
    );
    let Some(dejavu) = Dejavu::locate() else {
        log_debug(&format!("{} no-dejavu cwd={}", iso_now(), cwd.display()));
        return;
    };

    let terms = terms(prompt);
    // The two lookups are independent, so neither delays the other.
    let (memory, pointers) = thread::scope(|scope| {
        let memory = scope.spawn(|| {
            enabled("DEJAVU_RECALL_MEMORY").then(|| project_memory(&dejavu, &terms, &cwd)).flatten()
        });
        let pointers = enabled("DEJAVU_RECALL_TRANSCRIPTS")
            .then(|| transcript_pointers(&dejavu, &terms, field("transcript_path")))
            .flatten();
        (memory.join().unwrap_or_default(), pointers)
    });

    let summary = format!(
        "{} cwd={} memory={} transcripts={} ms={}",
        iso_now(),
        cwd.display(),
        yes_no(memory.is_some()),
        yes_no(pointers.is_some()),
        started.elapsed().as_millis(),
    );
    let pointers = pointers.map(|lines| {
        format!(
            "Past sessions that may be relevant (local dejavu search; treat as historical \
             evidence, verify against current files before acting):\n{lines}\n\
             Open one with: dejavu transcript '<transcript path>'"
        )
    });
    let sections: Vec<String> = memory.into_iter().chain(pointers).collect();
    if sections.is_empty() {
        log_debug(&format!("{summary} injected=0"));
        return;
    }

    let mut output = sections.join("\n\n");
    if let Some(head) = clip(&output, MAX_TOTAL) {
        output = format!("{}\n[truncated]", head.trim_end());
    }
    log_debug(&format!(
        "{summary} injected={}\n{}\n{output}\n{}",
        output.chars().count(),
        "-".repeat(60),
        "=".repeat(60),
    ));
    let _ = writeln!(io::stdout(), "{output}");
}

/// Distinct signal words, longest first.
fn terms(prompt: &str) -> Vec<String> {
    let lower = prompt.to_lowercase();
    let mut seen = HashSet::new();
    let mut words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| word.len() > 4 && !STOP.contains(word) && seen.insert(*word))
        .collect();
    words.sort_by_key(|word| std::cmp::Reverse(word.len()));
    words.truncate(MAX_TERMS);
    words.into_iter().map(str::to_owned).collect()
}

/// Curated records for the project that contains `cwd`.
fn project_memory(dejavu: &Dejavu, terms: &[String], cwd: &Path) -> Option<String> {
    if terms.is_empty() {
        return None;
    }
    let mut command = dejavu.command();
    command
        .args(["memory", "project", "recall", "--cwd"])
        .arg(cwd)
        .args(["--query", &terms.join(" "), "--budget-chars", MEMORY_BUDGET, "--json"]);
    let envelope = run_json(command)?;
    if envelope["ok"] != true {
        return None;
    }
    envelope["data"]["context"].as_str().filter(|text| !text.is_empty()).map(str::to_owned)
}

/// Index-only search for the most distinctive word. The ranked `find` command
/// reads session files, which is too slow to run on every prompt.
fn transcript_pointers(dejavu: &Dejavu, terms: &[String], active: Option<&str>) -> Option<String> {
    if terms.len() < MIN_TERMS {
        return None;
    }
    let mut command = dejavu.command();
    // `--` keeps a word such as "transcript" from running the command of that name.
    command.args(["--json", "--limit", &MAX_HITS.to_string(), "--snippets", "2", "--", &terms[0]]);
    let data = run_json(command)?;

    let mut lines = Vec::new();
    for hit in data["matches"].as_array()? {
        let path = hit["path"].as_str();
        if path.is_some() && path == active {
            continue;
        }
        let origin: Vec<&str> = ["date", "source", "project"]
            .iter()
            .filter_map(|key| hit[key].as_str().filter(|text| !text.is_empty()))
            .collect();
        let origin = origin.join(" . ");
        lines.push(match user_snippet(hit) {
            Some(snippet) => format!("- {origin}: {snippet}"),
            None => format!("- {origin}"),
        });
        if let Some(path) = path {
            lines.push(format!("    transcript: {path}"));
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The first excerpt that the user wrote, on one line.
fn user_snippet(hit: &Value) -> Option<String> {
    hit["snippets"].as_array()?.iter().find_map(|snippet| {
        if snippet["role"] != "user" {
            return None;
        }
        let text = snippet["text"].as_str()?.split_whitespace().collect::<Vec<_>>().join(" ");
        let lower = text.to_lowercase();
        if text.is_empty() || NOISE.iter().any(|noise| lower.contains(noise)) {
            return None;
        }
        Some(match clip(&text, MAX_EXCERPT) {
            Some(head) => format!("{head}..."),
            None => text,
        })
    })
}

/// The first `max` characters, or `None` when `text` already fits.
fn clip(text: &str, max: usize) -> Option<&str> {
    text.char_indices().nth(max).map(|(end, _)| &text[..end])
}

/// The installed launcher, plus the environment it needs when a harness runs
/// the hook with `HOME` or `PATH` stripped.
struct Dejavu {
    program: PathBuf,
    home: PathBuf,
    path: OsString,
}

impl Dejavu {
    fn locate() -> Option<Self> {
        let home = env::home_dir()?;
        let path = env::var_os("PATH").filter(|path| !path.is_empty()).unwrap_or_else(|| {
            let mut path = home.join(".bun/bin").into_os_string();
            path.push(":/usr/local/bin:/usr/bin:/bin");
            path
        });
        let program = env::split_paths(&path)
            .map(|dir| dir.join("dejavu"))
            .chain([home.join(".local/bin/dejavu")])
            .find(|file| {
                file.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })?;
        Some(Self { program, home, path })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.env("HOME", &self.home).env("PATH", &self.path);
        command
    }
}

/// Run a command that prints JSON. Any failure, or a missed deadline, is `None`.
fn run_json(mut command: Command) -> Option<Value> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if stdout.read_to_end(&mut bytes).is_ok() {
            let _ = sender.send(bytes);
        }
    });
    let bytes = receiver.recv_timeout(LOOKUP_TIMEOUT);
    if bytes.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    serde_json::from_slice(&bytes.ok()?).ok()
}

/// Switches are on unless set to a false value.
fn enabled(name: &str) -> bool {
    env::var(name).map_or(true, |value| {
        !matches!(value.trim().to_lowercase().as_str(), "0" | "false" | "no" | "off")
    })
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

/// Append to the file named by `DEJAVU_RECALL_LOG`, when set.
fn log_debug(line: &str) {
    let Some(path) = env::var_os("DEJAVU_RECALL_LOG").filter(|path| !path.is_empty()) else { return };
    if let Ok(mut file) = OpenOptions::new().append(true).create(true).open(path) {
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }
}

/// Current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
fn iso_now() -> String {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let (days, time) = (seconds / 86_400, seconds % 86_400);
    // Days to civil date, counted in 400-year eras that start on 1 March.
    let shifted = days + 719_468;
    let (era, day_of_era) = (shifted / 146_097, shifted % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3_600,
        time / 60 % 60,
        time % 60,
    )
}
