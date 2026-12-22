# Changelog

## Unreleased

- `query` and `profile --explain` say why Codex refused to start, for example that it is not logged in or cannot read its config. They used to print only the exit code and a hint to check the login and the model. Other Codex stderr stays hidden because it can contain the transcript.
- Sessions run inside T3 Code (omp, Claude and Codex threads) read as what the user typed. T3 wraps every user message in its own instructions, runtime and workspace blocks; search, show, recall and the index now keep only the `<user_request>` text, so a search no longer matches T3's boilerplate in every T3 session and snippets show the request. The index rebuilds once (schema 12).

## 0.7.1

- A `memory embed` or `memory search` that was killed or crashed no longer blocks embedding for 30 minutes. The next run sees that the process holding the embedding lock is gone and takes the lock over at once; it used to skip with "another dejavu process is embedding memory" until the lock expired.
- Wiki pages are found on Windows when the store reports their paths with `/`. The page check compared them against a folder path joined with `\` and dropped every page.

## 0.7.0

- `memory search` and `memory embed` find a [wiki-memory](https://github.com/safzanpirani/wiki-memory) wiki without `WIKI_HOME`. When the variable is unset, dejavu reads the `WIKI_HOME` line of wiki-memory's settings file (`$WIKI_CONFIG/env`, default `~/.config/wiki-memory/env`), then uses `~/.local/share/agent-wiki`, or `~/.local/share/wiki-memory/wiki` when only that one exists.
- `memory search` and `memory embed` work without a Claude Code memory folder. A missing `~/.claude/projects` (or `--root`) used to stop them before they read the wiki; it now counts as no memory files. `memory list` and `memory show` still report it.
- `search` takes `-p`/`--project SUBSTR` like `find`, and returns only transcripts whose project path contains it. It tests the project each result shows, the matching message's working directory where the transcript records one. The filter applies before the result limit, so `-n 5` still returns five matches from that project. It used to reject the flag. Indexed `find --project` also matches an omp project written with hyphens for slashes, as its direct scan already did.
- `dejavu memory embed` and `memory search` never store a memory file or wiki page whose path looks like it holds a credential, and drop rows an older version stored for one. A passage is checked again right before each request to the embeddings provider (each group, each rate-limit retry, each batch), so one another process edited, removed or withheld meanwhile is not sent. A sync writes under SQLite's write lock and re-checks each file's size and mtime there: a file edited after the sync read it loses its unsent passages and is read again by the next sync, instead of an older read overwriting a newer one. A file last skipped (gated, unreadable, ignored) is read again on every sync, so a page that reads again gets its passages back.
- `dejavu memory embed` identifies a passage by its text alone. A page whose title, summary or description changed keeps its vectors instead of re-embedding every passage, which the agent wiki's nightly fold caused on about a third of the pages it edited. An existing index moves its passages to the new hash on first open, without re-embedding.
- `dejavu memory search` and `memory embed` follow rules in `~/.config/dejavu/memory-rules` (`DEJAVU_MEMORY_RULES` moves it): `off <pattern>` stops searching and embedding a file and keeps its vectors, `skip <pattern>` drops its vectors and keeps it in keyword search, and `freeze <pattern>` keeps its vectors without re-embedding its edits. Patterns are path globs or `wiki:<slug glob>`; the last matching line wins. `memory embed --status` prints how many files each action covers.
- `search --tools` also matches tool results, so an error message or other output a command printed is found, not only the call that ran it. A result snippet reads `<tool> result: <output>`.
- `show` and `transcript` JSON carry the session's `address`, and their stderr summary line ends with it, like the other commands.
- Results carry a session address, `dejavu://<harness>/<id>`, in the `address` field of `search`, `find`, `recall`, and `last` JSON and on an `Address:` line in text output. `show`, `transcript`, `query`, `profile`, and `last` accept one wherever they take a locator. The address names the session by harness and id, so it stays valid when the transcript file moves. A subagent's transcript is `dejavu://<harness>/<id>/<path under the session>`, and `transcript` starts at event N for an address ending in `#event-N`.
- `dejavu memory search` and `dejavu memory embed` also cover the agent wiki's pages (`$WIKI_HOME/pages`, default `~/.local/share/agent-wiki/pages`), by keyword and by meaning. Wiki results carry `source: wiki`, print as `wiki:<slug>`, and list ahead of memory files; `-p` matches a page's `scope` and `--type` its `kind`. A page with a `gated` key in any spelling, `DO NOT READ UNLESS` in its name or frontmatter, or frontmatter that is missing or not plain `key: value` lines is never read, searched, or sent, and files outside `pages/` are skipped. A run sends only passages under the memory root and wiki directory it synced. `memory embed` JSON gains a `wiki` object with the pages' queue counts, and search JSON gains `source` (`memory` or `wiki`).
- `dejavu memory search` can match by meaning. Store an embeddings API key in `~/.config/dejavu/embed-key` (or `DEJAVU_EMBED_KEY`) and run `dejavu memory embed`; searches then also return notes worded differently from the query, merged with the keyword results by reciprocal rank. Each JSON result gains `match` (`keyword`, `semantic`, or `both`) and, for semantic matches, `similarity`. The default provider is Gemini (`gemini-embedding-2`, 768 dimensions, Batch API when the key has it); `DEJAVU_EMBED_BASE_URL`, `DEJAVU_EMBED_MODEL`, and `DEJAVU_EMBED_DIMS` select any OpenAI-compatible endpoint. Passages are tracked by content hash, so only new or edited text is sent and an edited passage can never return its old wording. `MEMORY.md` indexes, gated files (`DO NOT READ UNLESS …`), and passages that look like credentials are never sent. Vectors live in the index database, outside its schema version, and survive rebuilds. Without a key nothing changes and nothing is sent; `--no-semantic` forces keyword-only search.
- `dejavu memory embed` embeds memory (`--now` skips the Batch API, `--status` reports the queue without sending, `--retry-failed` requeues rejected passages). `dejavu index update` also moves the embedding queue when a key is stored. The key file may hold a pool of keys, one per line; a rate-limited key hands over to the next. Only one process embeds at a time, and a search with a bad `DEJAVU_EMBED_*` setting falls back to keyword results with a note.
- Only one dejavu process moves the embedding queue at a time; a second one skips with a note, so the hourly sync and a search never send the same passages twice.

