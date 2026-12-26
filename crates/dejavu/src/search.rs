//! Literal transcript search (`core.ts` `searchSessions`): the transcript index
//! when it is usable, else direct file scans and OpenCode queries.

use crate::DEFAULT_MAX_PARALLEL;
use crate::index::{IndexReader, TieBreak, default_index_path, refresh_transcript_index};
use crate::js;
use crate::opencode::search_opencode_store;
use crate::paths::{
    compact_home, date_from_path, js_lower, project_from_transcript_path,
    project_from_transcript_text, snippet_around,
};
use crate::pool::map_pool;
use crate::reader::{VisibleMessage, extract_visible_message, load_recall_messages};
use crate::scan::{self, FileMatchCount, locale_compare};
use crate::sources::discover_stores;
use crate::types::{
    RecallMessage, SourceSelector, StoreDiagnostic, StoreKind, StoreSearchMatch, TranscriptSnippet,
    TranscriptSource, TranscriptStore,
};
use serde::Serialize;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

/// Where search and find get stores, file matches, and transcript text.
/// [`Disk`] reads the real stores; tests substitute fixtures.
pub trait Backend: Sync {
    fn discover_stores(&self, selector: SourceSelector) -> Vec<TranscriptStore> {
        discover_stores(selector)
    }

    /// The transcript index to use, or `None` to scan stores directly.
    fn index_path(&self) -> Option<String> {
        Some(default_index_path())
    }

    /// `searchFileCounts`: matching-line counts for each literal, one list per
    /// literal, for every file under a JSONL store root.
    fn count_files(
        &self,
        queries: &[&str],
        root: &str,
        source: TranscriptSource,
        max_parallel: usize,
    ) -> Result<Vec<Vec<FileMatchCount>>, String> {
        let files = match source {
            TranscriptSource::Agy => crate::agy::transcript_files(root)?,
            source if crate::virtual_store::is_virtual_source(source) => {
                crate::virtual_store::list(source, root)?
                    .into_iter()
                    .map(|file| file.path)
                    .collect()
            }
            _ => scan::jsonl_files(root)?,
        };
        let literals: Vec<scan::Literal> = queries.iter().map(|q| scan::Literal::new(q)).collect();
        scan::count_files(&literals, &files, max_parallel)
    }

    /// `searchMatchingLines`: the first `max` lines of a file that contain the literal.
    fn find_lines(&self, query: &str, path: &str, max: usize) -> Vec<String> {
        scan::search_matching_lines(query, path, max).unwrap_or_default()
    }

    /// Visits [`Backend::find_lines`] in order until `visit` returns false.
    /// [`Disk`] streams them, so long lines are never all held at once.
    fn visit_lines(
        &self,
        query: &str,
        path: &str,
        max: usize,
        visit: &mut dyn FnMut(&str) -> bool,
    ) {
        for line in self.find_lines(query, path, max) {
            if !visit(&line) {
                return;
            }
        }
    }

    fn search_opencode(
        &self,
        query: &str,
        database_path: &str,
        limit: usize,
        snippets: usize,
    ) -> Result<Vec<StoreSearchMatch>, String> {
        search_opencode_store(query, database_path, limit, snippets)
    }

    fn read_project(&self, path: &str, source: TranscriptSource) -> String {
        read_transcript_project(path, source)
    }

    /// The first `bytes` bytes of a file as text.
    fn read_prefix(&self, path: &str, bytes: u64) -> Result<String, String> {
        read_prefix(path, bytes)
    }

    fn load_messages(
        &self,
        path: &str,
        source: TranscriptSource,
    ) -> Result<Vec<RecallMessage>, String> {
        load_recall_messages(path, Some(source))
    }
}

/// The real stores and the default index.
pub struct Disk;

impl Backend for Disk {
    fn visit_lines(
        &self,
        query: &str,
        path: &str,
        max: usize,
        visit: &mut dyn FnMut(&str) -> bool,
    ) {
        let _ = scan::visit_matching_lines(query, path, max, visit);
    }
}

/// `Bun.file(path).slice(0, bytes).text()`.
pub fn read_prefix(path: &str, bytes: u64) -> Result<String, String> {
    read_start(path, bytes, false)
}

fn read_start(path: &str, bytes: u64, complete_header: bool) -> Result<String, String> {
    use std::io::{BufRead, BufReader, Read};
    if crate::virtual_store::is_virtual_locator(path) {
        let text = crate::virtual_store::render(path)?;
        let end = (bytes as usize).min(text.len());
        let end = (0..=end)
            .rev()
            .find(|&i| text.is_char_boundary(i))
            .unwrap_or(0);
        return Ok(text[..end].to_string());
    }
    let mut file =
        std::fs::File::open(path).map_err(|error| crate::reader::fs_error(&error, "open", path))?;
    let mut buffer = Vec::new();
    let read_error = |error| crate::reader::fs_error(&error, "read", path);
    file.by_ref()
        .take(bytes)
        .read_to_end(&mut buffer)
        .map_err(read_error)?;
    // Codex includes instructions and tool descriptions in its session_meta
    // row. Cutting that JSON in half also discards the cwd at its beginning.
    if complete_header && buffer.len() as u64 == bytes && !buffer.contains(&b'\n') {
        BufReader::new(file)
            .read_until(b'\n', &mut buffer)
            .map_err(read_error)?;
    }
    let text = String::from_utf8_lossy(&buffer);
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
}

