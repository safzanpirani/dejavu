//! Claude's cross-project Markdown memory corpus: `<root>/<project>/memory/*.md`,
//! plus the agent wiki's pages (`$WIKI_HOME/pages/*.md`). A port of `memory.ts`.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use serde::Serialize;

/// Where a searchable file comes from: a Claude memory file or an agent wiki page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    #[default]
    Memory,
    Wiki,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryFile {
    /// The Claude project key, or `wiki` for a wiki page.
    pub project: String,
    pub name: String,
    pub path: String,
    #[serde(skip)]
    pub source: Source,
}

impl MemoryFile {
    /// The file at `path`, named as a listing of `source` names it.
    pub fn at(path: &str, source: Source) -> MemoryFile {
        MemoryFile {
            project: match source {
                Source::Memory => project_from_path(path),
                Source::Wiki => "wiki".into(),
            },
            name: basename(path),
            path: path.to_string(),
            source,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryProject {
    pub project: String,
    pub path: String,
    pub files: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryMatch {
    pub project: String,
    pub name: String,
    pub path: String,
    pub count: usize,
    pub snippets: Vec<String>,
    /// The frontmatter `description`, when the file has one.
    pub description: Option<String>,
    /// The frontmatter `type` (top level or under `metadata`), when present.
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub source: Source,
}

impl MemoryMatch {
    /// How text output names the file: `project/name`, or `wiki:<slug>`.
    pub fn label(&self) -> String {
        match self.source {
            Source::Memory => format!("{}/{}", self.project, self.name),
            Source::Wiki => format!(
                "wiki:{}",
                self.name.strip_suffix(".md").unwrap_or(&self.name)
            ),
        }
    }
}

/// Which memory files a search reads and how many results it returns.
#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    pub limit: usize,
    pub snippets: usize,
    /// Case-insensitive substring of the project key.
    pub project: Option<String>,
    /// Exact frontmatter type, compared without case.
    pub kind: Option<String>,
    /// The wiki's page directory to search beside the memory root; `None`
    /// searches memory files only.
    pub wiki: Option<String>,
    /// Files under an `off` rule are not searched.
    pub rules: crate::memory_rules::Rules,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShownMemory {
    pub file: MemoryFile,
    pub content: String,
}

/// File access, replaceable in tests.
pub trait MemoryStore {
    /// Every `*/memory/*.md` file below `root`, as full paths.
    fn glob(&self, root: &str) -> Result<Vec<String>, String>;
    /// Every `*.md` file directly in the wiki's page directory, as full paths.
    /// `None` means the directory is missing, not that enumeration succeeded.
    fn glob_wiki(&self, _pages: &str) -> Result<Option<Vec<String>>, String> {
        Ok(None)
    }
    fn read(&self, path: &str) -> Result<String, String>;
    /// A file's size and modification time in nanoseconds, to skip unchanged
    /// files. `None` means unknown, and the caller reads the file.
    fn stat(&self, _path: &str) -> Option<(u64, i64)> {
        None
    }
}

/// The real filesystem, matching `Bun.Glob("*/memory/*.md")`: no dot entries
/// and no symbolic links, at either directory level or for the file.
pub struct Disk;

impl MemoryStore for Disk {
    fn stat(&self, path: &str) -> Option<(u64, i64)> {
        let metadata = std::fs::metadata(path).ok()?;
        let modified = metadata
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        Some((metadata.len(), i64::try_from(modified.as_nanos()).ok()?))
    }

    fn glob(&self, root: &str) -> Result<Vec<String>, String> {
        let entries = std::fs::read_dir(root).map_err(|error| fs_error(&error, root))?;
        let mut paths = Vec::new();
        for project in entries.flatten() {
            let project_name = project.file_name().to_string_lossy().into_owned();
            if project_name.starts_with('.') || !project.file_type().is_ok_and(|kind| kind.is_dir())
            {
                continue;
            }
            let memory = project.path().join("memory");
            if !std::fs::symlink_metadata(&memory).is_ok_and(|meta| meta.is_dir()) {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&memory) else {
                continue;
            };
            for file in files.flatten() {
                let name = file.file_name().to_string_lossy().into_owned();
                if name.starts_with('.')
                    || !name.ends_with(".md")
                    || !file.file_type().is_ok_and(|kind| kind.is_file())
                {
                    continue;
                }
                paths.push(join(root, &format!("{project_name}/memory/{name}")));
            }
        }
        paths.sort_by(|a, b| utf16_cmp(a, b));
        Ok(paths)
    }

    fn glob_wiki(&self, pages: &str) -> Result<Option<Vec<String>>, String> {
        let entries = match std::fs::read_dir(pages) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            result => result.map_err(|e| fs_error(&e, pages))?,
        };
        let mut paths = Vec::new();
        for file in entries {
            let file = file.map_err(|e| fs_error(&e, pages))?;
            let name = file.file_name();
            let name = name.to_string_lossy();
            if is_wiki_page_name(&name)
                && file.file_type().map_err(|e| fs_error(&e, pages))?.is_file()
            {
                paths.push(join(pages, &name));
            }
        }
        Ok(Some(paths))
    }

    fn read(&self, path: &str) -> Result<String, String> {
        let bytes = std::fs::read(path).map_err(|error| fs_error(&error, path))?;
        let text = String::from_utf8_lossy(&bytes);
        // Bun's text() decodes like TextDecoder, which drops a leading BOM.
        Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
    }
}

/// Node-style error text, as Bun reported a failed scan or read.
fn fs_error(error: &std::io::Error, path: &str) -> String {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT: no such file or directory",
        std::io::ErrorKind::PermissionDenied => "EACCES: permission denied",
        std::io::ErrorKind::NotADirectory => "ENOTDIR: not a directory",
        std::io::ErrorKind::IsADirectory => "EISDIR: is a directory",
        _ => return format!("{error}, open '{path}'"),
    };
    format!("{code}, open '{path}'")
}

/// `path.join(root, relative)` for the memory layout: separators collapse,
/// `.` segments drop, and `..` segments pop.
fn join(root: &str, relative: &str) -> String {
    let sep = std::path::MAIN_SEPARATOR;
    let combined = format!("{root}{sep}{relative}");
    let absolute = combined.starts_with(['/', '\\']);
    let mut parts: Vec<&str> = Vec::new();
    for part in combined.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            ".." if absolute => {}
            _ => parts.push(part),
        }
    }
    let joined = parts.join(&sep.to_string());
    if absolute {
        format!("{sep}{joined}")
    } else if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

/// The Claude root: `$CLAUDE_CONFIG_DIR/projects`, else `~/.claude/projects`.
/// This is the `claude` entry of `transcriptStoreRoots` in `source-registry.ts`.
pub fn default_memory_root() -> String {
    claude_projects_root(
        std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
        home_dir(),
    )
}

fn claude_projects_root(config_dir: Option<PathBuf>, home: PathBuf) -> String {
    let base = match config_dir {
        Some(dir) => absolute(&dir),
        None => home.join(".claude"),
    };
    base.join("projects").to_string_lossy().into_owned()
}

/// The agent wiki's page directory, `<wiki>/pages`. The wiki is `$WIKI_HOME`;
/// else the `WIKI_HOME` line of wiki-memory's settings file
/// (`$WIKI_CONFIG/env`, default `~/.config/wiki-memory/env`); else
/// `~/.local/share/agent-wiki`, or wiki-memory's default
/// `~/.local/share/wiki-memory/wiki` when only that one exists. An empty
/// `WIKI_HOME` skips the settings file, as it does for `wiki`.
pub fn default_wiki_pages() -> String {
    let home = home_dir();
    let wiki = match std::env::var_os("WIKI_HOME") {
        Some(dir) if !dir.is_empty() => expand_home(&dir.to_string_lossy(), &home),
        Some(_) => unset_wiki_home(&home, None),
        None => {
            let config = std::env::var_os("WIKI_CONFIG")
                .filter(|value| !value.is_empty())
                .map(|dir| expand_home(&dir.to_string_lossy(), &home))
                .unwrap_or_else(|| home.join(".config/wiki-memory"));
            let settings = std::fs::read_to_string(config.join("env")).ok();
            unset_wiki_home(&home, settings.as_deref())
        }
    };
    wiki.join("pages").to_string_lossy().into_owned()
}

/// The wiki when `WIKI_HOME` is not in the environment: the settings file's
/// value, else the first of the two default locations that exists.
fn unset_wiki_home(home: &Path, settings: Option<&str>) -> PathBuf {
    if let Some(dir) = settings.and_then(settings_wiki_home) {
        return expand_home(dir, home);
    }
    let agent_wiki = home.join(".local/share/agent-wiki");
    let wiki_memory = home.join(".local/share/wiki-memory/wiki");
    if !agent_wiki.is_dir() && wiki_memory.is_dir() {
        wiki_memory
    } else {
        agent_wiki
    }
}

/// `WIKI_HOME` from wiki-memory's settings file, read the way `wiki` reads
/// it: `KEY=VALUE` lines, the first `WIKI_HOME` line wins, one pair of outer
/// quotes is removed, and an empty value means unset.
fn settings_wiki_home(text: &str) -> Option<&str> {
    let value = text.lines().find_map(|line| {
        let (key, value) = line.trim().split_once('=')?;
        (key.trim() == "WIKI_HOME").then(|| value.trim())
    })?;
    let unquoted = match value.as_bytes() {
        [first, .., last] if first == last && matches!(first, b'"' | b'\'') => {
            &value[1..value.len() - 1]
        }
        _ => value,
    };
    (!unquoted.is_empty()).then_some(unquoted)
}

/// An absolute path, with a leading `~` or `~/` taken as `home`.
fn expand_home(dir: &str, home: &Path) -> PathBuf {
    match dir.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => absolute(Path::new(dir)),
    }
}