## 0.6.6

- `dejavu last` finds the session a user pasted from. When a prompt in your own session holds lines of an earlier session's reply (a "continue this chat" message with the old summary under it), `last` picks the session whose assistant replies contain at least two of those lines, in any project, and prints "Picked by pasted text". Words are compared, so rendered markdown, indentation, and terminal wrapping do not break the match. `last --said TEXT` runs the same lookup on text you give. Without a match, or with `-p`/`--anywhere`, `last` picks by recency as before.
- `last` and `pack` skip the running omp session, which omp names in `PI_SESSION_FILE` and `PI_SESSION_ID`. `last` used to return the session that asked.
- `last` no longer lists omp and pi subagent transcripts (`<session>/<Agent>.jsonl`) as sessions.
- A session with an undated message no longer sorts as the newest in `last`. The date `unknown` compared above every real date.
- Claude Code's `api-request-blob` rows are no longer indexed as user messages. Newer Claude Code versions log each API request's prompt (system reminders, CLAUDE.md) this way, without a timestamp.
- `last "a quoted sentence"` treats the sentence as separate words, like unquoted terms. It used to require the exact phrase.
- `show`, `transcript`, `query`, and `profile` accept a unique session id prefix of 8 or more characters, like a short git hash. `dejavu show 358a49ad` used to fail with "cannot determine transcript source from locator". A prefix that matches several sessions fails with the matching ids, newest first.
- `search` takes `--since` like `find`, and counts only messages dated on or after the cutoff. It used to reject the flag.
- `search --tools` also matches tool-call inputs, so a URL or command that only appeared as a tool argument is found. It scans transcripts directly, because the index holds only visible messages.
- `last` picks the newest session when several share a date. The index now stores each message's full timestamp, and sessions on the same date order by their newest message instead of by path. The index format changed (schema 8), so each index rebuilds once on first use.
- `pack` drops harness-injected user turns such as `<task-notification>` before it ranks neighborhoods. They used to count as user messages with double weight and could fill a small budget with background-job notices.
- The release workflow uses the Node 24 majors of `upload-artifact` (v7), `download-artifact` (v8), `setup-node` (v7), and `action-gh-release` (v3).
- Tests create fake executables through a separate `cp` process. A fake written by the test process could fail to start on Linux with ETXTBSY when a parallel test forked at the same moment.