/// `readTranscriptProject(path, source)`: the cwd a JSONL transcript records in
/// its first 128 KiB or the full first row, whichever is longer. OpenCode and
/// transcripts without a cwd decode the path.
pub fn read_transcript_project(path: &str, source: TranscriptSource) -> String {
    if source == TranscriptSource::Opencode {
        return project_from_transcript_path(path, source);
    }
    match read_start(path, 128 * 1024, true) {
        Ok(text) => project_from_transcript_text(path, source, &text),
        Err(_) => "~".to_string(),
    }
}

/// `prepareRecallMessages`: user and assistant messages with content.
pub fn prepare_recall_messages(messages: Vec<RecallMessage>) -> Vec<RecallMessage> {
    messages
        .into_iter()
        .filter(|message| message.role == "user" || message.role == "assistant")
        .filter(|message| !message.content.is_empty())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub query: String,
    pub sources: Vec<TranscriptSource>,
    pub matches: Vec<StoreSearchMatch>,
    pub skipped_stores: Vec<StoreDiagnostic>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub source: SourceSelector,
    pub limit: usize,
    pub snippets: usize,
    pub max_parallel: usize,
    pub no_index: bool,
    /// `YYYY-MM-DD` or `7d`/`2w`/`3m`: only messages dated on or after it match.
    pub since: Option<String>,
    /// Also match tool-call inputs and tool results. The index holds only
    /// visible messages, so this scans JSONL transcripts directly.
    pub tools: bool,
    /// Only transcripts whose project contains this text, as `find --project` matches.
    pub project: Option<String>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        SearchOptions {
            source: SourceSelector::All,
            limit: crate::DEFAULT_SEARCH_LIMIT,
            snippets: crate::DEFAULT_SNIPPET_LIMIT,
            max_parallel: DEFAULT_MAX_PARALLEL,
            no_index: false,
            since: None,
            tools: false,
            project: None,
        }
    }
}

/// Whether a message `date` is on or after `since`. Undated messages pass.
fn on_or_after(date: Option<&str>, since: Option<&str>) -> bool {
    match (date, since) {
        (Some(date), Some(since)) if !date.is_empty() && date != "unknown" => date >= since,
        _ => true,
    }
}

/// JavaScript `String.prototype.trim()`.
pub fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| {
        matches!(
            c,
            '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
                ..='\u{200a}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202f}'
                    | '\u{205f}'
                    | '\u{3000}'
                    | '\u{feff}'
        )
    })
}

/// One store's direct results: matches with snippets (index, OpenCode) or file counts.
struct StoreScan {
    store: TranscriptStore,
    direct: Vec<StoreSearchMatch>,
    /// Whether `direct` came from the index without snippets.
    from_index: bool,
    counts: Vec<FileMatchCount>,
    diagnostic: Option<StoreDiagnostic>,
}