/// A wiki file that is a page: Markdown, not hidden, and not one of the
/// wiki's own index, log, or schema files.
fn is_wiki_page_name(name: &str) -> bool {
    !name.starts_with('.')
        && name.ends_with(".md")
        && !matches!(name, "index.md" | "log.md" | "SCHEMA.md")
}

pub(crate) fn absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    PathBuf::from(join(&joined.to_string_lossy(), ""))
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// The text before the first `/memory/` segment.
fn memory_dir_parent(path: &str) -> &str {
    let unix = path.find("/memory/");
    let windows = path.find("\\memory\\");
    match (unix, windows) {
        (Some(a), Some(b)) => &path[..a.min(b)],
        (Some(index), None) | (None, Some(index)) => &path[..index],
        (None, None) => path,
    }
}

pub(crate) fn project_from_path(path: &str) -> String {
    let parent = memory_dir_parent(path);
    parent
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(parent)
        .to_string()
}

fn basename(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

pub fn memory_files(root: &str, store: &dyn MemoryStore) -> Result<Vec<MemoryFile>, String> {
    let mut paths = store.glob(root)?;
    paths.sort_by(|a, b| utf16_cmp(a, b));
    Ok(paths
        .into_iter()
        .map(|path| MemoryFile {
            project: project_from_path(&path),
            name: basename(&path),
            path,
            source: Source::Memory,
        })
        .collect())
}

/// The pages directly in the wiki's page directory. Anything in a
/// subdirectory (an `inbox/` of notes not yet compiled) is not a page. Paths
/// compare in the platform's separator, so `/` and `\` both match on Windows.
pub fn wiki_pages(pages: &str, store: &dyn MemoryStore) -> Result<Option<Vec<MemoryFile>>, String> {
    let base = join(pages, "");
    let Some(listed) = store.glob_wiki(pages)? else {
        return Ok(None);
    };
    let mut paths: Vec<String> = listed
        .into_iter()
        .filter(|path| {
            join(path, "")
                .strip_prefix(base.as_str())
                .and_then(|rest| rest.strip_prefix(['/', '\\']))
                .is_some_and(|name| !name.contains(['/', '\\']) && is_wiki_page_name(name))
        })
        .collect();
    paths.sort_by(|a, b| utf16_cmp(a, b));
    Ok(Some(
        paths
            .into_iter()
            .map(|path| MemoryFile {
                project: "wiki".into(),
                name: basename(&path),
                path,
                source: Source::Wiki,
            })
            .collect(),
    ))
}

/// Every file a memory search reads: the memory files, then the wiki pages.
pub fn corpus(
    root: &str,
    wiki: Option<&str>,
    store: &dyn MemoryStore,
) -> Result<(Vec<MemoryFile>, Option<String>), String> {
    let mut files = memory_files_beside_wiki(root, wiki, store)?;
    if let Some(pages) = wiki {
        match wiki_pages(pages, store) {
            Ok(Some(listed)) => files.extend(listed),
            Ok(None) => (),
            Err(error) => return Ok((files, Some(error))),
        }
    }
    Ok((files, None))
}

/// The memory files under `root`. When the wiki is read too, a missing
/// `root` holds no files instead of failing: someone who keeps only a wiki
/// has no Claude Code memory folder.
pub fn memory_files_beside_wiki(
    root: &str,
    wiki: Option<&str>,
    store: &dyn MemoryStore,
) -> Result<Vec<MemoryFile>, String> {
    match memory_files(root, store) {
        Err(error) if wiki.is_some() && error.starts_with("ENOENT") => Ok(Vec::new()),
        result => result,
    }
}

pub fn list_memories(root: &str, store: &dyn MemoryStore) -> Result<Vec<MemoryProject>, String> {
    let mut grouped: Vec<MemoryProject> = Vec::new();
    for file in memory_files(root, store)? {
        match grouped
            .iter_mut()
            .find(|project| project.project == file.project)
        {
            Some(project) => project.files += 1,
            None => {
                let sep = if file.path.contains("/memory/") {
                    "/"
                } else {
                    "\\"
                };
                grouped.push(MemoryProject {
                    path: format!("{}{sep}memory", memory_dir_parent(&file.path)),
                    project: file.project,
                    files: 1,
                })
            }
        }
    }
    grouped.sort_by(|a, b| locale_compare(&a.project, &b.project));
    Ok(grouped)
}

/// The fields memory and wiki frontmatter carry, plus the line where the body starts.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Frontmatter {
    pub(crate) name: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) kind: Option<String>,
    /// Wiki fields: `title`, `summary`, `kind`, and `scope` paths.
    pub(crate) title: Option<String>,
    pub(crate) summary: Option<String>,
    pub(crate) page_kind: Option<String>,
    pub(crate) scope: Vec<String>,
    pub(crate) body_start: usize,
}