## 0.6.5

- `dejavu memory search` takes several words and returns files that contain all of them, across every project's Claude memory. It used to match the words only as one exact phrase. Files rank first when the terms appear in the file name or in the frontmatter `name` or `description`. Each result carries the frontmatter `description` and `type`; text output prints them above the snippets, and snippets skip the frontmatter. `-p SUBSTR` limits the search to matching project keys, and `--type user|feedback|project|reference` filters by frontmatter type.

## 0.6.4

- `dejavu recall '<description>'` finds sessions by meaning. It retrieves candidates with `find`, one description word (or `-k` term) at a time, and asks TypeSafe's Jev model how likely each session is the one described. Hits carry `relevance` and the matched `keywords`. The key comes from `TYPESAFE_API_KEY` or `omp token typesafe`; a run costs well under $0.001 and is the only search command that sends excerpts off the machine.
- `show`, `transcript`, `query`, and `profile` accept a bare session id and resolve it through the index to that session's transcript, the way `last` already did. Passing an id used to fail with "cannot determine transcript source from locator", the most common dejavu error in agent sessions.
- A session id resolves to the session's own `<id>.jsonl` before any newer Claude subagent transcript stored under `<id>/subagents/`, and `last` and `find` no longer list subagent transcripts as sessions. `search` still reaches their text.
- `dejavu --help` shows common forms (bounded `transcript` reads, `find --paths`, the search jq path) and says that bare session ids work.
- The bundled skill is a short core (`skills/dejavu/SKILL.md`) with the previous text in `skills/dejavu/references/full-guide.md`.
- `last` and `pack` skip the session named by `DROID_SESSION_ID`. Droid does not set it by itself; a SessionStart hook can export it through Droid's `CLAUDE_ENV_FILE`. When it is set, dejavu no longer infers the Droid session from the process tree.

## 0.6.3

- dejavu reads OpenClaw and Hermes Agent sessions. Both keep transcripts in SQLite: OpenClaw in each agent's `~/.openclaw/agents/<agent>/agent/openclaw-agent.sqlite` (`OPENCLAW_STATE_DIR` moves it), Hermes in `~/.hermes/state.db` (`HERMES_HOME` moves it). `--source openclaw` and `--source hermes` select them, and search, `find`, `last`, `pack`, `show`, `transcript`, `profile`, and `query` cover them. Locators look like `openclaw://<db>#<session>` and `hermes://<db>#<session>`. OpenClaw's zstd-compressed rows are decoded with the pure-Rust `ruzstd` crate. Dejavu opens both databases read-only and queries only transcript tables; OpenClaw keeps auth profiles in the same file, and those are never read. `scrub` refuses both. Cards print `openclaw resume <session key>` and `hermes --resume <id>`.

## 0.6.2

- dejavu reads omp (oh-my-pi) sessions from `~/.omp/agent/sessions` and from named profiles under `~/.omp/profiles/<name>/agent/sessions`. `--source omp` selects them. omp keeps Pi's transcript format, so search, `find`, `last`, `pack`, `show`, `transcript`, `scrub`, `profile`, and `query` read omp sessions the way they read Pi's. omp's `title` row never ends the active branch. Session cards print `omp --resume <path>`. `--harness ruddr` accepts `omp/<model>` with Ruddr 0.6.5 or later.