/// `searchSessions(query, options)`: transcripts that contain the literal,
/// ranked by count then date, each with up to `snippets` snippets.
pub fn search_sessions(
    query: &str,
    options: SearchOptions,
    backend: &dyn Backend,
) -> Result<SearchResult, String> {
    let needle = js_trim(query);
    if needle.is_empty() {
        return Err("search token must not be empty".into());
    }
    let (limit, snippet_limit, max_parallel) =
        (options.limit, options.snippets, options.max_parallel);
    for (value, name) in [
        (limit, "limit"),
        (snippet_limit, "snippets"),
        (max_parallel, "maxParallel"),
    ] {
        if value < 1 {
            return Err(format!("{name} must be an integer >= 1"));
        }
    }
    let stores = backend.discover_stores(options.source);
    if stores.is_empty() {
        return Err(format!(
            "no transcript stores found for source: {}",
            options.source.as_str()
        ));
    }
    let since = options
        .since
        .as_deref()
        .map(|since| crate::find::parse_since(since, None))
        .transpose()?;
    let since = since.as_deref();
    // Results report home-compacted projects, so the wanted text is compacted to match.
    let project = options.project.as_deref().map(compact_home);
    let in_project = |found: &str, source: TranscriptSource| {
        project.is_none_or(|wanted| crate::find::matches_project(found, wanted, source))
    };
    let cap = limit.saturating_mul(4);
    let started = Instant::now();
    let mut indexed: HashMap<String, Vec<StoreSearchMatch>> = HashMap::new();
    let mut reader: Option<IndexReader> = None;
    if let Some(index_path) = backend.index_path()
        && !options.no_index
        && !options.tools
        && needle.chars().nth(2).is_some()
    {
        let attempt =
            || -> Result<(IndexReader, HashMap<String, Vec<StoreSearchMatch>>), String> {
                let refreshed =
                    refresh_transcript_index(&stores, &index_path, false, max_parallel)?;
                let skipped: HashSet<&str> =
                    refreshed.skipped.iter().map(|d| d.path.as_str()).collect();
                let indexed_stores: Vec<TranscriptStore> = stores
                    .iter()
                    .filter(|store| !skipped.contains(store.path.as_str()))
                    .cloned()
                    .collect();
                let mut by_store: HashMap<String, Vec<StoreSearchMatch>> = indexed_stores
                    .iter()
                    .map(|store| (store.path.clone(), Vec::new()))
                    .collect();
                let reader = IndexReader::open(&index_path)?;
                let cap = cap.saturating_mul(indexed_stores.len().max(1));
                for row in reader.grouped_matches(
                    needle,
                    &indexed_stores,
                    cap,
                    TieBreak::Date,
                    since,
                    project,
                )? {
                    let found = row.into_match();
                    if !in_project(&found.matched.project, found.matched.source) {
                        continue;
                    }
                    if let Some(list) = by_store.get_mut(&found.store) {
                        list.push(found.matched);
                    }
                }
                Ok((reader, by_store))
            };
        // The filesystem scanner remains the compatibility fallback.
        if let Ok((open, by_store)) = attempt() {
            reader = Some(open);
            indexed = by_store;
        }
    }

    let scans = map_pool(&stores, max_parallel, |store, _| {
        let scan = |direct, from_index, counts, diagnostic| StoreScan {
            store: store.clone(),
            direct,
            from_index,
            counts,
            diagnostic,
        };
        if let Some(found) = indexed.get(&store.path) {
            return scan(found.clone(), true, Vec::new(), None);
        }
        if store.kind == StoreKind::Sqlite {
            // OpenCode reads every matching row anyway; only its result list is capped.
            let uncapped = if project.is_some() { usize::MAX } else { cap };
            return match backend.search_opencode(needle, &store.path, uncapped, snippet_limit) {
                Ok(mut direct) => {
                    direct.retain(|found| {
                        on_or_after(Some(&found.date), since)
                            && in_project(&found.project, found.source)
                    });
                    direct.truncate(cap);
                    scan(direct, false, Vec::new(), None)
                }
                Err(error) => scan(
                    Vec::new(),
                    false,
                    Vec::new(),
                    Some(StoreDiagnostic {
                        source: store.source,
                        path: store.path.clone(),
                        error,
                    }),
                ),
            };
        }
        let mut counts =
            match backend.count_files(&[needle], &store.path, store.source, max_parallel) {
                Ok(mut lists) => lists.pop().unwrap_or_default(),
                Err(error) => {
                    return scan(
                        Vec::new(),
                        false,
                        Vec::new(),
                        Some(StoreDiagnostic {
                            source: store.source,
                            path: store.path.clone(),
                            error,
                        }),
                    );
                }
            };
        counts.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| locale_compare(&b.path, &a.path))
        });
        scan(Vec::new(), false, counts, None)
    })?;

    let lowered = js_lower(needle).into_owned();
    let file_match = |store: &TranscriptStore, item: &FileMatchCount| {
        let mut snippets = Vec::new();
        let mut project = None;
        let mut date = None;
        let mut need_matching_cwd = false;
        let mut dated_count = 0;
        backend.visit_lines(needle, &item.path, usize::MAX, &mut |line| {
            let mut eligible = false;
            let mut keep = |m: VisibleMessage| {
                eligible = true;
                if let Some(cwd) = m.project.filter(|p| !p.is_empty())
                    && (project.is_none()
                        || (need_matching_cwd && in_project(compact_home(&cwd), store.source)))
                {
                    project = Some(cwd);
                    need_matching_cwd = false;
                }
                if date.is_none() {
                    date = m.date.filter(|d| !d.is_empty());
                }
                if m.role == "tool" {
                    // A matching header/path is sufficient. A nonmatching
                    // fallback is provisional: a later dialogue hit may carry the requested cwd.
                    if project.is_none() {
                        let fallback = backend.read_project(&item.path, store.source);
                        need_matching_cwd = !in_project(compact_home(&fallback), store.source);
                        project = Some(fallback);
                    }
                    date.get_or_insert_with(|| date_from_path(&item.path));
                }
                if snippets.len() < snippet_limit {
                    snippets.push(TranscriptSnippet {
                        role: m.role.to_string(),
                        text: snippet_around(&m.text, needle),
                    });
                }
            };
            if let Some(message) = extract_visible_message(line, store.source)
                && on_or_after(message.date.as_deref(), since)
                && js_lower(&message.text).contains(lowered.as_str())
            {
                keep(message);
            } else if options.tools {
                crate::view::line_tool_calls(line, store.source)
                    .into_iter()
                    .map(|call| VisibleMessage {
                        role: "tool",
                        text: call.text,
                        find_text: None,
                        date: call
                            .timestamp
                            .map(|stamp| js::prefix(&stamp, 10).to_string()),
                        project: None,
                        time_ms: None,
                    })
                    .filter(|call| {
                        on_or_after(call.date.as_deref(), since)
                            && js_lower(&call.text).contains(lowered.as_str())
                    })
                    .for_each(keep);
            }
            // Several tool calls can share one matching JSONL line. A date
            // filter counts that line once, independently of the snippet cap.
            dated_count += usize::from(eligible);
            since.is_some()
                || snippets.len() < snippet_limit
                || project.is_none()
                || date.is_none()
                || need_matching_cwd
        });
        if snippets.is_empty() {
            return None;
        }
        let project = match project {
            Some(project) => compact_home(&project).to_string(),
            None => compact_home(&backend.read_project(&item.path, store.source)).to_string(),
        };
        if !in_project(&project, store.source) {
            return None;
        }
        Some(StoreSearchMatch {
            source: store.source,
            path: item.path.clone(),
            count: if since.is_some() {
                dated_count
            } else {
                item.count
            },
            date: date.unwrap_or_else(|| date_from_path(&item.path)),
            project,
            snippets,
        })
    };
    // Raw matches may be invisible; visit files in rank order until enough are eligible.
    let mut file_matches: Vec<Vec<StoreSearchMatch>> = scans.iter().map(|_| Vec::new()).collect();
    let mut next = vec![0usize; scans.len()];
    loop {
        let mut tasks = Vec::new();
        for (at, scan) in scans.iter().enumerate() {
            let wanted = if since.is_some() {
                // Raw counts only bound the filtered counts from above. Keep
                // scanning through ties; a restored file's mtime is not its date.
                let best = &mut file_matches[at];
                best.sort_by(rank);
                best.truncate(limit);
                if best.len() == limit
                    && scan
                        .counts
                        .get(next[at])
                        .is_none_or(|next| next.count < best[limit - 1].count)
                {
                    continue;
                }
                cap.max(max_parallel)
            } else {
                cap.saturating_sub(file_matches[at].len())
            };
            let end = next[at].saturating_add(wanted).min(scan.counts.len());
            tasks.extend(
                scan.counts[next[at]..end]
                    .iter()
                    .map(|item| (at, &scan.store, item)),
            );
            next[at] = end;
        }
        if tasks.is_empty() {
            break;
        }
        let found = map_pool(&tasks, max_parallel, |(_, store, item), _| {
            file_match(store, item)
        })?;
        for ((at, _, _), found) in tasks.iter().zip(found) {
            file_matches[*at].extend(found);
        }
    }

    let mut candidates: Vec<(StoreSearchMatch, bool)> = Vec::new();
    for (scan, files) in scans.iter().zip(file_matches) {
        candidates.extend(scan.direct.iter().cloned().map(|m| (m, scan.from_index)));
        candidates.extend(files.into_iter().map(|m| (m, false)));
    }
    candidates.sort_by(|(a, _), (b, _)| rank(a, b));
    candidates.truncate(limit);
    let indexed_paths: Vec<&str> = candidates
        .iter()
        .filter(|(_, from_index)| *from_index)
        .map(|(found, _)| found.path.as_str())
        .collect();
    let mut snippets = match &reader {
        Some(reader) if !indexed_paths.is_empty() => {
            reader.snippets(needle, &indexed_paths, snippet_limit, since)?
        }
        _ => HashMap::new(),
    };
    let matches: Vec<StoreSearchMatch> = candidates
        .into_iter()
        .map(|(mut found, from_index)| {
            if from_index {
                found.snippets = snippets.remove(&found.path).unwrap_or_default();
            }
            found
        })
        .collect();

    let mut sources = Vec::new();
    for scan in scans.iter().filter(|scan| scan.diagnostic.is_none()) {
        if !sources.contains(&scan.store.source) {
            sources.push(scan.store.source);
        }
    }
    Ok(SearchResult {
        query: needle.to_string(),
        sources,
        matches,
        skipped_stores: scans
            .into_iter()
            .filter_map(|scan| scan.diagnostic)
            .collect(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Count descending, then date descending.
fn rank(a: &StoreSearchMatch, b: &StoreSearchMatch) -> Ordering {
    b.count
        .cmp(&a.count)
        .then_with(|| locale_compare(&b.date, &a.date))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::time::Duration;

    fn jsonl(source: TranscriptSource, path: &str) -> TranscriptStore {
        TranscriptStore {
            source,
            kind: StoreKind::Jsonl,
            path: path.into(),
        }
    }

    fn sqlite(path: &str) -> TranscriptStore {
        TranscriptStore {
            source: TranscriptSource::Opencode,
            kind: StoreKind::Sqlite,
            path: path.into(),
        }
    }

    type CountFn = dyn Fn(&str, &str) -> Vec<FileMatchCount> + Sync;
    type LinesFn = dyn Fn(&str, &str) -> Vec<String> + Sync;
    type OpenCodeFn = dyn Fn(&str) -> Result<Vec<StoreSearchMatch>, String> + Sync;

    struct Fake {
        stores: Vec<TranscriptStore>,
        counts: Box<CountFn>,
        lines: Box<LinesFn>,
        opencode: Box<OpenCodeFn>,
    }

    impl Backend for Fake {
        fn discover_stores(&self, _: SourceSelector) -> Vec<TranscriptStore> {
            self.stores.clone()
        }
        fn index_path(&self) -> Option<String> {
            None
        }
        fn count_files(
            &self,
            queries: &[&str],
            root: &str,
            _source: TranscriptSource,
            _: usize,
        ) -> Result<Vec<Vec<FileMatchCount>>, String> {
            Ok(queries.iter().map(|q| (self.counts)(q, root)).collect())
        }
        fn find_lines(&self, query: &str, path: &str, _: usize) -> Vec<String> {
            (self.lines)(query, path)
        }
        fn search_opencode(
            &self,
            _: &str,
            path: &str,
            _: usize,
            _: usize,
        ) -> Result<Vec<StoreSearchMatch>, String> {
            (self.opencode)(path)
        }
        fn read_project(&self, _: &str, _: TranscriptSource) -> String {
            "project".into()
        }
    }

    fn line(kind: &str, role: &str, timestamp: &str, cwd: Option<&str>, text: &str) -> String {
        let mut value = serde_json::json!({
            "type": kind, "timestamp": timestamp,
            "message": { "role": role, "content": [{ "type": "text", "text": text }] },
        });
        if let Some(cwd) = cwd {
            value["cwd"] = cwd.into();
        }
        value.to_string()
    }

    #[test]
    fn bounds_reverse_completing_store_and_file_work_while_preserving_store_order() {
        let stores: Vec<TranscriptStore> = (0..6)
            .map(|i| jsonl(TranscriptSource::Claude, &format!("/store-{i}")))
            .collect();
        let delays = [480u64, 360, 240, 120, 40, 20];
        let store_done = Mutex::new(Vec::new());
        let file_done = Mutex::new(Vec::new());
        let (active_stores, peak_stores) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let (active_files, peak_files) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let index_of = |text: &str| -> usize {
            let digits: String = text
                .split("store-")
                .nth(1)
                .unwrap()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            digits.parse().unwrap()
        };
        let track =
            |active: &AtomicUsize, peak: &AtomicUsize, done: &Mutex<Vec<usize>>, i: usize| {
                let now = active.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                peak.fetch_max(now, AtomicOrdering::SeqCst);
                std::thread::sleep(Duration::from_millis(delays[i]));
                done.lock().unwrap().push(i);
                active.fetch_sub(1, AtomicOrdering::SeqCst);
            };
        // The fake's closures must be 'static, so they borrow through raw statics.
        let fake = Fake {
            stores: stores.clone(),
            counts: Box::new(|_, _| Vec::new()),
            lines: Box::new(|_, _| Vec::new()),
            opencode: Box::new(|_| Ok(Vec::new())),
        };
        struct Tracked<'a> {
            fake: Fake,
            on_store: &'a (dyn Fn(usize) + Sync),
            on_file: &'a (dyn Fn(usize) + Sync),
            index_of: &'a (dyn Fn(&str) -> usize + Sync),
        }
        impl Backend for Tracked<'_> {
            fn discover_stores(&self, s: SourceSelector) -> Vec<TranscriptStore> {
                self.fake.discover_stores(s)
            }
            fn index_path(&self) -> Option<String> {
                None
            }
            fn count_files(
                &self,
                _: &[&str],
                root: &str,
                _source: TranscriptSource,
                _: usize,
            ) -> Result<Vec<Vec<FileMatchCount>>, String> {
                (self.on_store)((self.index_of)(root));
                Ok(vec![vec![FileMatchCount {
                    path: format!("{root}/session.jsonl"),
                    count: 1,
                }]])
            }
            fn find_lines(&self, _: &str, path: &str, _: usize) -> Vec<String> {
                (self.on_file)((self.index_of)(path));
                vec![line("user", "user", "2026-08-01T00:00:00Z", None, "Needle")]
            }
            fn read_project(&self, _: &str, _: TranscriptSource) -> String {
                "project".into()
            }
        }
        let on_store = |i| track(&active_stores, &peak_stores, &store_done, i);
        let on_file = |i| track(&active_files, &peak_files, &file_done, i);
        let backend = Tracked {
            fake,
            on_store: &on_store,
            on_file: &on_file,
            index_of: &index_of,
        };
        let options = SearchOptions {
            limit: 6,
            ..SearchOptions::default()
        };
        let result = search_sessions("Needle", options, &backend).unwrap();
        // Workers finish in whatever order the scheduler allows; the bound and
        // the output order are what must hold.
        assert_eq!(store_done.lock().unwrap().len(), 6);
        assert_eq!(file_done.lock().unwrap().len(), 6);
        assert!((2..=4).contains(&peak_stores.load(AtomicOrdering::SeqCst)));
        assert!((2..=4).contains(&peak_files.load(AtomicOrdering::SeqCst)));
        let paths: Vec<String> = result.matches.iter().map(|m| m.path.clone()).collect();
        let expected: Vec<String> = stores
            .iter()
            .map(|s| format!("{}/session.jsonl", s.path))
            .collect();
        assert_eq!(paths, expected);
    }

    #[test]
    fn merges_and_ranks_file_and_sqlite_stores() {
        let open_code = StoreSearchMatch {
            source: TranscriptSource::Opencode,
            path: "opencode:///opencode.db#ses".into(),
            count: 7,
            date: "2026-08-03".into(),
            project: "/work/open".into(),
            snippets: vec![TranscriptSnippet {
                role: "user".into(),
                text: "Needle".into(),
            }],
        };
        let fake = Fake {
            stores: vec![
                jsonl(TranscriptSource::Claude, "/claude"),
                jsonl(TranscriptSource::Pi, "/pi"),
                sqlite("/opencode.db"),
            ],
            counts: Box::new(|_, root| {
                let (path, count) = if root == "/claude" {
                    ("/claude/project/a.jsonl", 2)
                } else {
                    ("/pi/project/b.jsonl", 5)
                };
                vec![FileMatchCount {
                    path: path.into(),
                    count,
                }]
            }),
            lines: Box::new(|_, path| {
                vec![if path.contains("claude") {
                    line(
                        "assistant",
                        "assistant",
                        "2026-08-01T00:00:00Z",
                        Some("/work/claude"),
                        "Needle in Claude",
                    )
                } else {
                    line(
                        "message",
                        "user",
                        "2026-08-02T00:00:00Z",
                        None,
                        "Needle in Pi",
                    )
                }]
            }),
            opencode: Box::new(move |_| Ok(vec![open_code.clone()])),
        };
        let options = SearchOptions {
            limit: 2,
            ..SearchOptions::default()
        };
        let result = search_sessions("Needle", options, &fake).unwrap();
        assert_eq!(
            result.sources,
            [
                TranscriptSource::Claude,
                TranscriptSource::Pi,
                TranscriptSource::Opencode
            ]
        );
        let ranked: Vec<(TranscriptSource, usize)> =
            result.matches.iter().map(|m| (m.source, m.count)).collect();
        assert_eq!(
            ranked,
            [(TranscriptSource::Opencode, 7), (TranscriptSource::Pi, 5)]
        );
    }

    #[test]
    fn skips_an_unreadable_opencode_store_and_searches_the_readable_stores() {
        let readable = StoreSearchMatch {
            source: TranscriptSource::Opencode,
            path: "opencode:///readable.db#ses".into(),
            count: 2,
            date: "2026-08-04".into(),
            project: "/work/readable".into(),
            snippets: vec![TranscriptSnippet {
                role: "user".into(),
                text: "Needle".into(),
            }],
        };
        let expected = readable.clone();
        let fake = Fake {
            stores: vec![sqlite("/unreadable.db"), sqlite("/readable.db")],
            counts: Box::new(|_, _| Vec::new()),
            lines: Box::new(|_, _| Vec::new()),
            opencode: Box::new(move |path| {
                if path == "/unreadable.db" {
                    Err("unable to open database file".into())
                } else {
                    Ok(vec![readable.clone()])
                }
            }),
        };
        let run = |max_parallel| {
            let options = SearchOptions {
                source: SourceSelector::Only(TranscriptSource::Opencode),
                max_parallel,
                ..SearchOptions::default()
            };
            let mut result = search_sessions("Needle", options, &fake).unwrap();
            result.elapsed_ms = 0;
            result
        };
        let result = run(4);
        assert_eq!(result.matches, [expected]);
        assert_eq!(result.sources, [TranscriptSource::Opencode]);
        assert_eq!(
            result.skipped_stores,
            [StoreDiagnostic {
                source: TranscriptSource::Opencode,
                path: "/unreadable.db".into(),
                error: "unable to open database file".into(),
            }]
        );
        assert_eq!(run(1), result);
    }

    #[test]
    fn rejects_an_empty_literal_before_discovering_stores() {
        struct Panics;
        impl Backend for Panics {
            fn discover_stores(&self, _: SourceSelector) -> Vec<TranscriptStore> {
                panic!("should not run")
            }
        }
        let error = search_sessions("  ", SearchOptions::default(), &Panics).unwrap_err();
        assert!(error.contains("must not be empty"));
    }

    #[test]
    fn searches_the_index_and_fetches_snippets_for_returned_matches() {
        let root = std::env::temp_dir().join(format!("dejavu-search-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store_path = root.join("claude");
        std::fs::create_dir_all(store_path.join("-work-a")).unwrap();
        let store_path = store_path.to_string_lossy().into_owned();
        for (name, text) in [("one", "needle needle"), ("two", "needle once")] {
            std::fs::write(
                format!("{store_path}/-work-a/{name}.jsonl"),
                line(
                    "user",
                    "user",
                    "2026-09-01T00:00:00Z",
                    Some("/work/a"),
                    text,
                ),
            )
            .unwrap();
        }
        struct Indexed {
            store: String,
            index: String,
        }
        impl Backend for Indexed {
            fn discover_stores(&self, _: SourceSelector) -> Vec<TranscriptStore> {
                vec![jsonl(TranscriptSource::Claude, &self.store)]
            }
            fn index_path(&self) -> Option<String> {
                Some(self.index.clone())
            }
        }
        let backend = Indexed {
            store: store_path.clone(),
            index: root.join("index.sqlite").to_string_lossy().into_owned(),
        };
        let result = search_sessions("Needle", SearchOptions::default(), &backend).unwrap();
        let summary: Vec<(String, usize, usize)> = result
            .matches
            .iter()
            .map(|m| (m.path.clone(), m.count, m.snippets.len()))
            .collect();
        assert_eq!(
            summary,
            [
                (format!("{store_path}/-work-a/one.jsonl"), 2, 1),
                (format!("{store_path}/-work-a/two.jsonl"), 1, 1),
            ]
        );
        assert_eq!(result.matches[0].project, "/work/a");
        let direct = search_sessions(
            "Needle",
            SearchOptions {
                no_index: true,
                ..SearchOptions::default()
            },
            &backend,
        )
        .unwrap();
        // Direct scans count matching lines, and equal counts and dates keep path-descending order.
        let direct: Vec<(String, usize)> = direct
            .matches
            .iter()
            .map(|m| (m.path.clone(), m.count))
            .collect();
        assert_eq!(
            direct,
            [
                (format!("{store_path}/-work-a/two.jsonl"), 1),
                (format!("{store_path}/-work-a/one.jsonl"), 1),
            ]
        );
        let since = |since: &str| {
            let result = search_sessions(
                "Needle",
                SearchOptions {
                    since: Some(since.into()),
                    ..SearchOptions::default()
                },
                &backend,
            )
            .unwrap();
            result
                .matches
                .iter()
                .map(|m| m.snippets.len())
                .collect::<Vec<_>>()
        };
        assert_eq!(since("2026-09-01"), [1, 1]);
        assert_eq!(since("2026-09-02"), Vec::<usize>::new());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn project_filter_applies_before_the_result_limit() {
        let root =
            std::env::temp_dir().join(format!("dejavu-search-project-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store_path = root.join("claude");
        let store_path = store_path.to_string_lossy().into_owned();
        // The beta transcript outranks alpha, so a filter after the limit would drop alpha.
        for (project, text) in [("alpha", "needle"), ("beta", "needle needle needle")] {
            std::fs::create_dir_all(format!("{store_path}/-work-{project}")).unwrap();
            std::fs::write(
                format!("{store_path}/-work-{project}/s.jsonl"),
                line(
                    "user",
                    "user",
                    "2026-09-01T00:00:00Z",
                    Some(&format!("/work/{project}")),
                    text,
                ),
            )
            .unwrap();
        }
        // This session started in alpha and matched after moving to delta: it is a delta hit.
        std::fs::write(
            format!("{store_path}/-work-alpha/moved.jsonl"),
            [
                line(
                    "user",
                    "user",
                    "2026-09-01T00:00:00Z",
                    Some("/work/alpha"),
                    "hi",
                ),
                line(
                    "user",
                    "user",
                    "2026-09-01T00:00:00Z",
                    Some("/work/delta"),
                    "needle",
                ),
            ]
            .join("\n"),
        )
        .unwrap();
        struct Indexed {
            store: String,
            index: String,
        }
        impl Backend for Indexed {
            fn discover_stores(&self, _: SourceSelector) -> Vec<TranscriptStore> {
                vec![jsonl(TranscriptSource::Claude, &self.store)]
            }
            fn index_path(&self) -> Option<String> {
                Some(self.index.clone())
            }
        }
        let backend = Indexed {
            store: store_path.clone(),
            index: root.join("index.sqlite").to_string_lossy().into_owned(),
        };
        for no_index in [false, true] {
            let projects = |project: Option<&str>| {
                search_sessions(
                    "Needle",
                    SearchOptions {
                        limit: 1,
                        no_index,
                        project: project.map(str::to_string),
                        ..SearchOptions::default()
                    },
                    &backend,
                )
                .unwrap()
                .matches
                .into_iter()
                .map(|m| m.project)
                .collect::<Vec<_>>()
            };
            assert_eq!(projects(None), ["/work/beta"], "no_index={no_index}");
            assert_eq!(
                projects(Some("ALPHA")),
                ["/work/alpha"],
                "no_index={no_index}"
            );
            assert!(projects(Some("gamma")).is_empty(), "no_index={no_index}");
            assert_eq!(
                projects(Some("delta")),
                ["/work/delta"],
                "no_index={no_index}"
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn project_filter_reads_files_in_rounds_until_the_cap_fills() {
        let visits = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = visits.clone();
        let fake = Fake {
            stores: vec![jsonl(TranscriptSource::Claude, "/claude")],
            // Twelve files ranked f00..f11; the first six are in another project.
            counts: Box::new(|_, _| {
                (0..12)
                    .map(|i| FileMatchCount {
                        path: format!("/claude/f{i:02}.jsonl"),
                        count: 12 - i,
                    })
                    .collect()
            }),
            lines: Box::new(move |_, path| {
                counter.fetch_add(1, AtomicOrdering::SeqCst);
                let index: usize = path[9..11].parse().unwrap();
                let cwd = if index < 6 {
                    "/work/other"
                } else {
                    "/work/want"
                };
                vec![line(
                    "user",
                    "user",
                    "2026-08-01T00:00:00Z",
                    Some(cwd),
                    "Needle",
                )]
            }),
            opencode: Box::new(|_| Ok(Vec::new())),
        };
        let run = |project: Option<&str>| {
            visits.store(0, AtomicOrdering::SeqCst);
            let result = search_sessions(
                "Needle",
                SearchOptions {
                    limit: 1,
                    project: project.map(str::to_string),
                    ..SearchOptions::default()
                },
                &fake,
            )
            .unwrap();
            let found: Vec<String> = result.matches.into_iter().map(|m| m.path).collect();
            (found, visits.load(AtomicOrdering::SeqCst))
        };
        // The cap is 4 files per store (limit x 4); without a project one round reads them.
        assert_eq!(run(None), (vec!["/claude/f00.jsonl".to_string()], 4));
        // Rounds read f00-f03 (no match), f04-f07 (2), then f08-f09 (4 matches) and stop.
        assert_eq!(
            run(Some("want")),
            (vec!["/claude/f06.jsonl".to_string()], 10)
        );
    }

    #[test]
    fn tool_only_direct_search_stops_after_enough_snippets() {
        struct ToolOnly;
        impl Backend for ToolOnly {
            fn discover_stores(&self, _: SourceSelector) -> Vec<TranscriptStore> {
                vec![jsonl(TranscriptSource::Claude, "/claude")]
            }
            fn index_path(&self) -> Option<String> {
                None
            }
            fn count_files(
                &self,
                _: &[&str],
                _: &str,
                _: TranscriptSource,
                _: usize,
            ) -> Result<Vec<Vec<FileMatchCount>>, String> {
                Ok(vec![vec![FileMatchCount {
                    path: "/claude/2026-09-01/session.jsonl".into(),
                    count: 1000,
                }]])
            }
            fn read_project(&self, _: &str, _: TranscriptSource) -> String {
                "/work/tools".into()
            }
            fn visit_lines(&self, _: &str, _: &str, _: usize, visit: &mut dyn FnMut(&str) -> bool) {
                let line = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"Read","input":{"path":"needle"}}]}}"#;
                assert!(visit(line));
                assert!(!visit(line), "scanned beyond the second tool snippet");
            }
        }
        let result = search_sessions(
            "needle",
            SearchOptions {
                tools: true,
                snippets: 2,
                project: Some("work/tools".into()),
                ..Default::default()
            },
            &ToolOnly,
        )
        .unwrap();
        let hit = &result.matches[0];
        assert_eq!(hit.snippets.len(), 2);
        assert_eq!(hit.project, "/work/tools");
        assert_eq!(hit.date, date_from_path(&hit.path));
        assert_eq!(hit.count, 1000);
    }

    #[test]
    fn tool_first_direct_search_uses_later_matching_dialogue_project() {
        let fake = Fake {
            stores: vec![jsonl(TranscriptSource::Claude, "/claude")],
            counts: Box::new(|_, _| {
                vec![FileMatchCount {
                    path: "/claude/elsewhere/s.jsonl".into(),
                    count: 3,
                }]
            }),
            lines: Box::new(|_, _| {
                vec![
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"Read","input":{"path":"needle"}}]}}"#.into(),
                line("user","user","2026-09-01",Some("/other"),"needle"),
                line("user","user","2026-09-02",Some("/work"),"needle"),
            ]
            }),
            opencode: Box::new(|_| Ok(Vec::new())),
        };
        for snippets in [1, 2, 3] {
            let result = search_sessions(
                "needle",
                SearchOptions {
                    tools: true,
                    project: Some("/work".into()),
                    snippets,
                    ..Default::default()
                },
                &fake,
            )
            .unwrap();
            assert_eq!(result.matches.len(), 1);
            let hit = &result.matches[0];
            assert_eq!(hit.project, "/work");
            assert_eq!(hit.snippets[0].role, "tool");
            assert_eq!(hit.snippets.len(), snippets);
        }
    }

    #[test]
    fn since_drops_older_messages_and_tools_matches_tool_call_inputs() {
        let tool_call = serde_json::json!({
            "type": "assistant", "timestamp": "2026-09-05T00:00:00Z",
            "message": { "role": "assistant", "content": [
                { "type": "tool_use", "id": "t1", "name": "Skill",
                  "input": { "skill": "grok-search", "args": "read https://x.com/Needle/status/1" } },
            ] },
        })
        .to_string();
        let fake = Fake {
            stores: vec![jsonl(TranscriptSource::Claude, "/claude")],
            counts: Box::new(|_, _| {
                ["/claude/p/old.jsonl", "/claude/p/new.jsonl"]
                    .map(|path| FileMatchCount {
                        path: path.into(),
                        count: 1,
                    })
                    .into()
            }),
            lines: Box::new(move |_, path| {
                vec![if path.ends_with("old.jsonl") {
                    line("user", "user", "2026-08-01T00:00:00Z", None, "Needle")
                } else {
                    tool_call.clone()
                }]
            }),
            opencode: Box::new(|_| Ok(Vec::new())),
        };
        let run = |since: Option<&str>, tools: bool| {
            search_sessions(
                "x.com/needle",
                SearchOptions {
                    since: since.map(str::to_string),
                    tools,
                    ..SearchOptions::default()
                },
                &fake,
            )
            .unwrap()
            .matches
        };
        assert!(run(None, false).is_empty());
        let found = run(Some("2026-09-01"), true);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, "/claude/p/new.jsonl");
        assert_eq!(found[0].date, "2026-09-05");
        assert_eq!(found[0].snippets[0].role, "tool");
        assert!(
            found[0].snippets[0]
                .text
                .contains("Skill: grok-search read https://x.com/Needle/status/1")
        );

        let needle = |since: Option<&str>| {
            search_sessions(
                "Needle",
                SearchOptions {
                    since: since.map(str::to_string),
                    ..SearchOptions::default()
                },
                &fake,
            )
            .unwrap()
            .matches
            .into_iter()
            .map(|m| m.path)
            .collect::<Vec<_>>()
        };
        assert_eq!(needle(None), ["/claude/p/old.jsonl"]);
        assert!(needle(Some("2026-09-01")).is_empty());
        assert!(
            search_sessions(
                "Needle",
                SearchOptions {
                    since: Some("yesterday".into()),
                    ..SearchOptions::default()
                },
                &fake,
            )
            .unwrap_err()
            .contains("--since")
        );
    }

    #[test]
    fn tools_matches_an_error_a_tool_printed() {
        let tool_result = serde_json::json!({
            "type": "user", "timestamp": "2026-11-18T00:00:00Z",
            "message": { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "t1",
                  "content": "ruddr: unexpected run arguments \"say hi\"" },
            ] },
        })
        .to_string();
        let fake = Fake {
            stores: vec![jsonl(TranscriptSource::Claude, "/claude")],
            counts: Box::new(|_, _| {
                vec![FileMatchCount {
                    path: "/claude/p/s.jsonl".into(),
                    count: 1,
                }]
            }),
            lines: Box::new(move |_, _| vec![tool_result.clone()]),
            opencode: Box::new(|_| Ok(Vec::new())),
        };
        let run = |tools: bool| {
            search_sessions(
                "unexpected run arguments",
                SearchOptions {
                    tools,
                    ..SearchOptions::default()
                },
                &fake,
            )
            .unwrap()
            .matches
        };
        assert!(run(false).is_empty());
        let found = run(true);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].snippets[0].role, "tool");
        assert!(
            found[0].snippets[0]
                .text
                .contains("result: ruddr: unexpected run arguments")
        );
    }
}