impl Frontmatter {
    /// The name, description, and type a search reports for a file of `source`.
    pub(crate) fn described(&self, source: Source) -> (Option<&str>, Option<&str>, Option<&str>) {
        match source {
            Source::Memory => (
                self.name.as_deref(),
                self.description.as_deref(),
                self.kind.as_deref(),
            ),
            Source::Wiki => (
                self.title.as_deref(),
                self.summary.as_deref().or(self.description.as_deref()),
                self.page_kind.as_deref(),
            ),
        }
    }
}

/// The lines after a top-level key that belong to its value: indented lines
/// and `- ` list items.
fn continuation<'a>(rest: &'a [&'a str]) -> impl Iterator<Item = &'a str> {
    rest.iter()
        .take_while(|line| line.starts_with([' ', '\t']) || line.starts_with("- "))
        .copied()
}

/// Reads a leading `---` block line by line: `name`, `description`, and the
/// wiki fields at the top level, `type` at any depth (Claude nests it under
/// `metadata`).
pub(crate) fn frontmatter(lines: &[&str]) -> Frontmatter {
    let mut front = Frontmatter::default();
    if lines.first().map(|line| line.trim()) != Some("---") {
        return front;
    }
    let Some(end) = lines.iter().skip(1).position(|line| line.trim() == "---") else {
        return front;
    };
    let block = &lines[1..=end];
    for (index, line) in block.iter().enumerate() {
        let trimmed = line.trim_start();
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let value = unquote(value.trim());
        let top_level = trimmed.len() == line.len();
        let rest = &block[index + 1..];
        match key.trim() {
            "scope" if top_level => {
                front.scope = if value.is_empty() {
                    continuation(rest)
                        .filter_map(|line| line.trim().strip_prefix('-'))
                        .map(|item| unquote(item.trim()).to_string())
                        .filter(|item| !item.is_empty())
                        .collect()
                } else {
                    value
                        .strip_prefix('[')
                        .and_then(|inner| inner.strip_suffix(']'))
                        .unwrap_or(value)
                        .split(',')
                        .map(|item| unquote(item.trim()).to_string())
                        .filter(|item| !item.is_empty())
                        .collect()
                }
            }
            _ if value.is_empty() => {}
            "name" if top_level => front.name = Some(value.into()),
            "description" if top_level => front.description = Some(value.into()),
            "title" if top_level => front.title = Some(value.into()),
            "summary" if top_level => front.summary = Some(value.into()),
            "kind" if top_level => front.page_kind = Some(value.into()),
            "type" if front.kind.is_none() => front.kind = Some(value.into()),
            _ => {}
        }
    }
    front.body_start = end + 2;
    front
}

/// The phrase that gates a memory file: it is read only on that trigger.
pub(crate) const GATE_MARKER: &str = "do not read unless";

/// True when the gate phrase appears in one of the named top-level
/// frontmatter fields. The block is scanned line by line, so a marker in a
/// YAML block scalar (`description: >`) or a continuation line still counts.
pub(crate) fn marker_in_fields(lines: &[&str], fields: &[&str]) -> bool {
    if lines.first().map(|line| line.trim()) != Some("---") {
        return false;
    }
    let Some(end) = lines.iter().skip(1).position(|line| line.trim() == "---") else {
        return false;
    };
    // A top-level `key:` line starts a field; indented lines continue it.
    // YAML folds those lines into one value, so the marker may span them.
    let mut in_field = false;
    let mut text = String::new();
    for line in &lines[1..=end] {
        if !line.starts_with([' ', '\t'])
            && let Some((key, _)) = line.split_once(':')
        {
            in_field = fields.contains(&key.trim());
            text.push('\n');
        }
        if in_field {
            for word in line.split_whitespace() {
                text.push_str(&word.to_lowercase());
                text.push(' ');
            }
        }
    }
    text.contains(GATE_MARKER)
}

/// Why a wiki page is never searched or sent. Fails closed, without a YAML
/// parser: the page is `gated` when its file name or frontmatter block holds
/// the gate phrase, or the block has a `gated` key in any spelling and with
/// any value (`gated:`, `"gated":`, `{gated: no}`). It is `malformed` when the
/// frontmatter is missing, never closes, or has a line that is not
/// `key: value`, a list item, an indented continuation, a comment, or blank.
pub(crate) fn wiki_skip_reason(file_name: &str, lines: &[&str]) -> Option<&'static str> {
    if !is_wiki_page_name(file_name) {
        return Some("index");
    }
    if fold(file_name).contains(GATE_MARKER) {
        return Some("gated");
    }
    if lines.first().map(|line| line.trim()) != Some("---") {
        return Some("malformed");
    }
    let Some(end) = lines.iter().skip(1).position(|line| line.trim() == "---") else {
        return Some("malformed");
    };
    let block = &lines[1..=end];
    let text = block.join("\n").to_lowercase();
    if fold(&text).contains(GATE_MARKER) || has_gated_key(&text) {
        return Some("gated");
    }
    if !block.iter().all(|line| plain_frontmatter_line(line)) {
        return Some("malformed");
    }
    None
}