## 0.6.1

- dejavu reads agy (Antigravity CLI) conversations from `~/.gemini/antigravity-cli/brain`. `--source agy` selects them, and search, `find`, `last`, `pack`, `show`, `transcript`, `profile`, and `query` cover them. The project comes from agy's `conversation_summaries.db`, or from `history.jsonl` for older conversations. Session cards print `agy --conversation <id>` to resume. Hook injections and agy's metadata blocks do not count as user text. agy records tool calls without IDs, so `transcript` pairs each result with the next unanswered call. `last` and `pack` skip the conversation in `ANTIGRAVITY_CONVERSATION_ID`, which agy sets for the commands it runs. `scrub` refuses agy conversations, because agy keeps copies dejavu cannot redact. The index rebuilds once to pick this up.

## 0.6.0

- `find` returns sessions it used to drop. OpenCode hits keep their project, so `--project` works for them. `--since` checks the dates of matching messages, so a session resumed after its filename date still matches. Source, project, and date filters run before the 40-candidate limit; a project-scoped search no longer comes back empty because other projects outranked it. Every matching visible message counts toward a session's score, including messages after long tool logs. A hit carries `truncated: true` when eligible candidates were left out.
- `find` is faster on queries with a short term such as `rg` or `PR`. Long terms pick the candidates from the index, and short terms are checked only inside them. On one large store, `deja find dejavu rg` dropped from 11–30 seconds to about 2.
- Harness instruction blocks (`# AGENTS.md instructions`, `<INSTRUCTIONS>`, environment context) no longer count as user prompts or user matches. Find excerpts center on a matching term instead of showing the start of the message. `find` and `last` cards cap the opening prompt at 300 characters; `transcript --full` shows the rest.
- `show --around TERM` centers each matching message's excerpt on the term. Long messages used to be cut before the match.
- `pack` picks fewer, denser neighborhoods and gives each a useful excerpt. Small budgets now return a few readable excerpts instead of dozens of fragments, and the JSON stays close to `--budget-chars`. A top-level `omitted` array lists what was left out with the `nextEvent` to continue from.
- `deja search TERMS` searches for TERMS. It used to search for the word "search" as well.
- `deja <command> --help` and `deja help <command>` print that command's flags, its JSON keys, and a working `jq` line. Help output carries no ANSI codes when piped.
- `query` and `profile --explain` take `--harness codex|ruddr` and `--effort`. Defaults come from `DEJAVU_QUERY_HARNESS`, `DEJAVU_QUERY_MODEL`, `DEJAVU_QUERY_EFFORT`, or `~/.config/dejavu/config.json`. `codex exec` with `gpt-6-luna` at medium stays the default.
- Status, warning, and error lines on stderr are colored only when stderr is a terminal and `NO_COLOR` is unset. `--no-color` turns them off too.
- Windows: transcript paths that mix `\` and `/`, or use 8.3 short names, resolve to their store.
- Droid sessions open again. Newer Droid versions record hook runs as message rows and write `SessionEnd` last with no parent, so `show` and `transcript` started from that row and failed with `transcript has no recallable messages`. Hook rows no longer start the active branch. A message id that Droid reuses on a later self-parented row no longer cuts the branch off before the conversation.
- Droid skill activations no longer read as user text. Droid appends the skill body to the user's message as a `<system-notification>` block; `find`, `show`, and `pack` keep only what the user wrote. The index rebuilds once to pick this up.
- Archived Codex rollouts in `$CODEX_HOME/archived_sessions` are searched, and `show` opens them. They used to fail with `cannot determine transcript source`.
- Droid compaction summaries appear where the compaction happened, as a user message headed `[Compaction summary of N earlier messages]`. A Droid session that holds only a summary used to fail with `transcript has no recallable messages`. Codex compactions with a plaintext summary appear the same way; most Codex summaries are encrypted and stay hidden. Like Claude's summaries, they show in `show`, `transcript`, and search, and `find` does not treat them as user prompts. The index rebuilds once to pick this up.
- `show`, `transcript`, and `query` drop the harness blocks Codex sends as user text (`# AGENTS.md instructions`, `<environment_context>`, `<recommended_plugins>`), so a Codex session opens on the user's first prompt. Plain search still matches them.
- OpenCode subtask parts, such as a `/usage` command that runs as a subagent, appear in `transcript` as a user message headed `[subtask /usage]`.