/// Lowercase words joined by single spaces, so a phrase split over folded
/// YAML lines or doubled spaces still matches.
fn fold(text: &str) -> String {
    text.split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A gate key in a flow mapping or at any depth, including a damaged
/// declaration like `  gated private` that would otherwise pass as a continuation.
fn has_gated_key(text: &str) -> bool {
    if text
        .lines()
        .any(|line| line.split_whitespace().next() == Some("gated"))
    {
        return true;
    }
    text.match_indices("gated").any(|(at, word)| {
        let boundary = text[..at]
            .chars()
            .next_back()
            .is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_' || ch == '-'));
        let rest = text[at + word.len()..]
            .trim_start_matches(['"', '\''])
            .trim_start();
        boundary && rest.starts_with(':')
    })
}

/// A frontmatter line of the shapes wiki pages use: blank, a comment, an
/// indented continuation, a list item, or a plain `key: value`.
fn plain_frontmatter_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || line.starts_with([' ', '\t'])
        || trimmed == "-"
        || trimmed.starts_with("- ")
    {
        return true;
    }
    let Some((key, value)) = line.split_once(':') else {
        return false;
    };
    let key = unquote(key.trim_end());
    !key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ' '))
        && (value.is_empty() || value.starts_with([' ', '\t']))
}

/// Whether a file passes the `--project` and `--type` filters. A wiki page
/// is in a project when `wiki` or one of its scope paths, as written or as a
/// Claude project key (`/a/b.c` is `-a-b-c`), contains the wanted text.
pub(crate) fn passes_filters(
    file: &MemoryFile,
    front: &Frontmatter,
    options: &SearchOptions,
) -> bool {
    let project = options.project.as_deref().map(str::to_lowercase);
    let in_project = project.as_deref().is_none_or(|wanted| match file.source {
        Source::Memory => file.project.to_lowercase().contains(wanted),
        Source::Wiki => {
            "wiki".contains(wanted)
                || front.scope.iter().any(|path| {
                    let path = path.to_lowercase();
                    let key: String = path
                        .chars()
                        .map(|ch| if ch.is_alphanumeric() { ch } else { '-' })
                        .collect();
                    path.contains(wanted) || key.contains(wanted)
                })
        }
    });
    in_project
        && options.kind.as_deref().is_none_or(|wanted| {
            front
                .described(file.source)
                .2
                .is_some_and(|kind| kind.eq_ignore_ascii_case(wanted))
        })
}

fn unquote(value: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

/// Every whitespace-separated term must occur in a file, case-insensitively.
/// Files rank by terms found in the file name, frontmatter `name` (a wiki
/// page's `title`), and `description` (`summary`), then the exact phrase,
/// then occurrences (capped per term). Snippets come from body lines, most
/// distinct terms first. Gated wiki pages are never read.
pub fn search_memories(
    query: &str,
    root: &str,
    options: &SearchOptions,
    store: &dyn MemoryStore,
) -> Result<(Vec<MemoryMatch>, Option<String>), String> {
    let mut terms: Vec<String> = Vec::new();
    for term in query.split_whitespace().map(str::to_lowercase) {
        if !terms.contains(&term) {
            terms.push(term);
        }
    }
    if terms.is_empty() {
        return Err("memory search needs at least one term".into());
    }
    let phrase = (terms.len() > 1).then(|| terms.join(" "));
    let project = options.project.as_deref().map(str::to_lowercase);
    let mut ranked = Vec::new();
    let (files, wiki_error) = corpus(root, options.wiki.as_deref(), store)?;
    for file in files {
        if file.source == Source::Memory
            && project
                .as_deref()
                .is_some_and(|wanted| !file.project.to_lowercase().contains(wanted))
        {
            continue;
        }
        if options.rules.action_for(&file) == Some(crate::memory_rules::Action::Off) {
            continue;
        }
        let Ok(text) = store.read(&file.path) else {
            continue;
        };
        let lower = text.to_lowercase();
        let counts: Vec<usize> = terms
            .iter()
            .map(|term| lower.matches(term).count())
            .collect();
        if counts.contains(&0) {
            continue;
        }
        let lines = lines_of(&text);
        let front = frontmatter(&lines);
        if file.source == Source::Wiki && wiki_skip_reason(&file.name, &lines).is_some() {
            continue;
        }
        if !passes_filters(&file, &front, options) {
            continue;
        }
        let (name, description, kind) = front.described(file.source);
        let label = format!("{} {}", file.name, name.unwrap_or("")).to_lowercase();
        let description_lower = description.unwrap_or("").to_lowercase();
        let mut score: usize = terms
            .iter()
            .zip(&counts)
            .map(|(term, count)| {
                4 * usize::from(label.contains(term))
                    + 2 * usize::from(description_lower.contains(term))
                    + count.min(&5)
            })
            .sum();
        if phrase
            .as_deref()
            .is_some_and(|phrase| lower.contains(phrase))
        {
            score += 5;
        }
        let mut matching: Vec<(usize, &str)> = lines[front.body_start.min(lines.len())..]
            .iter()
            .filter_map(|line| {
                let line_lower = line.to_lowercase();
                let hits = terms
                    .iter()
                    .filter(|term| line_lower.contains(*term))
                    .count();
                (hits > 0).then_some((hits, *line))
            })
            .collect();
        matching.sort_by_key(|(hits, _)| std::cmp::Reverse(*hits));
        ranked.push((
            score,
            MemoryMatch {
                project: file.project,
                name: file.name,
                path: file.path,
                count: counts.iter().sum(),
                snippets: matching
                    .into_iter()
                    .take(options.snippets)
                    .map(|(_, line)| line.to_string())
                    .collect(),
                description: description.map(str::to_string),
                kind: kind.map(str::to_string),
                source: file.source,
            },
        ));
    }
    ranked.sort_by(|(a_score, a), (b_score, b)| {
        b_score
            .cmp(a_score)
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| locale_compare(&a.path, &b.path))
    });
    Ok((
        ranked
            .into_iter()
            .take(options.limit)
            .map(|(_, found)| found)
            .collect(),
        wiki_error,
    ))
}