## 0.5.3

- Windows paths work throughout. `C:\...` and `\\server\...` values of `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `PI_CODING_AGENT_DIR`, `XDG_DATA_HOME`, and `FACTORY_HOME_OVERRIDE` are used as given; they used to be joined onto the current directory, so those stores went missing. Transcript paths with backslashes (`C:\Users\me\.claude\projects\...`) are recognized by `show`, `transcript`, `last`, and the other locator commands. OpenCode locators for a Windows database read `opencode:///C:%5C...` and open again; before, every OpenCode session on Windows failed with `invalid OpenCode locator`. With `HOME` unset, the home directory comes from the account, so projects under it still print relative to `~`. Opening a directory as a transcript reports `Directories cannot be read like files` instead of `EACCES`.
- CI passes on Windows again.

## 0.5.2

- `last` and `pack` skip the active Droid session. Droid exports no session ID, so dejavu finds the nearest `droid` parent process, reads its working directory, and treats the newest transcript in that directory's session folder as the active one. Before this, `dejavu last` run inside Droid returned the session asking.

## 0.5.1

- `dejavu last` shows where a session left off: its card and the newest user/assistant turns within a character budget. With no argument it picks the newest session in the current Git repo, skipping the active one. It also accepts `find` terms, a transcript locator, or a session ID. `--list` prints recent session cards.
- Claude and Pi sessions report their recorded working directory as the project. The encoded directory name turns both `/` and `-` into `-`, so a project such as `hul-tech` used to show as `hul/tech` in `find`, the index, and Pi transcript views. The index rebuilds once to pick this up.
- `search` and `find` print in color on a terminal: each agent gets its own color, matched terms are highlighted, roles and labels are tinted, and multi-line excerpts are indented. Piped and `--json` output is unchanged. `--color` and `--no-color` override the default.
- `find` and `last` print a resume command for OpenCode sessions: `opencode2 -s <session id>`, taken from the locator.
- `query` and `profile --explain` default to `gpt-6-luna` through `codex exec`, still at medium reasoning. Pass `--model gpt-5.6-luna` for the previous model.
- Colored output renders Markdown: headings, bold, italic, strikethrough, inline code, fenced code blocks, bullet, numbered, and task lists, quotes, rules, links, and tables. It applies to `find` and `search` excerpts, `transcript` message bodies, and the `last` card and tail. Plain output keeps the raw Markdown.
- `pack` also skips the active Claude Code session through `CLAUDE_CODE_SESSION_ID`, the variable Claude Code exports.

## 0.5.0

- Dejavu is now a single native binary written in Rust. It replaces the Bun/TypeScript CLI and needs no JavaScript runtime.
- Installation through npm or a release binary works as before. To run from source, use `cargo build --release` or `scripts/install-local.sh`.
- `find` and `pack` are faster on large transcript stores.
- Commands, flags, text output, `--json` shapes, exit codes, environment variables, and transcript locators are unchanged, apart from the Droid additions below.
- Dejavu reads Factory Droid sessions from `~/.factory/sessions`, or `$FACTORY_HOME_OVERRIDE/.factory/sessions` when that variable is set. `--source droid` selects them, and `show`, `transcript`, `profile`, and `scrub` accept Droid transcript paths. Droid's injected `<system-reminder>` context is left out of search and views.