/// The lines of a memory file, as search and chunking split them.
pub(crate) fn lines_of(text: &str) -> Vec<&str> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

/// A result row for a file that matched by meaning: no term counts, and the
/// given passage lines as snippets. `None` when the file can no longer be
/// read, fails the frontmatter type filter, or is a wiki page that is now gated.
pub fn semantic_match(
    path: &str,
    source: Source,
    passage: &str,
    options: &SearchOptions,
    store: &dyn MemoryStore,
) -> Option<MemoryMatch> {
    let text = store.read(path).ok()?;
    let lines = lines_of(&text);
    let file = MemoryFile::at(path, source);
    let front = frontmatter(&lines);
    if source == Source::Wiki && wiki_skip_reason(&file.name, &lines).is_some() {
        return None;
    }
    if !passes_filters(&file, &front, options) {
        return None;
    }
    let (_, description, kind) = front.described(source);
    Some(MemoryMatch {
        description: description.map(str::to_string),
        kind: kind.map(str::to_string),
        project: file.project,
        name: file.name,
        path: file.path,
        count: 0,
        snippets: passage
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.trim().is_empty())
            .take(options.snippets)
            .map(str::to_string)
            .collect(),
        source,
    })
}

pub fn show_memory(
    selector: &str,
    root: &str,
    store: &dyn MemoryStore,
) -> Result<ShownMemory, String> {
    let wiki_hint = selector
        .strip_prefix("wiki:")
        .filter(|slug| !slug.is_empty())
        .map(|slug| format!("use wiki read {slug} to open this wiki page"));
    let files = match memory_files(root, store) {
        Err(error) if error.starts_with("ENOENT") && wiki_hint.is_some() => {
            return Err(wiki_hint.unwrap());
        }
        result => result?,
    };
    let candidates: Vec<&MemoryFile> = match files.iter().find(|file| file.path == selector) {
        Some(exact) => vec![exact],
        None => files
            .iter()
            .filter(|file| {
                file.project == selector
                    || format!("{}/{}", file.project, file.name) == selector
                    || file.project.contains(selector)
            })
            .collect(),
    };
    if candidates.is_empty() {
        return Err(wiki_hint.unwrap_or_else(|| format!("no Claude memory matches '{selector}'")));
    }
    let chosen = if candidates.len() == 1 {
        Some(candidates[0])
    } else {
        candidates
            .iter()
            .copied()
            .find(|file| file.name == "MEMORY.md")
    };
    let Some(chosen) = chosen else {
        return Err(format!(
            "memory selector '{selector}' is ambiguous; use a project/name from 'dejavu memory list --files'"
        ));
    };
    let content = store.read(&chosen.path)?;
    Ok(ShownMemory {
        file: chosen.clone(),
        content,
    })
}

/// JavaScript's default `Array.prototype.sort` order: UTF-16 code units.
pub fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// `a.localeCompare(b)` under ICU's root collation, for the ASCII text that
/// Claude project keys and memory paths contain: punctuation, then digits,
/// then letters with case ignored; ties go to lowercase first, left to right.
/// Other characters sort after ASCII by code point.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    const ORDER: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789";
    let primary = |ch: char| -> u32 {
        if ch.is_ascii_alphabetic() {
            100 + (ch.to_ascii_lowercase() as u32 - 'a' as u32)
        } else if let Some(index) = ORDER.find(ch).filter(|_| ch.is_ascii()) {
            index as u32
        } else if (ch as u32) < 32 || ch as u32 == 127 {
            0
        } else {
            1000 + ch as u32
        }
    };
    let tertiary = |ch: char| u8::from(ch.is_ascii_uppercase());
    a.chars()
        .map(primary)
        .cmp(b.chars().map(primary))
        .then_with(|| a.chars().map(tertiary).cmp(b.chars().map(tertiary)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Fake {
        files: HashMap<String, String>,
    }

    impl MemoryStore for Fake {
        fn glob(&self, _root: &str) -> Result<Vec<String>, String> {
            Ok(self.files.keys().cloned().collect())
        }
        fn read(&self, path: &str) -> Result<String, String> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| "missing".into())
        }
    }

    fn fake() -> Fake {
        let files = [
            (
                "/mem/-Users-me-Development-a/memory/MEMORY.md",
                "# Index\n- production deploy notes",
            ),
            (
                "/mem/-Users-me-Development-a/memory/deploy.md",
                "Production deploy passed.\nproduction stayed healthy.",
            ),
            (
                "/mem/-Users-me-Development-b/memory/MEMORY.md",
                "# Index\n- unrelated",
            ),
        ];
        Fake {
            files: files
                .iter()
                .map(|(path, text)| (path.to_string(), text.to_string()))
                .collect(),
        }
    }

    #[test]
    fn lists_projects_and_file_counts() {
        assert_eq!(
            list_memories("/mem", &fake()).unwrap(),
            vec![
                MemoryProject {
                    project: "-Users-me-Development-a".into(),
                    path: "/mem/-Users-me-Development-a/memory".into(),
                    files: 2
                },
                MemoryProject {
                    project: "-Users-me-Development-b".into(),
                    path: "/mem/-Users-me-Development-b/memory".into(),
                    files: 1
                },
            ]
        );
    }

    fn options() -> SearchOptions {
        SearchOptions {
            limit: 20,
            snippets: 3,
            ..SearchOptions::default()
        }
    }

    #[test]
    fn searches_every_project_and_ranks_by_occurrence_count() {
        let (result, _) = search_memories("production", "/mem", &options(), &fake()).unwrap();
        let ranked: Vec<(&str, usize)> =
            result.iter().map(|m| (m.name.as_str(), m.count)).collect();
        assert_eq!(ranked, [("deploy.md", 2), ("MEMORY.md", 1)]);
        assert_eq!(
            result[0].snippets,
            ["Production deploy passed.", "production stayed healthy."]
        );
        assert!(
            search_memories("  ", "/mem", &options(), &fake())
                .unwrap_err()
                .contains("at least one term")
        );
    }

    fn fact(name: &str, description: &str, kind: &str, body: &str) -> String {
        format!(
            "---\nname: {name}\ndescription: \"{description}\"\nmetadata:\n  type: {kind}\n---\n\n{body}"
        )
    }

    fn corpus() -> Fake {
        let files = [
            (
                "/mem/-Users-me-api/memory/staging-deploy.md",
                fact(
                    "staging-deploy",
                    "Deploy the API to staging",
                    "reference",
                    "Run the pipeline.\nThe deploy waits for staging health.",
                ),
            ),
            (
                "/mem/-Users-me-web/memory/notes.md",
                fact(
                    "notes",
                    "Assorted notes",
                    "project",
                    "deploy deploy deploy deploy deploy deploy\nstaging later",
                ),
            ),
            (
                "/mem/-Users-me-web/memory/deploy-only.md",
                "deploy without the other word".to_string(),
            ),
        ];
        Fake {
            files: files
                .into_iter()
                .map(|(path, text)| (path.to_string(), text))
                .collect(),
        }
    }

    #[test]
    fn every_term_must_match_and_frontmatter_hits_outrank_body_counts() {
        let (result, _) = search_memories("Staging DEPLOY", "/mem", &options(), &corpus()).unwrap();
        let names: Vec<&str> = result.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["staging-deploy.md", "notes.md"]);
        assert_eq!(
            result[0].description.as_deref(),
            Some("Deploy the API to staging")
        );
        assert_eq!(result[0].kind.as_deref(), Some("reference"));
        // Frontmatter lines never become snippets; lines with both terms lead.
        assert_eq!(result[0].snippets, ["The deploy waits for staging health."]);
        let json = serde_json::to_value(&result[0]).unwrap();
        assert_eq!(json["type"], "reference");
    }

    #[test]
    fn project_and_type_filters_narrow_the_corpus() {
        let by_project = SearchOptions {
            project: Some("ME-WEB".into()),
            ..options()
        };
        let names: Vec<String> = search_memories("deploy", "/mem", &by_project, &corpus())
            .unwrap()
            .0
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(names, ["notes.md", "deploy-only.md"]);
        let by_type = SearchOptions {
            kind: Some("Reference".into()),
            ..options()
        };
        let names: Vec<String> = search_memories("deploy", "/mem", &by_type, &corpus())
            .unwrap()
            .0
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(names, ["staging-deploy.md"]);
        let with_off = SearchOptions {
            rules: crate::memory_rules::Rules::parse("off /mem/**/notes.md", "/h").unwrap(),
            ..by_project
        };
        let names: Vec<String> = search_memories("deploy", "/mem", &with_off, &corpus())
            .unwrap()
            .0
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(names, ["deploy-only.md"]);
    }

    #[test]
    fn frontmatter_needs_a_closing_fence() {
        let lines = ["---", "name: x", "body"];
        assert_eq!(frontmatter(&lines), Frontmatter::default());
        let lines = ["---", "name: 'x'", "type: user", "---", "body"];
        let front = frontmatter(&lines);
        assert_eq!(front.name.as_deref(), Some("x"));
        assert_eq!(front.kind.as_deref(), Some("user"));
        assert_eq!(front.body_start, 4);
    }

    #[test]
    fn shows_the_project_index_by_a_unique_project_substring() {
        let result = show_memory("Development-a", "/mem", &fake()).unwrap();
        assert_eq!(result.file.name, "MEMORY.md");
        assert!(result.content.contains("production deploy notes"));
        assert!(
            show_memory("nothing", "/mem", &fake())
                .unwrap_err()
                .contains("no Claude memory matches")
        );
        let deploy = show_memory("-Users-me-Development-a/deploy.md", "/mem", &fake()).unwrap();
        assert_eq!(deploy.file.name, "deploy.md");
    }

    #[test]
    fn json_keys_follow_the_typescript_order() {
        let shown = show_memory("Development-b", "/mem", &fake()).unwrap();
        assert_eq!(
            serde_json::to_string(&shown).unwrap(),
            r##"{"file":{"project":"-Users-me-Development-b","name":"MEMORY.md","path":"/mem/-Users-me-Development-b/memory/MEMORY.md"},"content":"# Index\n- unrelated"}"##
        );
    }

    #[test]
    fn collates_like_icu_root() {
        let mut keys = vec![
            "-Users-b",
            "-Users-B",
            "-Users-a",
            "-Users-_x",
            "-Users-.x",
            "-Users-1",
            "-Users-ab",
            "-Users-a-b",
            "-users-a",
            "-Users-z",
        ];
        keys.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(
            keys,
            [
                "-Users-_x",
                "-Users-.x",
                "-Users-1",
                "-users-a",
                "-Users-a",
                "-Users-a-b",
                "-Users-ab",
                "-Users-b",
                "-Users-B",
                "-Users-z"
            ]
        );
        assert_eq!(locale_compare("Ab", "aB"), Ordering::Greater);
        assert_eq!(locale_compare("a1", "a-1"), Ordering::Greater);
    }

    #[test]
    fn claude_root_comes_from_the_config_dir_or_home() {
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(
            claude_projects_root(None, PathBuf::from("/home/me")),
            format!("/home/me{sep}.claude{sep}projects")
        );
        // `resolve` normalizes the configured directory; a Windows path needs a drive.
        #[cfg(unix)]
        {
            let root = claude_projects_root(
                Some(PathBuf::from("/etc/./claude/")),
                PathBuf::from("/home/me"),
            );
            assert_eq!(root, "/etc/claude/projects");
        }
    }

    #[cfg(unix)]
    #[test]
    fn disk_glob_skips_dot_entries_and_symlinks() {
        let root = std::env::temp_dir().join(format!("dejavu-memory-glob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["a/memory", ".h/memory", "real/memory", "b/memory/dir.md"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for (file, text) in [
            ("a/memory/x.md", "x"),
            ("a/memory/.y.md", "y"),
            (".h/memory/z.md", "z"),
            ("real/memory/r.md", "r"),
        ] {
            std::fs::write(root.join(file), text).unwrap();
        }
        std::fs::write(root.join("b/memory/bom.md"), "\u{feff}bom").unwrap();
        std::os::unix::fs::symlink("../../a/memory/x.md", root.join("b/memory/link.md")).unwrap();
        std::os::unix::fs::symlink("real", root.join("c")).unwrap();
        let root_text = root.to_string_lossy().into_owned();
        let found: Vec<String> = Disk
            .glob(&root_text)
            .unwrap()
            .iter()
            .map(|path| path[root_text.len() + 1..].to_string())
            .collect();
        assert_eq!(
            found,
            ["a/memory/x.md", "b/memory/bom.md", "real/memory/r.md"]
        );
        assert_eq!(
            Disk.read(&format!("{root_text}/b/memory/bom.md")).unwrap(),
            "bom"
        );
        assert_eq!(
            Disk.glob(&format!("{root_text}/missing")).unwrap_err(),
            format!("ENOENT: no such file or directory, open '{root_text}/missing'")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn settings_file_wiki_home_is_read_like_wiki_reads_it() {
        let read = settings_wiki_home;
        assert_eq!(read("WIKI_MODEL=x\nWIKI_HOME=~/w\n"), Some("~/w"));
        assert_eq!(
            read("  WIKI_HOME = \"/a b\"  \nWIKI_HOME=/later"),
            Some("/a b")
        );
        assert_eq!(read("WIKI_HOME='/q'"), Some("/q"));
        assert_eq!(read("# WIKI_HOME=/c\n#WIKI_HOME=/d"), None);
        assert_eq!(read("WIKI_HOME=\nWIKI_HOME=/ignored"), None);
        assert_eq!(read("WIKI_HOME_X=/y"), None);
    }

    #[cfg(unix)]
    #[test]
    fn wiki_home_without_the_variable() {
        let home = std::env::temp_dir().join(format!("dejavu-wiki-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let agent_wiki = home.join(".local/share/agent-wiki");
        let wiki_memory = home.join(".local/share/wiki-memory/wiki");
        assert_eq!(unset_wiki_home(&home, None), agent_wiki);
        std::fs::create_dir_all(&wiki_memory).unwrap();
        assert_eq!(unset_wiki_home(&home, None), wiki_memory);
        std::fs::create_dir_all(&agent_wiki).unwrap();
        assert_eq!(unset_wiki_home(&home, None), agent_wiki);
        assert_eq!(
            unset_wiki_home(&home, Some("WIKI_HOME=~/notes")),
            home.join("notes")
        );
        assert_eq!(
            unset_wiki_home(&home, Some("WIKI_HOME=/srv/wiki")),
            PathBuf::from("/srv/wiki")
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_wiki_without_claude_memory_is_still_searched() {
        let root = std::env::temp_dir().join(format!("dejavu-wiki-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pages = root.join("wiki/pages");
        std::fs::create_dir_all(&pages).unwrap();
        std::fs::write(
            pages.join("backup.md"),
            "---\ntitle: Backup\n---\nnightly\n",
        )
        .unwrap();
        let missing = root.join("claude/projects").to_string_lossy().into_owned();
        let pages = pages.to_string_lossy().into_owned();
        let (files, warning) = super::corpus(&missing, Some(&pages), &Disk).unwrap();
        assert!(warning.is_none());
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].source, Source::Wiki);
        assert!(super::corpus(&missing, None, &Disk).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
